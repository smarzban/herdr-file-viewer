//! Apply git state to the tree — set working-tree markers + the baseline fallback, keep the
//! changed-only filter in sync, and the focus-gained refresh. Part of the Session Controller.
//! The re-root orchestration that drives these stays in mod.rs.

use super::*;

impl Controller {
    /// The pane regained focus (the run loop forwards herdr's focus events): re-read the world so
    /// external changes show. Still queries no git without a repo (AC-26), but it is no longer a
    /// bare no-op there: `refresh_git_state` also drops the tree's cached directory listings and
    /// fold shapes, and a directory outside a repo gains and loses files just the same.
    ///
    /// The content pane follows the same "focus is the refresh point" rule (#180):
    /// - The refresh can move the cursor to a different row (the selected file was deleted, or a
    ///   changed-only filter dropped it); if the selection changed, it gets a full render.
    /// - If the selection is unchanged but the open file's preview is stale (see
    ///   [`preview_refresh`](Self::preview_refresh)), it re-renders: through the scroll-preserving
    ///   reflow path when the view mode is the same (the user did not navigate, so their scroll
    ///   and any search survive), or as a fresh render from the top when the mode changed (a diff
    ///   that became a plain file after a commit has no row that lines up with the old offset).
    /// - Otherwise nothing is dispatched, the common case.
    ///
    /// While the preview is held ([`preview_held`](Self::preview_held)) neither render happens. A
    /// moved selection is rendered as soon as the hold ends
    /// ([`reconcile_deferred_preview`](Self::reconcile_deferred_preview)); an edit to the same file
    /// is caught by its stamp, which is kept, at the next focus-gain.
    pub fn handle_focus_gained(&mut self) -> Effects {
        self.refresh_git(GitRefresh::Focus);
        Effects::redraw()
    }

    /// Read git again and bring the preview along, as `cause` calls for: on this thread, or off it
    /// once [`set_background_refresh`](Self::set_background_refresh) is on.
    ///
    /// Off it, what the disk alone can answer still happens now: listings are re-read, a deleted
    /// file loses its row and an edited one reloads. Markers, filters, the branch name and a
    /// preview's view mode follow when git answers, through [`poll`](Self::poll).
    pub(super) fn refresh_git(&mut self, cause: GitRefresh) {
        // This takes the place of a first status that is still on its way, and with it what that
        // status would have owed the preview.
        let cause = match cause {
            GitRefresh::Focus if self.status_refresh_pending() => GitRefresh::Late,
            _ => cause,
        };
        let before = self.selected_row();
        if self.background_refresh && self.is_git_repo {
            self.tree.invalidate_disk_cache();
            self.request_git_state(cause);
        } else {
            self.refresh_git_state();
        }
        self.follow_git_state(cause, before);
    }

    /// Ask for git state off the input thread. For one root, at most one query runs and one more is
    /// owed: a request made while one runs may be about a change that one has already read past, so
    /// git is asked again when it is done, once, however many requests came in between.
    ///
    /// `r` and the editor's return don't wait for the running one: it is stopped and replaced. That
    /// is also the way past a git that hangs.
    pub(super) fn request_git_state(&mut self, cause: GitRefresh) {
        let replace = cause == GitRefresh::Fresh;
        // `Fresh` has had its render when it was asked for, so what is left of it is `Late`. And a
        // hold that begins while git runs puts off what the answer finds, it does not cancel it.
        let cause = match cause {
            GitRefresh::Focus if self.preview_held() => GitRefresh::Focus,
            _ => GitRefresh::Late,
        };
        if let Some(pending) = self.pending_git.as_mut().filter(|_| !replace) {
            // One answer will stand for every request so far, so it does what the most demanding
            // of them needs.
            if cause == GitRefresh::Late {
                pending.cause = cause;
            }
            pending.ask_again = true;
            return;
        }
        let git = Arc::clone(&self.git);
        let baseline = self.baseline;
        let (tx, rx) = mpsc::channel();
        let pending = PendingGit::new(rx, cause);
        let unwanted = Arc::clone(&pending.unwanted.0);
        let query = std::thread::Builder::new().spawn(move || {
            let give_up = || unwanted.load(Ordering::Acquire);
            // Contain a git-query panic so the thread can't abort the process — parity with the
            // render worker. On panic we simply don't send; `poll` handles the `Disconnected`
            // channel, so the markers just don't change rather than the viewer crashing.
            let answer = std::panic::catch_unwind(AssertUnwindSafe(|| {
                Some(GitAnswer {
                    state: git.refresh_unless(baseline, &give_up)?,
                    head: git.head_unless(&give_up),
                })
            }));
            if let Ok(Some(answer)) = answer {
                let _ = tx.send(answer); // receiver may be gone if re-rooted again — fine
            }
        });
        // With no thread to be had, it is as with a query that crashed: the next refresh asks again.
        self.pending_git = query.is_ok().then_some(pending);
        self.branch_known = false;
    }

