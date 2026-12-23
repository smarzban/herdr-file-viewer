//! Tree Model — the rooted, gitignore-aware file tree, its expansion state, and cursor.
//!
//! Enumerates lazily (immediate children on expand) via the `ignore` crate so launch is
//! fast on large repos (AC-22). Hides gitignored entries by default (AC-4), is bounded by
//! its root — no node ever escapes it (AC-N5) — and reads only, never writes (AC-N1).

use crate::git::Status;
use crate::index::walk_builder;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Whether a tree node is a directory or a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Dir,
    File,
}

/// One visible row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub path: PathBuf,
    pub kind: NodeKind,
    pub depth: usize,
    pub expanded: bool,
    pub status: Option<Status>,
    /// For a directory: whether any file under it has a git status (so the Presenter can
    /// color a folder that contains changes). Always `false` for files.
    pub dir_dirty: bool,
    /// The row's display name when it is not simply the path's final component: a **compacted
    /// chain** of single-child directories drawn as one row (`src/main/java`), whose `path` is the
    /// deepest directory of the chain (`…/java`). `None` on every ordinary row, so the Presenter
    /// falls back to the file name and an uncompacted tree renders exactly as before.
    pub label: Option<String>,
}

/// The tree's sibling order, and the **single source of truth** for it: directories before
/// files, alphabetical within each group.
///
/// Every ordering in this module routes through here — the filesystem rows ([`sort_entries`]),
/// the synthesized changed-only rows ([`TreeModel::emit_synthetic`]), and the `]` / `[` jump's
/// traversal ([`cmp_visual`]) — so a change to how siblings sort can never leave one of them
/// behind.
fn cmp_sibling(a: (&OsStr, NodeKind), b: (&OsStr, NodeKind)) -> Ordering {
    (b.1 == NodeKind::Dir)
        .cmp(&(a.1 == NodeKind::Dir))
        .then_with(|| a.0.cmp(b.0))
}

