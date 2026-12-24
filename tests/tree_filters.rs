//! Tree filters: show-ignored toggle (AC-5) + changed-only filter (AC-6),
//! plus status markers on nodes (AC-7, tree side).

mod common;

use common::{TempDir, init_repo_with_commit};
use herdr_file_viewer::git::Status;
use herdr_file_viewer::tree::{Node, NodeKind, TreeModel};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

fn names(model: &TreeModel) -> Vec<String> {
    model
        .visible_nodes()
        .iter()
        .map(|n| n.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn show_ignored_toggle_reveals_then_hides_ignored_files() {
    let dir = TempDir::new();
    fs::write(dir.path().join(".gitignore"), "secret.log\n").unwrap();
    fs::write(dir.path().join("keep.txt"), "k").unwrap();
    fs::write(dir.path().join("secret.log"), "s").unwrap();

    let mut model = TreeModel::new(dir.path());
    assert!(!names(&model).contains(&"secret.log".to_string()));
    model.set_show_ignored(true);
    assert!(
        names(&model).contains(&"secret.log".to_string()),
        "AC-5: revealed"
    );
    model.set_show_ignored(false);
    assert!(
        !names(&model).contains(&"secret.log".to_string()),
        "AC-5: restored"
    );
}

#[test]
fn show_ignored_reveals_git_excludes_but_never_dot_git() {
    // Issue #119: Git's repository-local excludes follow the same startup filter as `.gitignore`,
    // while `.git/` itself remains unconditionally hidden.
    let dir = TempDir::new();
    init_repo_with_commit(dir.path());
    fs::write(dir.path().join(".git/info/exclude"), "local.cache\n").unwrap();
    fs::write(dir.path().join("local.cache"), "generated").unwrap();
    fs::write(dir.path().join("keep.txt"), "k").unwrap();

    let mut model = TreeModel::new(dir.path());
    assert!(!names(&model).contains(&"local.cache".to_string()));
    assert!(
        !names(&model).contains(&".git".to_string()),
        ".git hidden by default"
    );

    model.set_show_ignored(true);
    assert!(
        names(&model).contains(&"local.cache".to_string()),
        "repository-local Git excludes become visible"
    );
    assert!(
        !names(&model).contains(&".git".to_string()),
        ".git must stay hidden even with show_ignored on"
    );
    assert!(
        names(&model).contains(&"keep.txt".to_string()),
        "ordinary files remain visible"
    );
}

#[test]
fn hide_hidden_toggle_hides_then_reveals_dotfiles() {
    // #46: a toggle to hide dot-prefixed files/folders (like opening $HOME, flooded with them),
    // mirroring the show-ignored toggle. By default dotfiles SHOW (so .gitignore / .github stay
    // browsable); toggling hide_hidden drops every `.`-prefixed entry, regular files remain.
    let dir = TempDir::new();
    fs::write(dir.path().join(".gitignore"), "\n").unwrap(); // empty: ignores nothing, shows itself
    fs::write(dir.path().join(".env"), "x").unwrap();
    fs::create_dir_all(dir.path().join(".config")).unwrap();
    fs::write(dir.path().join("keep.txt"), "k").unwrap();

    let mut model = TreeModel::new(dir.path());
    // Default: dotfiles are visible (current behavior, preserved).
    let n = names(&model);
    assert!(
        n.contains(&".gitignore".to_string()),
        "dotfiles show by default"
    );
    assert!(n.contains(&".env".to_string()));
    assert!(n.contains(&".config".to_string()));
    assert!(n.contains(&"keep.txt".to_string()));

    // Toggle ON: dot-prefixed files AND folders are hidden; regular files remain.
    model.set_hide_hidden(true);
    let n = names(&model);
    assert!(
        !n.contains(&".gitignore".to_string()),
        "#46: dotfile hidden"
    );
    assert!(!n.contains(&".env".to_string()), "#46: dotfile hidden");
    assert!(
        !n.contains(&".config".to_string()),
        "#46: dot-folder hidden"
    );
    assert!(
        n.contains(&"keep.txt".to_string()),
        "regular files still shown"
    );

    // Toggle OFF: restored.
    model.set_hide_hidden(false);
    assert!(
        names(&model).contains(&".gitignore".to_string()),
        "#46: dotfiles restored when toggled back off"
    );
}

#[test]
fn changed_only_restricts_then_restores_full_tree() {
    let dir = TempDir::new();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("README.md"), "r").unwrap();
    fs::write(dir.path().join("src/changed.rs"), "c").unwrap();
    fs::write(dir.path().join("src/unchanged.rs"), "u").unwrap();
    let mut changed = BTreeMap::new();
    changed.insert(PathBuf::from("src/changed.rs"), Status::Modified);

    let mut model = TreeModel::new(dir.path());
    model.set_changed_only(true, &changed);
    let n = names(&model);
    assert!(
        n.contains(&"src".to_string()),
        "ancestor dir of a change is shown"
    );
    assert!(
        n.contains(&"changed.rs".to_string()),
        "AC-6: changed file shown"
    );
    assert!(
        !n.contains(&"unchanged.rs".to_string()),
        "AC-6: unchanged sibling hidden"
    );
    assert!(
        !n.contains(&"README.md".to_string()),
        "AC-6: unchanged top-level file hidden"
    );

    model.set_changed_only(false, &changed);
    let restored = names(&model);
    assert!(
        restored.contains(&"README.md".to_string()),
        "AC-6: full tree restored"
    );
    assert!(restored.contains(&"src".to_string()));
}

#[test]
fn changed_only_shows_deleted_files_with_their_marker() {
    // A deleted file is no longer on disk; it must still appear in changed-only mode so
    // the deletion can be reviewed (AC-6) with a deleted marker (AC-7).
    let dir = TempDir::new();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/present.rs"), "x").unwrap();
    // src/gone.rs is intentionally NOT created.
    let mut changed = BTreeMap::new();
    changed.insert(PathBuf::from("src/gone.rs"), Status::Deleted);
    changed.insert(PathBuf::from("src/present.rs"), Status::Modified);

    let mut model = TreeModel::new(dir.path());
    model.set_status(&changed);
    model.set_changed_only(true, &changed);

    let gone = model
        .visible_nodes()
        .into_iter()
        .find(|n| n.path.ends_with("gone.rs"));
    let gone = gone.expect("AC-6: deleted file appears in changed-only mode");
    assert_eq!(gone.status, Some(Status::Deleted)); // AC-7
}

#[test]
fn changed_only_shows_files_under_a_deleted_directory() {
    // A whole directory was deleted: none of its files (nor the dir) are on disk, but the
    // changed-set still references them — they must be reviewable.
    let dir = TempDir::new();
    let mut changed = BTreeMap::new();
    changed.insert(PathBuf::from("old/a.rs"), Status::Deleted);
    changed.insert(PathBuf::from("old/sub/b.rs"), Status::Deleted);

    let mut model = TreeModel::new(dir.path());
    model.set_changed_only(true, &changed);

    let names: Vec<String> = model
        .visible_nodes()
        .iter()
        .map(|n| n.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.contains(&"old".to_string()),
        "the deleted directory is synthesized"
    );
    assert!(names.contains(&"a.rs".to_string()));
    assert!(
        names.contains(&"b.rs".to_string()),
        "files under a deleted dir are shown"
    );
}

#[test]
fn cursor_moves_and_stays_in_bounds_when_filters_shrink_the_list() {
    let dir = TempDir::new();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    fs::write(dir.path().join("b.txt"), "b").unwrap();
    fs::write(dir.path().join("c.txt"), "c").unwrap();
    let mut model = TreeModel::new(dir.path());

    model.move_cursor(2); // to the 3rd node
    assert_eq!(model.cursor(), 2);
    model.move_cursor(100); // clamped to last
    assert_eq!(model.cursor(), 2);
    model.move_cursor(-100); // clamped to first
    assert_eq!(model.cursor(), 0);

    model.move_cursor(2);
    // Filter down to a single changed file → cursor must clamp into range.
    let mut changed = BTreeMap::new();
    changed.insert(PathBuf::from("a.txt"), Status::Modified);
    model.set_changed_only(true, &changed);
    assert!(
        model.cursor() < model.visible_nodes().len(),
        "cursor clamped after filtering"
    );
    assert!(model.selected().is_some());
}

#[test]
fn is_git_repo_bounds_ancestor_gitignore_at_the_repo_boundary() {
    // Regression test: `walk_builder`'s ancestor `.gitignore` search (`parents(true)`) has no
    // stop-at-repo-boundary option of its own; `require_git` is the only knob that bounds it,
    // and it must be told about `root`'s OWN repo, not left at the crate default. Fixture: an
    // OUTER directory (not a repo) whose `.gitignore` ignores `vendor/`, containing an INNER git
    // repo that has its own, unrelated `vendor/` directory. The outer rule has nothing to do
    // with the inner repo and must not reach into it.
    let outer = TempDir::new();
    fs::write(outer.path().join(".gitignore"), "vendor/\n").unwrap();
    let inner = outer.path().join("inner");
    fs::create_dir_all(inner.join("vendor")).unwrap();
    init_repo_with_commit(&inner);
    fs::write(inner.join("vendor/keep.txt"), "k").unwrap();

    // Without telling the tree it's rooted at a repo, the ancestor climb is unbounded (today's
    // `require_git(false)` default) and picks up the outer `vendor/` rule anyway.
    let unbounded = TreeModel::new(&inner);
    assert!(
        !names(&unbounded).contains(&"vendor".to_string()),
        "sanity check: the outer ancestor .gitignore reaches in when is_git_repo is never set"
    );

    // `set_is_git_repo(true)` bounds the search at `inner`'s own `.git`, so the outer rule no
    // longer applies.
    let mut bounded = TreeModel::new(&inner);
    bounded.set_is_git_repo(true);
    assert!(
        names(&bounded).contains(&"vendor".to_string()),
        "an unrelated ancestor .gitignore outside the repo must not hide files inside it"
    );

    // In-repo ignore inheritance must still apply below the root. Expanding `sub` makes this
    // walk climb to the repository root for `root-hidden.log`, while its own .gitignore filters
    // `secret.log`; the boundary must not blanket-disable either rule.
    let sub = inner.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(inner.join(".gitignore"), "root-hidden.log\n").unwrap();
    fs::write(sub.join(".gitignore"), "secret.log\n").unwrap();
    fs::write(sub.join("root-hidden.log"), "r").unwrap();
    fs::write(sub.join("secret.log"), "s").unwrap();
    let mut still_filters_own_gitignore = TreeModel::new(&inner);
    still_filters_own_gitignore.set_is_git_repo(true);
    still_filters_own_gitignore.expand(&sub);
    let names = names(&still_filters_own_gitignore);
    assert!(names.contains(&"vendor".to_string()));
    assert!(
        !names.contains(&"root-hidden.log".to_string()),
        "the repository root's .gitignore applies while walking a child directory"
    );
    assert!(
        !names.contains(&"secret.log".to_string()),
        "the repo's in-subdirectory .gitignore still applies"
    );
}

#[test]
fn status_markers_attach_to_nodes() {
    let dir = TempDir::new();
    fs::write(dir.path().join("m.txt"), "m").unwrap();
    let mut map = BTreeMap::new();
    map.insert(PathBuf::from("m.txt"), Status::Modified);

    let mut model = TreeModel::new(dir.path());
    model.set_status(&map);
    let node = model
        .visible_nodes()
        .into_iter()
        .find(|n| n.path.ends_with("m.txt"))
        .unwrap();
    assert_eq!(node.status, Some(Status::Modified)); // AC-7 (tree side)
}

/// A small deterministic generator, so a failure names a seed that reproduces it.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n
    }
    /// Names that sort next to each other, so a prefix (`a`, `a-b`, `a.b`, `ab`) is never mistaken
    /// for a parent, and few enough that one path is often both a file and a directory.
    fn path(&mut self, max_depth: usize) -> PathBuf {
        // Two names that read the same as text, and are not.
        #[cfg(unix)]
        let raw = [b"\xfe", b"\xff"].map(|raw| OsString::from_vec(raw.to_vec()));
        #[cfg(not(unix))]
        let raw = [OsString::from("y"), OsString::from("z")];
        let text = ["a", "a-b", "a.b", "ab", "B", "é"].map(OsString::from);
        let names = [&text[..], &raw[..]].concat();
        (0..=self.below(max_depth))
            .map(|_| names[self.below(names.len())].clone())
            .collect()
    }
    fn changes(&mut self, max: usize, depth: usize) -> BTreeMap<PathBuf, Status> {
        const ALL: [Status; 4] = [
            Status::Modified,
            Status::Added,
            Status::Deleted,
            Status::Untracked,
        ];
        (0..self.below(max + 1))
            .map(|_| (self.path(depth), ALL[self.below(4)]))
            .collect()
    }
}