    /// Apply git state that was asked for off-thread, if it has arrived, or stop waiting for it.
    /// Returns whether anything on screen may have changed.
    ///
    /// An answer that a newer request has overtaken is dropped unseen, and git asked again: a file
    /// changed and changed back would otherwise turn into its diff and back, and lose the reader's
    /// place on the way. So the state settles with the first query that no refresh interrupts.
    /// Dropping the pending query is how a newer synchronous read or a re-root rejects its answer.
    pub(super) fn poll_git_state(&mut self) -> bool {
        let Some(pending) = &self.pending_git else {
            return false;
        };
        let overdue = pending.asked.elapsed() >= REFRESH_PATIENCE;
        let answer = match pending.rx.try_recv() {
            Ok(answer) => Some(answer),
            Err(mpsc::TryRecvError::Empty) if !overdue => return false,
            Err(_) => None,
        };
        let Some(PendingGit {
            cause, ask_again, ..
        }) = self.pending_git.take()
        else {
            return false;
        };
        // Asking again sets the pending query anew, so for the render worker there is no moment
        // without one. A gap here would be as short as starting a thread; no test can force it.
        if ask_again {
            self.request_git_state(cause);
            return false;
        }
        let Some(GitAnswer {
            state: (status, changed),
            head,
        }) = answer
        else {
            // It crashed or hangs. The screen stays as it is, and the next refresh asks again.
            self.action_notice = Some("Git did not answer; refresh to ask again".into());
            self.settle_pending_pin();
            return true;
        };
        let before = self.selected_row();
        self.apply_git_state(&status, changed);
        if let Some(head) = head {
            self.learn_head(head);
        }
        // The preview was rendered against the state before this one, so a file whose status
        // changed is shown in its new view (changed → Diff, AC-9). A file it says nothing about
        // keeps its document, scroll and search.
        self.follow_git_state(cause, before);
        self.settle_pending_pin();
        true
    }

    /// Take over what git says about HEAD.
    fn learn_head(&mut self, head: (Option<String>, Option<String>)) {
        (self.current_branch, self.head_oid) = head;
        self.branch_known = true;
        self.name_document();
    }

    /// The branch to file a document under that was `named` when it was dispatched against `stamp`.
    ///
    /// The name stays while git says the same. A file that is still what it was then is the same on
    /// the branch git names now. Any other text may be from either of them.
    pub(super) fn branch_now(
        &self,
        named: &BranchState,
        stamp: Option<&PreviewStamp>,
    ) -> BranchState {
        let now = self.captured_branch();
        if !self.branch_known || *named == now {
            named.clone()
        } else if stamp.is_some_and(|stamp| !self.is_stale(stamp)) {
            now
        } else {
            BranchState::Unknown
        }
    }

    /// Bring the name of the document on screen up to date. Only a pin shows it, so nothing is
    /// rendered and everything else about the preview stays, a selection being made included.
    pub(super) fn name_document(&mut self) {
        let ActiveDisplay::Document(document) = &self.active_display else {
            return;
        };
        let branch = self.branch_now(document.origin().branch(), self.displayed_stamp.as_ref());
        if let ActiveDisplay::Document(document) = &mut self.active_display {
            document.set_branch(branch);
        }
    }

    /// The selected row's identity, for telling whether a refresh moved the selection.
    pub(super) fn selected_row(&self) -> Option<(PathBuf, NodeKind)> {
        self.tree.selected().map(|node| (node.path, node.kind))
    }

    /// Bring the preview in line with git state that was just applied, `before` being the row
    /// selected until then. This is the one place that decides it:
    ///
    /// - [`Fresh`](GitRefresh::Fresh) always renders from the top.
    /// - Otherwise a moved selection gets a full render, a stale preview the re-render
    ///   [`preview_refresh`](Self::preview_refresh) calls for, anything else nothing.
    /// - While the preview is held, a moved selection is rendered once the hold ends. Whether the
    ///   file on screen is stale is asked again then only for [`Late`](GitRefresh::Late) state.
    pub(super) fn follow_git_state(
        &mut self,
        cause: GitRefresh,
        before: Option<(PathBuf, NodeKind)>,
    ) {
        if cause == GitRefresh::Fresh {
            return self.dispatch_render();
        }
        let moved = self.selected_row() != before;
        if self.preview_held() {
            let owed = match cause {
                _ if moved => DeferredPreview::Render,
                GitRefresh::Late => DeferredPreview::Recheck,
                GitRefresh::Focus | GitRefresh::Fresh => DeferredPreview::None,
            };
            self.deferred_preview = self.deferred_preview.max(owed);
        } else if moved {
            self.dispatch_render();
        } else {
            self.refresh_stale_preview();
        }
        self.reread_unnamed();
    }

