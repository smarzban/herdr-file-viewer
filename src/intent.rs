//! Intents — the viewer's complete, closed vocabulary of user actions.
//!
//! The Input Dispatcher (`crate::input::decode`) decodes key events into these against the
//! session bindings; the Session Controller consumes them. The set deliberately contains no
//! file/git mutation intent (AC-N3). An annotation action may edit session-only in-memory state,
//! but never repository data.
//! The editor hand-off is [`Intent::OpenInEditor`], which launches an *external* editor (Editor
//! Launcher) — it never modifies a file in-pane.

/// A single user action, decoded from a key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Intent {
    /// Move the tree cursor up one row.
    NavUp,
    /// Move the tree cursor down one row.
    NavDown,
    /// Move up by one screenful: the content pane scrolls back a page when focused, otherwise the
    /// tree cursor jumps a page. The distance is the focused pane's live height, so it tracks that
    /// pane as it is resized. Read-only movement, like [`Intent::NavUp`].
    PageUp,
    /// Move down by one screenful, the counterpart to [`Intent::PageUp`]. Bound to `Space` as well
    /// as `PageDown`, following the pager convention (`less`, `more`, `man`, and so `bat`).
    PageDown,
    /// Expand the selected directory (AC-3).
    Expand,
    /// Collapse the selected directory (AC-3).
    Collapse,
    /// Close every open directory in the tree, at every depth. Read-only.
    CloseAll,
    /// Activate the selected node (Enter / double-click): expand/collapse a directory, or open
    /// a file in zoom mode (content pane full-screen). Never an edit — the editor hand-off
    /// stays on [`Intent::OpenInEditor`] (AC-N3).
    Activate,
    /// Toggle full-screen reading of the selected **file**. When the pane is not full-screen, open
    /// the file in the in-plugin zoom (content pane fills the frame, focused — like
    /// [`Intent::Activate`] on a file) AND zoom this pane in herdr (`pane zoom --current --on`), so
    /// the file takes over the whole terminal, not just the plugin's split. When the pane is
    /// already full-screen, reverse it: un-zoom the pane (`--off`) and restore the two-column split.
    /// The toggle is driven by the viewer's own record of whether it opened the host zoom, so it
    /// works with or without a live herdr, and every other exit path (`Esc`/`q`, the `z` zoom
    /// toggle, a worktree re-root, quit) releases the host zoom too — the pane never lingers
    /// full-screen behind the split. On a **directory** (only reachable when not full-screen) it
    /// behaves like [`Intent::Activate`] (expand/collapse). Read-only: the herdr pane zoom is a host
    /// **layout** op, never a file/git mutation (AC-N1/N3), and best-effort — it degrades to the
    /// in-plugin zoom when herdr is absent. Bound to `Z` (Shift+`z`) only — no event hook.
    OpenFullscreen,
    /// Reveal/hide gitignored files (AC-5).
    ToggleIgnore,
    /// Hide/reveal dot-prefixed ("hidden") files and folders (#46) — a tree filter, independent
    /// of the gitignore toggle. Read-only.
    ToggleHidden,
    /// Restrict the tree to changed files / restore the full tree (AC-6).
    ToggleChangedOnly,
    /// Toggle git-status mode: filter the tree to current working-tree status and force
    /// working-tree diffs in the content pane (file or directory-scoped). Mutually exclusive
    /// with [`Intent::ToggleChangedOnly`] (which stays baseline-aware for branch review).
    ToggleStatusMode,
    /// Switch the diff baseline between base-branch and HEAD (AC-16).
    ToggleBaseline,
    /// Cycle the Diff/FullDiff renderer: `delta` unified → side-by-side → plain `git diff`.
    /// Read-only — it only changes presentation, never files or git state.
    CycleDiffRender,
    /// Cycle the content pane's view mode over the applicable set (AC-11).
    CycleView,
    /// Hand the selected file off to an external editor (AC-19).
    OpenInEditor,
    /// Open the selected entry with the OS default application (`O`). Read-only external
    /// hand-off — launches another process, never modifies the file (AC-1, AC-N1). Non-blocking
    /// (does not suspend the TUI).
    OpenWithApp,
    /// Reveal the selected entry in the OS file manager (`R`). Read-only external hand-off
    /// (AC-2, AC-N1). Non-blocking.
    RevealInFileManager,
    /// Copy the selected node's **repo-relative** path to the clipboard (e.g. `src/app.rs`).
    /// Read-only — it copies a path string, never reads or writes the file's contents (AC-N3).
    CopyRepoPath,
    /// Copy the selected node's **absolute** path to the clipboard. Read-only, like
    /// [`Intent::CopyRepoPath`] — no file contents are touched.
    CopyAbsPath,
    /// Open the annotation editor for the selected file. Saving changes session-only in-memory
    /// annotation state; it never writes a file or mutates git.
    AddAnnotation,
    /// Open the session-only annotation overview. Viewing it never touches files or git.
    ShowAnnotations,
    /// Cycle focus among the tree, active preview, and pinned preview (AC-21).
    ToggleFocus,
    /// Narrow the tree column (move the tree/content divider left).
    ShrinkTree,
    /// Widen the tree column (move the tree/content divider right).
    GrowTree,
    /// Shrink the frozen preview's share of the preview area by five percentage points. Inert
    /// without a pin; it never moves the outer tree/content divider.
    ShrinkPreview,
    /// Grow the frozen preview's share of the preview area by five percentage points. Inert
    /// without a pin; it never moves the outer tree/content divider.
    GrowPreview,
    /// Force content-line wrapping on/off, overriding the per-mode default (so long lines in
    /// code and diffs can be wrapped on demand instead of truncated).
    ToggleWrap,
    /// Hide the tree so the content pane fills the frame / restore the two-column layout — a
    /// pure layout toggle for reading a file full-screen.
    ToggleZoom,
    /// Pin or unpin the settled active file preview as an in-memory reference alongside the
    /// active preview. Read-only: pinning clones an already-rendered document and never starts a
    /// render, touches a file, or mutates git. While git is being asked for the branch, the pin waits
    /// for its name.
    PinPreview,
    /// Re-read git state (working-tree status + changed-set) and re-render, so the viewer picks
    /// up changes made outside it — a merge, pull, or commit in another pane. Read-only.
    Refresh,
    /// Dismiss the advisory row for this session and remember its Spotlight across launches.
    /// Release notices remain session-only. Only plugin-owned advisory storage is touched;
    /// viewed files and git remain read-only.
    DismissUpdate,
    /// Open the worktree picker to re-root the viewer at another git worktree of the current
    /// repository (the worktree switch). Read-only — it re-roots the in-pane view; it never
    /// checks out a branch or mutates any worktree (AC-N1/N2). The picker is keyboard-operable
    /// (AC-5); a switch happens ONLY in response to this explicit action (AC-N5).
    SwitchWorktree,
    /// Open the go-to-file finder overlay to navigate to any file in the repository by
    /// typing a fuzzy query. Read-only — it navigates the viewer's selection; it never
    /// modifies any file (AC-1, AC-N1, AC-N3).
    OpenFinder,
    /// Open project-wide literal content search. Results identify the root-relative file and source
    /// line; confirming one reveals that file in source view and jumps to the line. The scan is
    /// read-only and follows the current ignored-file visibility (`i`).
    OpenProjectSearch,
    /// Open the go-to-line prompt to scroll the content pane to a source line by number.
    /// Read-only navigation — it only moves the in-pane scroll; no file or git mutation
    /// (AC-1, AC-N1). Opens for any selected **file**, in every view: in a source-mapped
    /// (syntax/content) view the jump is immediate; in a transformed view (rendered-markdown /
    /// diff / full-diff) confirming auto-switches the file to the source-mapped view and jumps
    /// once it re-renders (AC-7, revised). With nothing / a directory selected it shows a notice
    /// and opens nothing. Opened only by the explicit `:` key — no event hook (AC-N6).
    OpenGoToLine,
    /// Open the search prompt at the bottom of the content pane (`/`). Read-only navigation —
    /// search moves highlight/scroll only; no file or git mutation (AC-8, AC-N1, AC-N3).
    /// Unlike `:` (go-to-line) the search prompt opens in **every** view mode — it is not
    /// view-gated. Opened only by the explicit `/` key — no event hook (AC-N6).
    OpenSearch,
    /// Open the in-app help overlay (`?` key) showing the What's New and About sections.
    /// Read-only — touches only in-memory UI state; no file, git, or network access
    /// (AC-1, AC-6, AC-19, AC-N1, AC-N3, AC-N4). Opened only by the explicit `?` key —
    /// no event hook (AC-N4).
    ShowHelp,
    /// Advance to the next match, wrapping at the end of the match list. Read-only navigation —
    /// scroll/highlight only, no mutation (AC-19, AC-N1, AC-N3). A no-op when there is no
    /// committed search with ≥1 match. Bound to `n` only — no event hook (AC-N6).
    NextMatch,
    /// Retreat to the previous match, wrapping at the start of the match list. Read-only
    /// navigation — scroll/highlight only, no mutation (AC-19, AC-N1, AC-N3). A no-op when there
    /// is no committed search with ≥1 match. Bound to `N` only — no event hook (AC-N6).
    PrevMatch,
    /// Jump the tree cursor to the **next changed file**, wrapping past the last one with a
    /// notice. Traverses the active changed-set (baseline-aware, or the working-tree status while
    /// status mode is on) in the order the tree renders those files — directories before files at
    /// each level, so the wrap notice means exactly "past the last row, back to the first" —
    /// expanding a collapsed directory when the next changed file is inside one, so a review can
    /// step file to file without hunting the tree.
    /// Read-only navigation: cursor and expansion state only, no file or git mutation (AC-N1,
    /// AC-N3). A no-op outside a git repository or with an empty changed-set. Bound to `]` only —
    /// no event hook (AC-N6).
    NextChanged,
    /// Jump the tree cursor to the **previous changed file**, wrapping past the first one with a
    /// notice — the mirror of [`Intent::NextChanged`], same set, same order, same read-only
    /// guarantees. Bound to `[` only — no event hook (AC-N6).
    PrevChanged,
    /// Scroll the tree pane left by the horizontal step (AC-18: the tree's h-scroll was
    /// mouse-only; this key makes it keyboard-reachable). Read-only navigation — it only
    /// adjusts an in-memory scroll offset; no file or git mutation (AC-N1, AC-N3). Bound to
    /// `H` (Shift+`h`) only — no event hook (AC-N6). Inert unless the tree is focused.
    TreeScrollLeft,
    /// Scroll the tree pane right by the horizontal step (AC-18), or enter line-select when the
    /// content pane is focused. Read-only: on tree focus it only moves the in-pane scroll, like
    /// [`Intent::TreeScrollLeft`]; on content focus it opens line-select. Bound to `L`
    /// (Shift+`l`) only; no event hook (AC-N6). Inert on pinned focus.
    TreeScrollRight,
    /// Close the viewer and return control to the prior pane (AC-20).
    Close,
}