/// What a row is, without the row type's own methods.
type Row = (
    PathBuf,
    NodeKind,
    usize,
    bool,
    Option<Status>,
    bool,
    Option<String>,
);

fn row(n: &Node) -> Row {
    (
        n.path.clone(),
        n.kind,
        n.depth,
        n.expanded,
        n.status,
        n.dir_dirty,
        n.label.clone(),
    )
}

/// The changed-only tree from its definition, looking at every path for every question.
struct Model<'a> {
    root: &'a Path,
    changed: &'a BTreeMap<PathBuf, Status>,
    markers: &'a BTreeMap<PathBuf, Status>,
    compact: bool,
}

impl Model<'_> {
    fn holds_change(&self, dir: &Path) -> bool {
        let mut all = self.markers.keys().chain(self.changed.keys());
        all.any(|p| p != dir && p.starts_with(dir))
    }

    /// The immediate children of `dir`: folders by name, then files by name.
    fn children(&self, dir: &Path) -> Vec<(PathBuf, NodeKind)> {
        let level = dir.components().count() + 1;
        let mut dirs = std::collections::BTreeSet::new();
        let mut files = std::collections::BTreeSet::new();
        for path in self
            .changed
            .keys()
            .filter(|p| *p != dir && p.starts_with(dir))
        {
            let child: PathBuf = path.components().take(level).collect();
            if path.components().count() > level {
                dirs.insert(child);
            } else {
                files.insert(child);
            }
        }
        let dirs = dirs.into_iter().map(|p| (p, NodeKind::Dir));
        dirs.chain(files.into_iter().map(|p| (p, NodeKind::File)))
            .collect()
    }

    fn rows(&self, dir: &Path, depth: usize, out: &mut Vec<Row>) {
        for (mut path, kind) in self.children(dir) {
            let mut label = None;
            let folds = self.compact && kind == NodeKind::Dir;
            while folds && let [(only, NodeKind::Dir)] = &self.children(&path)[..] {
                let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
                let so_far = label.unwrap_or_else(|| name(&path));
                label = Some(format!("{so_far}/{}", name(only)));
                path = only.clone();
            }
            let status = self.markers.get(&path).or_else(|| self.changed.get(&path));
            let is_dir = kind == NodeKind::Dir;
            out.push((
                self.root.join(&path),
                kind,
                depth,
                is_dir,
                status.copied(),
                is_dir && self.holds_change(&path),
                label,
            ));
            if is_dir {
                self.rows(&path, depth + 1, out);
            }
        }
    }
}