    /// Read the file on screen again when it changed together with the branch, so that nobody can tell
    /// which of them its text is from ([`branch_now`](Self::branch_now)). This happens once: what is
    /// asked for now has a name.
    pub(super) fn reread_unnamed(&mut self) {
        let unnamed = (self.active_document())
            .is_some_and(|document| document.origin().branch() == &BranchState::Unknown);
        if !self.branch_known || !unnamed {
            return;
        }
        if self.preview_held() {
            self.deferred_preview = self.deferred_preview.max(DeferredPreview::Recheck);
        } else {
            self.refresh_stale_preview();
        }
    }

    /// Re-render the selected file if its preview is stale.
    fn refresh_stale_preview(&mut self) {
        let Some(node) = self.tree.selected().filter(|n| n.kind == NodeKind::File) else {
            return;
        };
        match self.preview_refresh(&node.path) {
            Some(PreviewRefresh::Render) => self.dispatch_render(),
            Some(PreviewRefresh::Reflow(mode)) => self.dispatch_reflow(node.path, mode),
            None => {}
        }
    }

    /// Whether replacing the displayed document now would clobber something the user is in the
    /// middle of: a render still in flight that carries a queued go-to-line or line-select entry
    /// (superseding it would drop that entry, which is keyed to its seq), or an open `L` line
    /// selection — also once `a` has turned it into the annotation editor — whose marker indexes
    /// the current body, so a reload under it would make `y` copy (or the note annotate) different
    /// lines than were selected.
    pub(super) fn preview_held(&self) -> bool {
        let latest = self.latest_seq;
        self.pending_goto.is_some_and(|(seq, _)| seq == latest)
            || self.pending_line_select == Some(latest)
            || self.modal.line_select().is_some()
            || self
                .annotation_editor()
                .is_some_and(AnnotationEditorState::holds_line_selection)
    }

    /// Do what was put off while the preview was held, once nothing holds it. Called wherever a hold
    /// ends, so the pane never lags behind the tree with no selection open to explain it: the keys
    /// that act on the tree's file (`e`, `y`, `a`) and the document on screen agree again.
    pub(super) fn reconcile_deferred_preview(&mut self) {
        if self.preview_held() {
            return;
        }
        // What a focus-gain under the hold left to a later refresh is free to happen now. If another
        // hold begins before git answers, it only puts that off.
        if let Some(pending) = &mut self.pending_git {
            pending.cause = GitRefresh::Late;
        }
        match std::mem::take(&mut self.deferred_preview) {
            DeferredPreview::None => {}
            DeferredPreview::Reflow => self.rerender_after_resize(),
            // A resize put off under the same hold needs nothing here: the next frame sees that the
            // text was laid out for another pane.
            DeferredPreview::Recheck => self.refresh_stale_preview(),
            DeferredPreview::Render => self.dispatch_render(),
        }
    }

    /// Put off a reflow of `path` at `mode` until the hold ends. A reflow keeps the scroll, so it
    /// only fits the view that was dispatched; if that has changed since (the file gained a git
    /// status), it takes a fresh render.
    pub(super) fn defer_reflow(&mut self, path: &Path, mode: ViewMode) {
        let same_view = self
            .preview_stamp
            .as_ref()
            .is_some_and(|s| s.path == path && s.mode == mode);
        let wanted = if same_view {
            DeferredPreview::Reflow
        } else {
            DeferredPreview::Render
        };
        self.deferred_preview = self.deferred_preview.max(wanted);
    }

    /// How the settled preview of `path` must re-render, if at all: it is stale when the file's
    /// stamp moved since its render was dispatched, its git status differs from the one it was
    /// rendered with, or — for a diff — HEAD moved (a partial commit, an amend, a reset) while both stayed put.
    /// A view-mode change re-renders from the top; anything else reflows in place.
    ///
    /// Not asked while the preview is held ([`preview_held`](Self::preview_held)); the stamp is
    /// kept, so the next focus-gain catches up. Any other in-flight render (a resize reflow) is
    /// simply superseded, like a resize superseding another.
    ///
    /// Everything is compared against the dispatch-time [`PreviewStamp`], never against the state
    /// just before this refresh: a change seen by a deferred focus-gain, or applied by `r` or an
    /// editor return after the render was dispatched, must still reload the next time.
    fn preview_refresh(&self, path: &Path) -> Option<PreviewRefresh> {
        let stamp = self.preview_stamp.as_ref().filter(|s| s.path == path)?;
        let mode = self.effective_mode(path);
        if mode != stamp.mode {
            return Some(PreviewRefresh::Render);
        }
        self.is_stale(stamp).then_some(PreviewRefresh::Reflow(mode))
    }