impl Intent {
    /// Every intent variant — lets the dispatcher and tests enumerate the closed set so
    /// keyboard-completeness (AC-18) and the no-file/git-mutation invariant (AC-N3) stay checkable.
    pub const ALL: [Intent; 46] = [
        Intent::NavUp,
        Intent::NavDown,
        Intent::PageUp,
        Intent::PageDown,
        Intent::Expand,
        Intent::Collapse,
        Intent::CloseAll,
        Intent::Activate,
        Intent::OpenFullscreen,
        Intent::ToggleIgnore,
        Intent::ToggleHidden,
        Intent::ToggleChangedOnly,
        Intent::ToggleStatusMode,
        Intent::ToggleBaseline,
        Intent::CycleDiffRender,
        Intent::CycleView,
        Intent::OpenInEditor,
        Intent::OpenWithApp,
        Intent::RevealInFileManager,
        Intent::CopyRepoPath,
        Intent::CopyAbsPath,
        Intent::AddAnnotation,
        Intent::ShowAnnotations,
        Intent::ToggleFocus,
        Intent::ShrinkTree,
        Intent::GrowTree,
        Intent::ShrinkPreview,
        Intent::GrowPreview,
        Intent::ToggleWrap,
        Intent::ToggleZoom,
        Intent::PinPreview,
        Intent::Refresh,
        Intent::DismissUpdate,
        Intent::SwitchWorktree,
        Intent::OpenFinder,
        Intent::OpenProjectSearch,
        Intent::OpenGoToLine,
        Intent::OpenSearch,
        Intent::NextMatch,
        Intent::PrevMatch,
        Intent::NextChanged,
        Intent::PrevChanged,
        Intent::TreeScrollLeft,
        Intent::TreeScrollRight,
        Intent::ShowHelp,
        Intent::Close,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn intent_effects_never_mutate_files_or_git_and_classify_annotation_edits() {
        // AC-N3: this exhaustive match fails to compile when a variant is added, forcing an
        // explicit repository-mutation decision. AddAnnotation is intentionally distinguished as
        // a possible session-only annotation edit; it still cannot write files or mutate git.
        for intent in Intent::ALL {
            let (mutates_file_or_git, may_edit_in_memory_annotations) = match intent {
                Intent::AddAnnotation => (false, true),
                Intent::NavUp
                | Intent::NavDown
                | Intent::PageUp
                | Intent::PageDown
                | Intent::Expand
                | Intent::Collapse
                | Intent::CloseAll
                | Intent::Activate
                | Intent::OpenFullscreen
                | Intent::ToggleIgnore
                | Intent::ToggleHidden
                | Intent::ToggleChangedOnly
                | Intent::ToggleStatusMode
                | Intent::ToggleBaseline
                | Intent::CycleDiffRender
                | Intent::CycleView
                | Intent::OpenInEditor
                | Intent::OpenWithApp
                | Intent::RevealInFileManager
                | Intent::CopyRepoPath
                | Intent::CopyAbsPath
                | Intent::ShowAnnotations
                | Intent::ToggleFocus
                | Intent::ShrinkTree
                | Intent::GrowTree
                | Intent::ShrinkPreview
                | Intent::GrowPreview
                | Intent::ToggleWrap
                | Intent::ToggleZoom
                | Intent::PinPreview
                | Intent::Refresh
                // Writes only the plugin-owned `spotlight-dismissal.json`, never viewed files or git.
                | Intent::DismissUpdate
                | Intent::SwitchWorktree
                | Intent::OpenFinder
                | Intent::OpenProjectSearch
                | Intent::OpenGoToLine
                | Intent::OpenSearch
                | Intent::NextMatch
                | Intent::PrevMatch
                | Intent::NextChanged
                | Intent::PrevChanged
                | Intent::TreeScrollLeft
                | Intent::TreeScrollRight
                | Intent::ShowHelp
                | Intent::Close => (false, false),
            };
            assert!(
                !mutates_file_or_git,
                "{intent:?} must not mutate files or git (AC-N3)"
            );
            assert_eq!(
                may_edit_in_memory_annotations,
                intent == Intent::AddAnnotation,
                "only AddAnnotation may edit session-only annotation state"
            );
        }
    }

    #[test]
    fn all_lists_every_variant_once() {
        // Each variant is one link in this exhaustive match. Adding a variant fails to compile
        // until it is inserted here, and walking the links builds a list independent of
        // Intent::ALL. Same set and same length means ALL is exactly these variants, once each.
        let mut listed = Vec::new();
        loop {
            let next = match listed.last().copied() {
                None => Intent::NavUp,
                Some(Intent::NavUp) => Intent::NavDown,
                Some(Intent::NavDown) => Intent::PageUp,
                Some(Intent::PageUp) => Intent::PageDown,
                Some(Intent::PageDown) => Intent::Expand,
                Some(Intent::Expand) => Intent::Collapse,
                Some(Intent::Collapse) => Intent::CloseAll,
                Some(Intent::CloseAll) => Intent::Activate,
                Some(Intent::Activate) => Intent::OpenFullscreen,
                Some(Intent::OpenFullscreen) => Intent::ToggleIgnore,
                Some(Intent::ToggleIgnore) => Intent::ToggleHidden,
                Some(Intent::ToggleHidden) => Intent::ToggleChangedOnly,
                Some(Intent::ToggleChangedOnly) => Intent::ToggleStatusMode,
                Some(Intent::ToggleStatusMode) => Intent::ToggleBaseline,
                Some(Intent::ToggleBaseline) => Intent::CycleDiffRender,
                Some(Intent::CycleDiffRender) => Intent::CycleView,
                Some(Intent::CycleView) => Intent::OpenInEditor,
                Some(Intent::OpenInEditor) => Intent::OpenWithApp,
                Some(Intent::OpenWithApp) => Intent::RevealInFileManager,
                Some(Intent::RevealInFileManager) => Intent::CopyRepoPath,
                Some(Intent::CopyRepoPath) => Intent::CopyAbsPath,
                Some(Intent::CopyAbsPath) => Intent::AddAnnotation,
                Some(Intent::AddAnnotation) => Intent::ShowAnnotations,
                Some(Intent::ShowAnnotations) => Intent::ToggleFocus,
                Some(Intent::ToggleFocus) => Intent::ShrinkTree,
                Some(Intent::ShrinkTree) => Intent::GrowTree,
                Some(Intent::GrowTree) => Intent::ShrinkPreview,
                Some(Intent::ShrinkPreview) => Intent::GrowPreview,
                Some(Intent::GrowPreview) => Intent::ToggleWrap,
                Some(Intent::ToggleWrap) => Intent::ToggleZoom,
                Some(Intent::ToggleZoom) => Intent::PinPreview,
                Some(Intent::PinPreview) => Intent::Refresh,
                Some(Intent::Refresh) => Intent::DismissUpdate,
                Some(Intent::DismissUpdate) => Intent::SwitchWorktree,
                Some(Intent::SwitchWorktree) => Intent::OpenFinder,
                Some(Intent::OpenFinder) => Intent::OpenProjectSearch,
                Some(Intent::OpenProjectSearch) => Intent::OpenGoToLine,
                Some(Intent::OpenGoToLine) => Intent::OpenSearch,
                Some(Intent::OpenSearch) => Intent::NextMatch,
                Some(Intent::NextMatch) => Intent::PrevMatch,
                Some(Intent::PrevMatch) => Intent::NextChanged,
                Some(Intent::NextChanged) => Intent::PrevChanged,
                Some(Intent::PrevChanged) => Intent::TreeScrollLeft,
                Some(Intent::TreeScrollLeft) => Intent::TreeScrollRight,
                Some(Intent::TreeScrollRight) => Intent::ShowHelp,
                Some(Intent::ShowHelp) => Intent::Close,
                Some(Intent::Close) => break,
            };
            listed.push(next);
        }

        let listed_set: HashSet<Intent> = listed.iter().copied().collect();
        let all_set: HashSet<Intent> = Intent::ALL.iter().copied().collect();
        assert_eq!(
            listed_set, all_set,
            "Intent::ALL must contain exactly the variants named above"
        );
        assert_eq!(
            listed.len(),
            Intent::ALL.len(),
            "Intent::ALL must list each variant once"
        );
    }
}