/// However the changed-only tree finds a folder's children, it must list the rows its definition
/// gives: same order, labels, depths, markers and dots, folded or not.
#[test]
fn changed_only_rows_match_their_definition_on_generated_change_sets() {
    let root = Path::new("root");
    for seed in 0..2_000u64 {
        let mut rng = Rng(seed);
        let (changed, markers) = (rng.changes(14, 5), rng.changes(6, 5));
        for compact in [false, true] {
            let mut expected = Vec::new();
            Model {
                root,
                changed: &changed,
                markers: &markers,
                compact,
            }
            .rows(Path::new(""), 0, &mut expected);

            let mut model = TreeModel::new(root);
            model.set_compact_dirs(compact);
            // A second set replaces the first completely.
            model.set_changed_only(true, &rng.changes(8, 3));
            model.set_changed_only(true, &changed);
            model.set_status(&markers);
            let rows: Vec<Row> = model.visible_nodes().iter().map(row).collect();
            assert_eq!(rows, expected, "seed {seed}, compact {compact}");
        }
    }
}

/// The full tree's folder dots, on real folders whose names are prefixes of one another.
#[test]
fn a_folder_is_dirty_exactly_when_a_change_lies_beneath_it() {
    let dir = TempDir::new();
    for seed in 0..200u64 {
        // macOS refuses to create a folder whose name is not text.
        let on_disk = (seed..)
            .map(|s| Rng(s).path(3))
            .find(|p| p.to_str().is_some());
        fs::create_dir_all(dir.path().join(on_disk.unwrap())).unwrap();
    }
    let mut model = TreeModel::new(dir.path());
    let mut next = 0;
    while let Some(node) = model.visible_nodes().get(next).cloned() {
        model.expand(&node.path);
        next += 1;
    }
    for seed in 0..300u64 {
        let mut rng = Rng(seed);
        let (changed, markers) = (rng.changes(3, 4), rng.changes(3, 4));
        model.set_changed_only(false, &changed);
        model.set_status(&markers);
        for node in model.visible_nodes() {
            let rel = node.path.strip_prefix(dir.path()).unwrap();
            let mut all = markers.keys().chain(changed.keys());
            let expected = all.any(|p| p != rel && p.starts_with(rel));
            assert_eq!(node.dir_dirty, expected, "seed {seed}: {rel:?}");
        }
    }
}