    /// Whether what a preview was dispatched against has changed since.
    fn is_stale(&self, stamp: &PreviewStamp) -> bool {
        stamp.file != FileStamp::of(&stamp.path)
            || stamp.status != self.change_status(&stamp.path)
            || stamp.head != self.head_token(stamp.mode)
    }

    /// What a `mode` preview depends on beyond the file and its status: HEAD's commit for a diff
    /// (it is taken against HEAD or HEAD's merge-base), nothing for a content view.
    fn head_token(&self, mode: ViewMode) -> Option<String> {
        matches!(mode, ViewMode::Diff | ViewMode::FullDiff)
            .then(|| self.head_oid.clone())
            .flatten()
    }

    /// Record what the preview of `path` at `mode` was dispatched against, for
    /// [`preview_refresh`](Self::preview_refresh). Called from each content dispatch.
    pub(super) fn stamp_preview(&mut self, path: &Path, mode: ViewMode) {
        self.preview_stamp = Some(PreviewStamp {
            path: path.to_path_buf(),
            file: FileStamp::of(path),
            status: self.change_status(path),
            mode,
            head: self.head_token(mode),
        });
    }

    /// Store the baseline-dependent changed-set in the tree even while `c` is off: full-tree
    /// markers and dirty-directory dots also use it as a fallback to working-tree status.
    /// Status mode (`d`) keeps its separate working-tree filter from [`Self::git_status`].
    ///
    /// A new changed-set can name files the cached listings predate, so they are dropped first,
    /// before anything reads the tree against it. That covers the callers that do not go through
    /// [`refresh_git_state`](Self::refresh_git_state): `b`, and an answer from off the input thread.
    pub(super) fn set_changed(&mut self, changed: BTreeMap<PathBuf, Status>) {
        self.changed = changed;
        self.tree.invalidate_disk_cache();
        if !self.status_mode {
            self.tree.set_changed_only(self.changed_only, &self.changed);
        }
    }

    /// Push a freshly-queried git status + changed-set onto the tree together: per-node status
    /// markers (AC-7), the cached working-tree status for status mode (`d`), and the
    /// baseline-dependent changed-set for `c` (AC-16). Callers source `changed` differently —
    /// synchronously (`refresh_git_state`) or from the off-thread re-root fetch (`poll`).
    pub(super) fn apply_git_state(
        &mut self,
        status: &BTreeMap<PathBuf, Status>,
        changed: BTreeMap<PathBuf, Status>,
    ) {
        let seen = std::mem::take(&mut self.git_status);
        if self.expand_changed {
            self.expand_new_changes(status, &seen);
        }
        self.git_status = status.clone();
        self.tree.set_status(status);
        self.set_changed(changed);
        // Status mode filters from working-tree status; re-apply after a refresh so external
        // edits (focus-gain / `r`) update the filtered tree without leaving the mode.
        if self.status_mode {
            self.tree.set_changed_only(true, &self.git_status);
        }
    }

    /// Open the folders of each file in `status` that is not in `seen`, so new work shows without
    /// hunting for it. Only NEW paths: a folder the user collapsed stays closed while its changes
    /// are ones they have already seen. A deleted file has no row to open to. The tree anchors its
    /// cursor to the selected path, so a folder opening above it leaves the selection in place.
    pub(super) fn expand_new_changes(
        &mut self,
        status: &BTreeMap<PathBuf, Status>,
        seen: &BTreeMap<PathBuf, Status>,
    ) {
        for (rel, st) in status {
            if *st != Status::Deleted && !seen.contains_key(rel) {
                self.tree.expand_to(&self.root.join(rel));
            }
        }
    }