/// Compare two root-relative paths by the order their rows appear in the tree, given the
/// [`NodeKind`] of each path's own last component (interior components are directories by
/// construction).
///
/// Walks components from the common prefix and, at the first divergence, defers to
/// [`cmp_sibling`] — so a path that continues (a directory at that level) orders before one that
/// ends there, and same-kind siblings use the tree's name ordering. When one path is an ancestor
/// of the other the ancestor's row comes first, matching the depth-first render.
///
/// This is why `Cargo.toml` is the *last* row next to `docs/` and `src/` even though it is the
/// *first* key in a `BTreeMap` keyed by path: lexicographic key order is not row order.
fn cmp_visual(a: (&Path, NodeKind), b: (&Path, NodeKind)) -> Ordering {
    let (mut ac, mut bc) = (a.0.components(), b.0.components());
    loop {
        match (ac.next(), bc.next()) {
            (Some(x), Some(y)) => {
                // A component is a directory when another follows it; the last one carries the
                // caller-supplied kind (a cursor may sit on a directory row).
                let xk = if ac.clone().next().is_some() {
                    NodeKind::Dir
                } else {
                    a.1
                };
                let yk = if bc.clone().next().is_some() {
                    NodeKind::Dir
                } else {
                    b.1
                };
                match cmp_sibling((x.as_os_str(), xk), (y.as_os_str(), yk)) {
                    Ordering::Equal => continue, // same node at this level — descend
                    ord => return ord,
                }
            }
            (Some(_), None) => return Ordering::Greater, // `b` is an ancestor: its row is first
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// The row order of a root-relative path, for a caller outside this module (the jump's tests).
/// Both paths are treated as files, which is what a changed-set holds.
pub fn cmp_file_rows(a: &Path, b: &Path) -> Ordering {
    cmp_visual((a, NodeKind::File), (b, NodeKind::File))
}

/// The visible-row index of the **file** node at `path`, if it has one.
///
/// Kind-checked rather than path-only: a file replaced by a directory of the same name puts one
/// path into both halves of the changed-set's synthesized tree — the file list and the ancestor
/// directory set — so changed-only mode emits a `Dir` row AND a `File` row for it, the directory
/// first. A path-only lookup would land the jump on the directory row and never show the file's
/// diff.
fn file_row(rows: &[Node], path: &Path) -> Option<usize> {
    rows.iter()
        .position(|n| n.path == path && n.kind == NodeKind::File)
}

/// The selection anchor for row `idx` of `rows`: its path and kind, `None` past the end.
fn anchor_of(rows: &[Node], idx: usize) -> Option<(PathBuf, NodeKind)> {
    rows.get(idx).map(|n| (n.path.clone(), n.kind))
}

/// A directory's **foldability**: its sole visible child directory, when that single subdirectory
/// is the only entry it has. `None` when it holds a file, a second entry, or nothing — each of
/// which ends a chain. This, not the directory's contents, is all compaction needs to know.
type Fold = Option<PathBuf>;

/// One directory's children in row order, shared so a cache hit copies no paths.
type Listing = Rc<[(PathBuf, NodeKind)]>;

/// Whether the row `path` was listed as is no longer there: missing, or now the other kind.
///
/// `symlink_metadata`, not `metadata`, because the walk classifies without following links: a
/// symlink (dangling, or to a directory) is a file row, and must not read as gone. Any other stat
/// error leaves the row alone.
fn is_gone(path: &Path, kind: NodeKind) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() != (kind == NodeKind::Dir),
        Err(e) => matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
    }
}

/// Order tree entries: directories first, then files; alphabetical within each group.
fn sort_entries(entries: &mut [(PathBuf, NodeKind)]) {
    entries.sort_by(|a, b| {
        cmp_sibling(
            (a.0.file_name().unwrap_or_default(), a.1),
            (b.0.file_name().unwrap_or_default(), b.1),
        )
    });
}

/// A path's final component as a display string; the whole path when it has none (a root).
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The rows of the changed-only tree by parent: each folder's immediate children, in row order.
/// Paths are root-relative and the root itself is the empty path.
type ChildIndex = HashMap<PathBuf, Vec<(PathBuf, NodeKind)>>;

/// Index a changed-set once, so listing a folder's children costs its children and not a scan of
/// every change. One path can appear twice, as a folder and as the deleted file it replaced.
fn index_children(changed: &BTreeMap<PathBuf, Status>) -> ChildIndex {
    let mut index = ChildIndex::new();
    let mut dirs: HashSet<&Path> = HashSet::new();
    for file in changed.keys() {
        let mut child = (file.as_path(), NodeKind::File);
        while let Some(parent) = child.0.parent() {
            let siblings = index.entry(parent.to_path_buf()).or_default();
            siblings.push((child.0.to_path_buf(), child.1));
            // The folders above one already seen are in the index.
            if parent.as_os_str().is_empty() || !dirs.insert(parent) {
                break;
            }
            child = (parent, NodeKind::Dir);
        }
    }
    for siblings in index.values_mut() {
        sort_entries(siblings);
    }
    index
}

/// Whether `paths` holds one strictly beneath `dir`. Paths compare component by component, so
/// everything beneath a folder sorts directly after it, ahead of any sibling: the next key decides.
fn holds_beneath(paths: &BTreeMap<PathBuf, Status>, dir: &Path) -> bool {
    paths
        .range::<Path, _>((Bound::Excluded(dir), Bound::Unbounded))
        .next()
        .is_some_and(|(next, _)| next.starts_with(dir))
}

/// The browsable file tree rooted at `root`.
pub struct TreeModel {
    root: PathBuf,
    expanded: HashSet<PathBuf>,
    /// The selected row's index in the last listing it was read against. Only a fallback: the
    /// selection is `anchor`, and this is the row the cursor lands on when `anchor` disappears
    /// (deleted, renamed, filtered out). A `Cell` because reads re-derive it.
    cursor: Cell<usize>,
    /// The selected path and its row kind. The row is re-derived from it on every listing, so a
    /// file appearing above the selection no longer moves the highlight to a different file. The
    /// kind is part of it because changed-only mode can list one path twice, as a directory and as
    /// the deleted file it replaced (see [`file_row`]). `None` until the first read, and whenever
    /// the tree is empty.
    anchor: RefCell<Option<(PathBuf, NodeKind)>>,
    show_ignored: bool,
    hide_hidden: bool,
    /// Whether `root` is itself a git repository — bounds the ancestor `.gitignore` search at
    /// `root`'s own repo boundary instead of letting it climb into an unrelated enclosing
    /// directory/repository above `root` (see `index::walk_builder`). `false` until the owner
    /// sets it via [`set_is_git_repo`](Self::set_is_git_repo); every existing caller (tests
    /// included) that never calls it keeps today's `require_git(false)` behavior.
    is_git_repo: bool,
    changed_only: bool,
    /// Draw a chain of single-child directories as one row (`src/main/java`) instead of one row
    /// per segment. Off by default; seeded once at startup from the `compact_dirs` config key.
    compact_dirs: bool,
    /// Memoized [`probe_fold`](Self::probe_fold) results, one per directory probed — **the whole
    /// price of compaction**, and deliberately the fold SHAPE rather than any directory's contents.
    ///
    /// Compaction has to look inside a directory to know whether its row folds, including a
    /// **collapsed** one the uncompacted tree never opens. Re-probing per frame would be more
    /// filesystem work than the uncompacted tree does, so the answers are kept until something
    /// re-reads the world ([`invalidate_disk_cache`](Self::invalidate_disk_cache)).
    folds: RefCell<HashMap<PathBuf, Fold>>,
    /// Memoized [`entries`](Self::entries) results, one per directory the tree descended into, so
    /// moving the cursor or drawing a frame reads no directory. Dropped with `folds` by
    /// [`invalidate_disk_cache`](Self::invalidate_disk_cache), and per subtree when a folder closes
    /// or reopens ([`forget_subtree`](Self::forget_subtree)).
    listings: RefCell<HashMap<PathBuf, Listing>>,
    /// Walk meters — every filesystem read this tree has made, split by kind: full child listings
    /// ([`entries`](Self::entries)) and two-entry foldability probes
    /// ([`probe_fold`](Self::probe_fold)). Read together via
    /// [`walk_counts`](Self::walk_counts); the walk-discipline tests assert the deltas.
    full_reads: Cell<usize>,
    probe_reads: Cell<usize>,
    /// Per-file status for tree markers (AC-7), keyed by root-relative path. Set
    /// independently of the filter (`set_status`) so the two can never overwrite each
    /// other.
    markers: BTreeMap<PathBuf, Status>,
    /// The baseline changed-set driving the changed-only filter (AC-6) and fallback markers,
    /// also retained while the filter is off. Status mode supplies working-tree status instead.
    changed_filter: BTreeMap<PathBuf, Status>,
    /// [`Self::changed_filter`] by parent folder, for the changed-only rows. Rebuilt with it, and
    /// empty while that filter is off.
    changed_children: ChildIndex,
}

impl TreeModel {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            expanded: HashSet::new(),
            cursor: Cell::new(0),
            anchor: RefCell::new(None),
            show_ignored: false,
            hide_hidden: false,
            is_git_repo: false,
            changed_only: false,
            compact_dirs: false,
            folds: RefCell::new(HashMap::new()),
            listings: RefCell::new(HashMap::new()),
            full_reads: Cell::new(0),
            probe_reads: Cell::new(0),
            markers: BTreeMap::new(),
            changed_filter: BTreeMap::new(),
            changed_children: ChildIndex::new(),
        }
    }

    /// Draw a chain of single-child directories as one row (the `compact_dirs` config key).
    /// A startup setting, not a runtime toggle: it changes the tree's shape, not what it shows.
    pub fn set_compact_dirs(&mut self, on: bool) {
        self.compact_dirs = on;
        self.invalidate_disk_cache();
        self.clamp_cursor();
    }

    /// Drop the memoized directory listings and fold shapes so the next build re-reads the
    /// filesystem — the tree's "the world may have moved" hook.
    ///
    /// Called from every point that changes what a probe would see: the display filters below,
    /// [`reveal`](Self::reveal) (which relaxes them directly, and re-probes so it never decides
    /// against a stale shape), and the controller: `refresh_git_state` (launch, the `r` key, editor
    /// return, and focus-gain, **repo or not**) and `set_changed` (every new changed-set, so the
    /// baseline toggle and a worktree switch's off-thread status too).
    ///
    /// Re-probing is cheap enough to do on all of those: a probe stops after two entries, so an
    /// invalidation costs a two-entry read per visible collapsed directory plus one full listing of
    /// the root and of each expanded directory. There is no walk storm to schedule around.
    pub fn invalidate_disk_cache(&mut self) {
        self.folds.get_mut().clear();
        self.listings.get_mut().clear();
    }

    /// Drop what is cached at and below `dir`, so opening it reads it afresh.
    ///
    /// `dir`'s own fold answer stays: it decides which path `dir`'s row stands for, and re-probing
    /// it here could move the row to a deeper directory in the middle of opening or closing it.
    fn forget_subtree(&mut self, dir: &Path) {
        self.listings.get_mut().retain(|d, _| !d.starts_with(dir));
        self.folds
            .get_mut()
            .retain(|d, _| d == dir || !d.starts_with(dir));
    }

    /// The directories strictly between the root and `path`, nearest first.
    fn folders_above<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Path> {
        path.ancestors()
            .skip(1)
            .take_while(|d| *d != self.root && d.starts_with(&self.root))
    }

    /// Whether a row listed as `path` no longer belongs to the tree: it is gone itself, or a folder
    /// above it is. Every folder is checked, not just `path`, because the system follows a link in
    /// the middle of a path: once `sub` is replaced by a symlink, `sub/config` still stats fine,
    /// but as a file outside the root (AC-N5). The root itself may be a symlink.
    fn row_is_gone(&self, path: &Path, kind: NodeKind) -> bool {
        path != self.root
            && (is_gone(path, kind) || self.folders_above(path).any(|d| is_gone(d, NodeKind::Dir)))
    }

    /// Whether `path` is reached through a symlinked folder, so opening it would leave the root.
    /// For changed-only rows, which come from the changed-set and so need not exist on disk.
    pub(crate) fn is_behind_symlink(&self, path: &Path) -> bool {
        self.folders_above(path)
            .any(|d| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_symlink()))
    }

    /// If the row `path` is gone, drop the cached reads that still show it and return `true`. A few
    /// `stat`s, and no directory read, while it is still there.
    ///
    /// Climbs to the nearest folder that is still in the tree: deleting a whole folder leaves the
    /// folder's own row stale in its parent, not just the row below it.
    fn forget_if_gone(&mut self, path: &Path, kind: NodeKind) -> bool {
        if !self.row_is_gone(path, kind) {
            return false;
        }
        self.forget_subtree(path);
        for dir in path.ancestors().skip(1) {
            if !dir.starts_with(&self.root) {
                break;
            }
            let gone = self.row_is_gone(dir, NodeKind::Dir);
            if gone {
                self.forget_subtree(dir);
            }
            self.listings.get_mut().remove(dir);
            self.folds.get_mut().remove(dir);
            if !gone {
                break;
            }
        }
        true
    }

    /// [`forget_if_gone`](Self::forget_if_gone) for the selected row.
    fn forget_vanished_selection(&mut self) -> bool {
        let Some((path, kind)) = self.anchor.get_mut().clone() else {
            return false;
        };
        self.forget_if_gone(&path, kind)
    }

    /// Make sure the selected full-tree row is really there, falling back to one that is. Returns
    /// whether it had to. Changed-only rows come from the changed-set, where a deleted file
    /// belongs, so they are left alone.
    pub(crate) fn drop_vanished_selection(&mut self) -> bool {
        if self.changed_only || !self.forget_vanished_selection() {
            return false;
        }
        self.clamp_cursor();
        // The fallback can be a stale row of another folder. Read everything afresh then.
        if self.forget_vanished_selection() {
            self.invalidate_disk_cache();
            self.clamp_cursor();
        }
        true
    }

    /// Every filesystem read this tree has made, as `(full listings, foldability probes)`.
    ///
    /// The walk-discipline seam: a test takes the pair before and after an action and asserts the
    /// delta — that a build lists only the directories it descends into, that a collapsed row costs
    /// a two-entry probe rather than a listing, and that a rebuild re-probes nothing. Monotonic
    /// across invalidations, so a test can measure re-reads too.
    pub fn walk_counts(&self) -> (usize, usize) {
        (self.full_reads.get(), self.probe_reads.get())
    }

    /// Reveal gitignored/all files (AC-5).
    pub fn set_show_ignored(&mut self, on: bool) {
        self.show_ignored = on;
        self.invalidate_disk_cache();
        self.clamp_cursor();
    }

    /// Hide dot-prefixed files and folders (#46) — independent of the gitignore toggle. Off by
    /// default, so dotfiles (`.gitignore`, `.github`) stay browsable until the user asks to hide
    /// them (e.g. when opening a `$HOME` flooded with dotfiles).
    pub fn set_hide_hidden(&mut self, on: bool) {
        self.hide_hidden = on;
        self.invalidate_disk_cache();
        self.clamp_cursor();
    }

    /// Tell the tree whether `root` is itself a git repository, so its ancestor `.gitignore`
    /// search bounds at `root`'s own repo boundary instead of climbing into an unrelated
    /// enclosing directory/repository above it (see `index::walk_builder`). Set once from the
    /// resolved launch context (and again on every re-root); a session never toggles it live.
    pub fn set_is_git_repo(&mut self, on: bool) {
        self.is_git_repo = on;
        self.invalidate_disk_cache();
        self.clamp_cursor();
    }

    /// Restrict the tree to changed files only (AC-6); `changed` is the changed-set
    /// against the active baseline.
    pub fn set_changed_only(&mut self, on: bool, changed: &BTreeMap<PathBuf, Status>) {
        self.changed_only = on;
        self.changed_filter = changed.clone();
        self.changed_children = if on {
            index_children(changed)
        } else {
            ChildIndex::new()
        };
        self.clamp_cursor();
    }

    /// Set the per-file status used for tree markers (AC-7), independent of the filter.
    pub fn set_status(&mut self, status: &BTreeMap<PathBuf, Status>) {
        self.markers = status.clone();
    }

    /// The selected row index. Walks the tree (and re-derives the selection from it), so a caller
    /// that already holds a listing uses [`cursor_in`](Self::cursor_in) instead.
    pub fn cursor(&self) -> usize {
        self.cursor_in(&self.visible_nodes())
    }

    /// The selected row in `rows`, a listing just taken from [`visible_nodes`](Self::visible_nodes):
    /// the anchored row (same path and kind) while it is still listed, else the last row index
    /// clamped to the listing, which then becomes the selection. Takes the listing so a caller that already
    /// walked the tree (the per-frame `view_state`) does not walk it twice.
    pub fn cursor_in(&self, rows: &[Node]) -> usize {
        let anchored =
            self.anchor.borrow().as_ref().and_then(|(path, kind)| {
                rows.iter().position(|n| &n.path == path && n.kind == *kind)
            });
        let idx = anchored.unwrap_or_else(|| self.cursor.get().min(rows.len().saturating_sub(1)));
        self.cursor.set(idx);
        *self.anchor.borrow_mut() = anchor_of(rows, idx);
        idx
    }

    /// Select row `idx` of `rows` (a fresh listing): the one way a cursor move is stored.
    fn place(&mut self, rows: &[Node], idx: usize) {
        self.cursor.set(idx);
        *self.anchor.get_mut() = anchor_of(rows, idx);
    }

    /// Whether the changed-only filter is currently active on the tree. Exposed so the
    /// controller can re-sync its mirror field after `reveal` may have relaxed this flag.
    pub fn changed_only(&self) -> bool {
        self.changed_only
    }

    /// Whether the hide-hidden filter is currently active on the tree. Exposed so the
    /// controller can re-sync its mirror field after `reveal` may have relaxed this flag.
    pub fn hide_hidden(&self) -> bool {
        self.hide_hidden
    }

    /// Whether gitignored entries are currently shown. Exposed so the controller can re-sync
    /// its mirror after `reveal` may have relaxed this flag for an explicit launch target.
    pub fn show_ignored(&self) -> bool {
        self.show_ignored
    }

    /// The ordered list of currently-visible nodes. In the full tree these are root's
    /// children plus the children of every expanded directory, depth-first. In changed-only
    /// mode the tree is built from the changed-set itself (so deleted files — and files
    /// under a deleted directory — still appear, AC-6/AC-7), with every directory expanded.
    pub fn visible_nodes(&self) -> Vec<Node> {
        if self.changed_only {
            return self.changed_only_nodes();
        }
        let mut out = Vec::new();
        self.collect(&self.root, 0, &mut out);
        out
    }

    fn collect(&self, dir: &Path, depth: usize, out: &mut Vec<Node>) {
        for (path, kind) in self.entries(dir).iter().cloned() {
            // Under `compact_dirs`, a directory that only ever contains one subdirectory is folded
            // into that chain: one row, `path` the DEEPEST directory, so expand/collapse, status,
            // and the child walk below all act on the directory the row actually leads into. The
            // row keeps the position its own name sorted into, so the fold never reorders siblings.
            let (path, label) = if kind == NodeKind::Dir && self.compact_dirs {
                self.compact_chain(&path)
            } else {
                (path, None)
            };
            let expanded = kind == NodeKind::Dir && self.expanded.contains(&path);
            let dir_dirty = kind == NodeKind::Dir && self.dir_contains_change(&path);
            out.push(Node {
                path: path.clone(),
                kind,
                depth,
                expanded,
                status: self.status_for(&path),
                dir_dirty,
                label,
            });
            if expanded {
                self.collect(&path, depth + 1, out);
            }
        }
    }

    /// Follow a chain of single-child directories down from `dir`, returning the deepest directory
    /// of the chain and its display label (`src/main/java`), or `(dir, None)` when there is nothing
    /// to fold.
    ///
    /// The chain extends only while a directory's **sole visible entry** is one subdirectory: a
    /// directory holding a file, more than one entry, or nothing ends it. "Visible" is the point —
    /// [`probe_fold`](Self::probe_fold) reads under the same gitignore / hidden filters the tree is
    /// drawing with, so a row never merges past something the user can see. Separators in the label
    /// are always `/`, so a compacted row reads the same on every platform.
    ///
    /// Per link this is one memoized probe, not a listing — the fold shape is the only thing read.
    fn compact_chain(&self, dir: &Path) -> (PathBuf, Option<String>) {
        let mut deepest = dir.to_path_buf();
        let mut segments: Vec<String> = Vec::new();
        while let Some(only) = self.probe_fold(&deepest) {
            segments.push(file_name_of(&only));
            deepest = only;
        }
        if segments.is_empty() {
            return (deepest, None);
        }
        let label = std::iter::once(file_name_of(dir))
            .chain(segments)
            .collect::<Vec<_>>()
            .join("/");
        (deepest, Some(label))
    }

    /// Build the changed-only tree from the changed-set's paths (not the filesystem), so
    /// deletions — including whole deleted directories — are reviewable.
    fn changed_only_nodes(&self) -> Vec<Node> {
        let mut out = Vec::new();
        self.emit_synthetic(Path::new(""), 0, &mut out);
        out
    }

    fn emit_synthetic(&self, parent_rel: &Path, depth: usize, out: &mut Vec<Node>) {
        // Indexed in row order on each child's own name, BEFORE the fold below — so compaction can
        // only ever change a row's label and where it leads, never where it sits among its siblings.
        for (rel, kind) in self.changed_children_of(parent_rel) {
            let kind = *kind;
            // Same fold as the full tree, over the synthesized set instead of the filesystem: while
            // a directory's only child is one directory and it holds no changed file of its own,
            // the chain becomes a single row. This is where it pays most — a changed-set tree is
            // all path, so `src/main/java/br/com/…` is otherwise one row per segment.
            let (rel, label) = if kind == NodeKind::Dir && self.compact_dirs {
                self.compact_synthetic_chain(rel)
            } else {
                (rel.clone(), None)
            };
            let abs = self.root.join(&rel);
            out.push(Node {
                path: abs.clone(),
                kind,
                depth,
                expanded: kind == NodeKind::Dir,
                status: self.status_for(&abs),
                dir_dirty: kind == NodeKind::Dir && self.dir_contains_change(&abs),
                label,
            });
            if kind == NodeKind::Dir {
                self.emit_synthetic(&rel, depth + 1, out);
            }
        }
    }

    fn changed_children_of(&self, dir: &Path) -> &[(PathBuf, NodeKind)] {
        self.changed_children.get(dir).map_or(&[], Vec::as_slice)
    }

    /// [`compact_chain`](Self::compact_chain) for the synthesized changed-only tree: fold `start`
    /// down while its only child is a single directory and it holds no changed file directly, and
    /// return the deepest directory plus its `a/b/c` label (`None` when nothing folded).
    fn compact_synthetic_chain(&self, start: &Path) -> (PathBuf, Option<String>) {
        let mut deepest = start.to_path_buf();
        let mut segments: Vec<String> = Vec::new();
        while let [(only, NodeKind::Dir)] = self.changed_children_of(&deepest) {
            segments.push(file_name_of(only));
            deepest = only.clone();
        }
        if segments.is_empty() {
            return (deepest, None);
        }
        let label = std::iter::once(file_name_of(start))
            .chain(segments)
            .collect::<Vec<_>>()
            .join("/");
        (deepest, Some(label))
    }

    /// The node's git status (AC-7): the dedicated marker map, falling back to the
    /// changed-set so synthesized deleted nodes still carry their marker.
    fn status_for(&self, path: &Path) -> Option<Status> {
        path.strip_prefix(&self.root).ok().and_then(|rel| {
            self.markers
                .get(rel)
                .or_else(|| self.changed_filter.get(rel))
                .copied()
        })
    }

    /// Whether any tracked change lives under directory `path` — used to color a folder that
    /// contains changes (AC-7). Component-wise prefix match, so `src` is not matched by
    /// `src2/…`; excludes the directory's own path.
    fn dir_contains_change(&self, path: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return false;
        };
        holds_beneath(&self.markers, rel) || holds_beneath(&self.changed_filter, rel)
    }

    /// The `ignore` walk both readers below share: `dir`'s immediate children, gitignore-filtered
    /// (unless `show_ignored`), dot-prefixed entries dropped when `hide_hidden` (#46), `.git` always
    /// hidden. Lazy — the caller decides how much of it to consume. Read-only.
    fn walk_children(&self, dir: &Path) -> impl Iterator<Item = ignore::DirEntry> {
        let mut builder = walk_builder(dir, self.is_git_repo);
        builder
            .max_depth(Some(1))
            // Dotfiles (e.g. .gitignore, .github) show by default; the hide-hidden toggle (#46)
            // turns on `ignore`'s hidden filter to drop every `.`-prefixed entry.
            .hidden(self.hide_hidden)
            .git_ignore(!self.show_ignored)
            .git_exclude(!self.show_ignored);
        builder
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.depth() == 1) // children only, not `dir` itself
            .filter(|e| e.file_name().to_str() != Some(".git")) // never browse into .git
    }

    /// Immediate children of `dir` in row order: directories before files, each group alphabetical.
    ///
    /// The **full** read — walk, classify, collect, sort — and so taken only for a directory the
    /// tree actually descends into: the root and each expanded directory. Memoized in
    /// [`listings`](Self::listings) until [`invalidate_disk_cache`](Self::invalidate_disk_cache).
    fn entries(&self, dir: &Path) -> Listing {
        if let Some(hit) = self.listings.borrow().get(dir) {
            return Rc::clone(hit);
        }
        self.full_reads.set(self.full_reads.get() + 1);
        let mut entries: Vec<(PathBuf, NodeKind)> = self
            .walk_children(dir)
            .map(|e| {
                let kind = if e.file_type().is_some_and(|t| t.is_dir()) {
                    NodeKind::Dir
                } else {
                    NodeKind::File
                };
                (e.into_path(), kind)
            })
            .collect();

        sort_entries(&mut entries);
        let entries: Listing = entries.into();
        self.listings
            .borrow_mut()
            .insert(dir.to_path_buf(), Rc::clone(&entries));
        entries
    }

    /// Whether `dir` folds into a single subdirectory, memoized in [`folds`](Self::folds).
    ///
    /// Deliberately **not** [`entries`](Self::entries). Compaction asks this of every visible
    /// directory row, including collapsed ones the tree never opens, and the answer needs at most
    /// **two** entries: one is a fold candidate, a second is a branch point that ends the chain. So
    /// this stops the walk at two and skips the classify / collect / sort entirely — which is what
    /// keeps a collapsed row from costing a full listing, and what makes re-probing on every
    /// refresh cheap rather than a walk storm.
    fn probe_fold(&self, dir: &Path) -> Fold {
        if let Some(hit) = self.folds.borrow().get(dir) {
            return hit.clone();
        }
        self.probe_reads.set(self.probe_reads.get() + 1);
        // Walk OUTSIDE the borrow: holding a `RefCell` borrow across a filesystem read is how a
        // future caller earns a panic.
        let mut first_two = self.walk_children(dir).take(2);
        let fold = match (first_two.next(), first_two.next()) {
            // A lone subdirectory is the only thing a chain continues through; a file, a second
            // entry, or an empty directory ends it.
            (Some(only), None) if only.file_type().is_some_and(|t| t.is_dir()) => {
                Some(only.into_path())
            }
            _ => None,
        };
        self.folds
            .borrow_mut()
            .insert(dir.to_path_buf(), fold.clone());
        fold
    }

    /// Expand a directory (no-op for a path outside the root — AC-N5). Opening a closed one reads
    /// it afresh, unless it has gone: a stale folder row that is now a symlink must not list what
    /// the link points at.
    pub fn expand(&mut self, path: &Path) {
        if path.starts_with(&self.root) && self.expanded.insert(path.to_path_buf()) {
            self.forget_subtree(path);
            self.forget_if_gone(path, NodeKind::Dir);
        }
    }

    /// Collapse a directory, and drop what was cached under it.
    pub fn collapse(&mut self, path: &Path) {
        self.expanded.remove(path);
        self.forget_subtree(path);
        self.clamp_cursor();
    }

    /// Collapse every directory at every depth, moving the cursor to the top-level row that held
    /// the selection (a compacted chain's row is the chain's deepest directory, still an ancestor).
    pub fn collapse_all(&mut self) {
        let selected = self.selected().map(|n| n.path);
        self.expanded.clear();
        // Only the root is still listed. The folds stay: the top-level rows need theirs, and
        // `expand` drops the ones below a folder when it reopens.
        let root = &self.root;
        self.listings.get_mut().retain(|d, _| d == root);
        let rows = self.visible_nodes();
        match selected.and_then(|s| rows.iter().position(|n| s.starts_with(&n.path))) {
            Some(idx) => self.place(&rows, idx),
            None => self.clamp_cursor(),
        }
    }

    /// Set the cursor to an absolute visible-row index, clamped to the visible range (used by
    /// a mouse click that selects the row it landed on).
    pub fn set_cursor(&mut self, idx: usize) {
        let rows = self.visible_nodes();
        let idx = idx.min(rows.len().saturating_sub(1));
        self.place(&rows, idx);
    }

    /// Move the cursor by `delta` rows, clamped to the visible range.
    pub fn move_cursor(&mut self, delta: isize) {
        let _ = self.move_cursor_changed(delta);
    }

    /// Move the cursor by `delta` rows, clamped to the visible range. Returns `true` when the
    /// selected row or anchored target changed (so wheeling past an edge avoids a redundant
    /// re-render).
    pub(crate) fn move_cursor_changed(&mut self, delta: isize) -> bool {
        // Snapshot the anchor BEFORE `cursor_in(&rows)` runs: if the anchored file disappeared
        // from disk, `cursor_in` rewrites `self.anchor` to the fallback row, and snapping after
        // would hide that selection change from callers that skip re-rendering on `false`.
        let before = self.anchor.borrow().clone();
        if !self.changed_only {
            // Changed-only rows come from the changed-set, where a deleted file belongs.
            self.forget_vanished_selection();
        }
        let rows = self.visible_nodes();
        if rows.is_empty() {
            self.place(&rows, 0);
            return before.is_some();
        }
        let max = (rows.len() - 1) as isize;
        let current = self.cursor_in(&rows) as isize;
        let next = (current + delta).clamp(0, max) as usize;
        self.place(&rows, next);
        let after = self.anchor.borrow().clone();
        next != current as usize || after != before
    }

    /// The currently-selected node, if any.
    pub fn selected(&self) -> Option<Node> {
        let rows = self.visible_nodes();
        let idx = self.cursor_in(&rows);
        rows.into_iter().nth(idx)
    }

    /// Move the cursor to `path`'s visible row, without changing expansion or filters.
    pub(crate) fn select(&mut self, path: &Path) -> bool {
        let rows = self.visible_nodes();
        let Some(idx) = rows.iter().position(|node| node.path == path) else {
            return false;
        };
        self.place(&rows, idx);
        true
    }

    /// Expand every ancestor directory of `path`, from its parent up to and including the root, so
    /// a target buried in collapsed directories can get a row.
    ///
    /// Expansion state only — it never touches a display filter. That split is what lets the
    /// `]` / `[` jump reuse this while still honoring its promise to change nothing but the cursor
    /// and expansion state; [`reveal`](Self::reveal) layers the filter relaxation on top.
    ///
    /// Returns the directories it **newly** expanded, so a caller that is only probing can tell
    /// whether it changed anything and undo exactly what it did. An empty result means the tree
    /// already looked like this — which is what lets the `]` / `[` jump skip a redundant walk.
    ///
    /// The root is deliberately not expanded: its children always render, so its membership in
    /// `expanded` is never read (only a *child* directory's is), and inserting it would make every
    /// root-level target look like a state change to that probe.
    fn expand_ancestors(&mut self, path: &Path) -> Vec<PathBuf> {
        let mut newly = Vec::new();
        let mut dir = path.parent();
        while let Some(d) = dir {
            if d == self.root || !d.starts_with(&self.root) {
                break;
            }
            if !self.expanded.contains(d) {
                self.expand(d);
                newly.push(d.to_path_buf());
            }
            dir = d.parent();
        }
        newly
    }

    /// Expand every collapsed ancestor of `path` so it gets a row, and nothing else: no display
    /// filter changes and the selection stays on its anchored path. How a newly changed file opens
    /// its folders.
    pub fn expand_to(&mut self, path: &Path) {
        self.expand_ancestors(path);
    }

    /// Reveal `path` in the tree: expand every collapsed ancestor, relax display filters
    /// (`changed_only`, `hide_hidden`, `show_ignored`) if they would hide the target, then move the
    /// cursor to the target's visible-row index. Returns `false` **without moving the cursor** when
    /// `path` is not a file under `root` or does not exist on disk — these guards run before any
    /// mutation, so a missing target leaves the selection untouched (AC-10, AC-20, AC-N5).
    ///
    /// An explicit caller-supplied path (launch open target, or a finder confirm for a path that
    /// still exists on disk) is intent: filters relax only when the target remains hidden after
    /// expansion, same condition for all three. The finder's index is still gitignore-respecting, so
    /// ignored files are not *listed* there; `reveal` itself can surface them when given a concrete
    /// path (e.g. `--open` on a gitignored build artifact).
    pub fn reveal(&mut self, path: &Path) -> bool {
        if !path.starts_with(&self.root) {
            return false; // above root — AC-N5
        }
        if !path.is_file() {
            return false; // missing or not a regular file — AC-20
        }
        // Every decision below turns on whether the target has a row, and each relaxation it can
        // reach is PERMANENT. A cached fold shape that predates the target's creation can hide a
        // perfectly visible file — the chain it was folded into no longer ends where it did — and
        // that would silently and irreversibly flip a filter the user never touched. So re-probe
        // first: `reveal` is a rare, explicitly-requested path (a finder confirm, `--open`), and
        // correctness of a one-way switch is worth a two-entry read per collapsed row.
        self.invalidate_disk_cache();
        self.expand_ancestors(path);
        // Relax a filter only if it still hides the target after expansion.
        if self.changed_only && !self.visible_nodes().iter().any(|n| n.path == path) {
            self.changed_only = false;
            self.changed_children = ChildIndex::new();
        }
        if self.hide_hidden && !self.visible_nodes().iter().any(|n| n.path == path) {
            self.hide_hidden = false;
            // Set directly rather than through `set_hide_hidden`, so the fold shapes probed under
            // the flag just dropped have to be dropped here too.
            self.invalidate_disk_cache();
        }
        // Explicit path intent beats the default gitignore hide (launch open target / known path).
        if !self.show_ignored && !self.visible_nodes().iter().any(|n| n.path == path) {
            self.show_ignored = true;
            self.invalidate_disk_cache();
        }
        // Move the cursor to the target's visible row.
        let rows = self.visible_nodes();
        match rows.iter().position(|n| n.path == path) {
            Some(idx) => {
                self.place(&rows, idx);
                true
            }
            None => false,
        }
    }

    /// Move the cursor to the next (`forward`) or previous **changed file** in `changed`, and
    /// report whether the move wrapped around the ends. Returns `None` — leaving the cursor
    /// untouched — when `changed` is empty or no candidate could be selected.
    ///
    /// Traversal order is the order the candidates' **rows** appear in the tree ([`cmp_visual`]),
    /// not the changed-set's lexicographic key order — the tree renders directories before files
    /// at each level, so `Cargo.toml` beside `docs/` and `src/` is the last row while sorting
    /// first as a key. That is what makes the reported wrap mean exactly "moved past the last
    /// candidate row to the first" (and the reverse). Candidates come from the changed-set rather
    /// than the visible rows, so a changed file inside a **collapsed** directory is still reachable:
    /// each candidate is first looked up among the visible rows and, failing that, has its
    /// ancestors expanded ([`expand_ancestors`](Self::expand_ancestors)) and is looked up again.
    ///
    /// A candidate that still has no row is **skipped** — a deleted file has none outside
    /// changed-only mode (a cached one left over from before the deletion does not count), and
    /// neither does one hidden by `hide_hidden`, `show_ignored`, or `changed_only`. Unlike [`reveal`](Self::reveal), the jump never relaxes a display filter to
    /// force a target into view: `]` is navigation, not an explicit request for one path, so it
    /// stays inside the tree the user has filtered to and keeps its promise below. A skipped
    /// candidate leaves no trace — any expansion done while probing it is rolled back.
    ///
    /// Read-only navigation: it moves the cursor and expansion state only (AC-N1, AC-N3).
    pub fn select_changed(
        &mut self,
        forward: bool,
        changed: &BTreeMap<PathBuf, Status>,
    ) -> Option<bool> {
        // Sorted once per jump — never per frame; the changed-set is a map, so its keys arrive in
        // lexicographic order and have to be put into row order here.
        let mut candidates: Vec<&PathBuf> = changed.keys().collect();
        candidates.sort_by(|a, b| cmp_visual((a, NodeKind::File), (b, NodeKind::File)));
        let len = candidates.len();
        if len == 0 {
            return None;
        }
        // Where the cursor sits within that order. A cursor on a directory, on an unchanged file,
        // or on nothing still has a well-defined neighbour: `partition_point` finds the insertion
        // point, so the jump goes to the next / previous changed file either way. The cursor's own
        // kind is passed through, so a directory row compares as the parent of its children rather
        // than as a file sharing their name.
        // The visible rows, built ONCE for the whole jump rather than per candidate. Every branch
        // below either returns or rolls its mutation back, so this snapshot stays accurate for the
        // entire loop.
        let rows = self.visible_nodes();
        let current = rows.get(self.cursor_in(&rows)).and_then(|n| {
            n.path
                .strip_prefix(&self.root)
                .map(|rel| (rel.to_path_buf(), n.kind))
                .ok()
        });
        let at = |c: &Path, rel: &Path, kind| cmp_visual((c, NodeKind::File), (rel, kind));
        let (start, start_wrapped) = match &current {
            Some((rel, kind)) if forward => {
                let i = candidates.partition_point(|c| at(c, rel, *kind) != Ordering::Greater);
                if i < len { (i, false) } else { (0, true) }
            }
            Some((rel, kind)) => {
                let i = candidates.partition_point(|c| at(c, rel, *kind) == Ordering::Less);
                if i > 0 {
                    (i - 1, false)
                } else {
                    (len - 1, true)
                }
            }
            None if forward => (0, false),
            None => (len - 1, false),
        };
        let mut idx = start;
        let mut wrapped = start_wrapped;
        for step in 0..len {
            if step > 0 {
                // Step past a candidate that could not be selected, tracking the wrap.
                if forward {
                    idx += 1;
                    if idx == len {
                        idx = 0;
                        wrapped = true;
                    }
                } else if idx == 0 {
                    idx = len - 1;
                    wrapped = true;
                } else {
                    idx -= 1;
                }
            }
            let abs = self.root.join(candidates[idx]);
            // Already on screen: no mutation, and no second walk.
            if let Some(pos) = file_row(&rows, &abs) {
                // A cached full-tree row can outlive its file; skip it like any other deletion. In
                // changed-only mode a deleted file's row is synthesized on purpose.
                if !self.changed_only && self.row_is_gone(&abs, NodeKind::File) {
                    continue;
                }
                self.place(&rows, pos);
                return Some(wrapped);
            }
            // No file on disk (a deletion, or a path now taken by a directory) can gain a row
            // outside changed-only mode, which the lookup above already covers; nor can one that
            // is only reachable through a symlinked folder. Skipping on a cheap `stat` keeps a run
            // of deleted candidates off the walk path entirely.
            if !abs.is_file() || self.row_is_gone(&abs, NodeKind::File) {
                continue;
            }
            // Buried under collapsed directories: expanding is the one mutation the jump is
            // allowed, so it is worth a fresh walk. If nothing was NEWLY expanded, the tree is
            // exactly what `rows` was taken from — the invariant holds because every earlier
            // iteration either returned or rolled its expansion back, and the jump never touches a
            // filter — so a fresh walk could only reproduce `rows`, which the lookup above already
            // searched. The candidate is hidden by a filter, not by a collapsed ancestor: skip it
            // without walking, or a run of filtered-out changed files costs a walk apiece.
            let newly_expanded = self.expand_ancestors(&abs);
            if newly_expanded.is_empty() {
                continue;
            }
            let expanded_rows = self.visible_nodes();
            if let Some(pos) = file_row(&expanded_rows, &abs) {
                self.place(&expanded_rows, pos);
                return Some(wrapped);
            }
            // Still hidden — by `hide_hidden`, `show_ignored`, or `changed_only`. The jump does
            // not relax filters to reach it, so treat it as unselectable and undo exactly what the
            // probe expanded. Not `collapse`, which re-clamps the cursor and costs another walk.
            for d in &newly_expanded {
                self.expanded.remove(d);
                self.forget_subtree(d);
            }
        }
        None
    }

    /// Re-derive the selection after a structural or filter change: it stays on its path when that
    /// is still listed, else falls back to the row it was on, clamped.
    fn clamp_cursor(&mut self) {
        let rows = self.visible_nodes();
        self.cursor_in(&rows);
    }
}