    /// Re-query git for the working-tree status (tree markers, AC-7) and the changed-set
    /// against the active baseline (AC-16), updating the tree caches. Without a repo only the
    /// tree's cached directory listings and fold shapes are dropped (AC-26 — no git is queried).
    /// Runs on the calling thread: at launch, for `b` while an answer is still on its way, and for
    /// every refresh of a controller without [`set_background_refresh`](Self::set_background_refresh).
    /// Never on the hot navigation path, where the diff is fetched off-thread (AC-23).
    pub(super) fn refresh_git_state(&mut self) {
        // Before the repo guard: this is the viewer's "the world may have moved" moment, and a
        // directory without a repo still gains and loses files. The tree caches its directory
        // listings and fold shapes, so these deliberate, infrequent occasions are where it re-reads.
        self.tree.invalidate_disk_cache();
        if !self.is_git_repo {
            return;
        }
        let (status, changed) = self.git.refresh(self.baseline);
        self.apply_git_state(&status, changed);
        // Refresh the cached branch too: `refresh_git_state` runs on `r`,
        // editor-return, and focus-gain to pick up EXTERNAL git changes — so an external
        // `git checkout` must update the tree's bottom-border branch, not just status/changed-set.
        // Without this the label went stale. `git rev-parse` from the tree root resolves the repo
        // even when the root is a subdir; `None` on a detached HEAD (border omits the branch).
        // One `git rev-parse` reads HEAD's commit alongside it, for the focus-gain diff check.
        match crate::git::head_state_unless(&self.root, &|| false) {
            Some(head) => self.learn_head(head),
            None => self.branch_known = false,
        }
        // This has just produced the authoritative status/changed-set, so an older answer still on
        // its way must not later clobber it in `poll`. Invariant: every synchronous git-state
        // recompute invalidates a pending query.
        self.drop_pending_status();
        self.settle_pending_pin();
    }

    /// Drop any pending query so its answer cannot later overwrite a freshly-recomputed synchronous
    /// git state in [`poll`], or another root's. Must be called after every synchronous git-state
    /// recompute.
    pub(super) fn drop_pending_status(&mut self) {
        self.pending_git = None;
    }
}

/// One answer to "what does git say now", computed off the input thread.
pub(super) struct GitAnswer {
    state: StatusResult,
    /// The branch and HEAD's commit, unless there was no answer about them.
    head: Option<(Option<String>, Option<String>)>,
}

/// A git query running off the input thread.
pub(super) struct PendingGit {
    rx: mpsc::Receiver<GitAnswer>,
    /// What the answer has to do: [`Focus`](GitRefresh::Focus) or [`Late`](GitRefresh::Late).
    cause: GitRefresh,
    /// Whether a refresh was asked for while this query ran, so its answer may be outdated.
    pub(super) ask_again: bool,
    pub(super) asked: Instant,
    /// Stops git once nobody waits for the answer.
    pub(super) unwanted: SetOnDrop,
}

impl PendingGit {
    pub(super) fn new(rx: mpsc::Receiver<GitAnswer>, cause: GitRefresh) -> Self {
        Self {
            rx,
            cause,
            ask_again: false,
            asked: Instant::now(),
            unwanted: SetOnDrop(Arc::default()),
        }
    }
}

pub(super) struct SetOnDrop(pub(super) Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Why git state was read again, which decides what the preview does about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GitRefresh {
    /// Launch, `r`, or back from the editor: show the file afresh, from the top.
    Fresh,
    /// The pane regained focus: the user did not navigate, so they keep their place. An edit found
    /// while the preview is held waits for the next refresh.
    Focus,
    /// The answer to a query off the input thread, for a refresh or a switched worktree. What it finds
    /// about the open file is done when a hold ends, not left to a refresh that may never come.
    Late,
}

/// What a held preview ([`Controller::preview_held`]) still has to do once released. Ordered: a
/// render also lays the document out afresh, so it covers a reflow and is never downgraded to one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DeferredPreview {
    #[default]
    None,
    /// The pane was resized: lay the same document out at the new width.
    Reflow,
    /// Git state changed underneath: ask again whether the document is stale.
    Recheck,
    /// The selection moved, so the pane shows another file than the tree.
    Render,
}

/// How a stale preview re-renders on focus-gain.
pub(super) enum PreviewRefresh {
    /// The view mode changed: a fresh render from the top.
    Render,
    /// Same mode: reload in place at this mode, keeping scroll and search.
    Reflow(ViewMode),
}

/// What the latest content dispatch rendered: the file, its [`FileStamp`], git status and view
/// mode, and for a diff the HEAD commit it was taken against.
#[derive(Clone)]
pub(super) struct PreviewStamp {
    path: PathBuf,
    file: Option<FileStamp>,
    status: Option<Status>,
    mode: ViewMode,
    head: Option<String>,
}

/// A cheap change tell for a file on disk: its length and modification time (no content hash).
/// Length is the reliable half — a same-length rewrite inside a coarse-mtime filesystem's tick can
/// go unseen — while mtime catches the rest. `None` when the file cannot be read (e.g. deleted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    pub(super) fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}
