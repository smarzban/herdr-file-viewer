//! Session Controller — orchestrate intents into coordinated state changes.
//!
//! Holds the ephemeral session state (root, git-presence, baseline, filter flags, per-file
//! view overrides, cursor/expansion via the Tree Model, focus) and turns each [`Intent`]
//! into state mutations plus a set of [`Effects`] the run loop acts on (redraw, quit,
//! force-clear). The side-effecting components — Git Service, Content
//! Renderer, Editor Launcher — are reached through injected traits so the controller is
//! unit-testable with stubs; the Tree Model is the one read-only component it drives
//! directly. No intent edits a file (AC-N3); git-only intents are inert when not in a repo
//! (AC-26); a component failure becomes a non-fatal notice, never a crash.
//!
//! **Rendering is off the input thread (AC-23).** Selecting a file *dispatches* a render
//! job to a worker thread that owns the Content Renderer; `handle()` returns immediately so
//! input never blocks on a slow external renderer. The finished text arrives later and is
//! drained by [`Controller::poll`], which the run loop calls each tick. Jobs carry a
//! monotonic sequence so a slow render for a file the user has since left is dropped rather
//! than clobbering the current selection.
//!
//! The `impl Controller` surface is split across feature submodules (each `use super::*` and adds
//! its own `pub(super)` methods to the same `Controller`): `help`, `finder`, `project_search`,
//! `picker`, `infile` (the bottom prompt), `lineselect`, `annotation`, `pinned`, `mouse` (column/tree
//! pointer handling), and `git_apply`. This module keeps the type definitions, construction, the
//! intent/poll/render core, and tree-navigation intents.

mod annotation;
mod finder;
mod git_apply;
mod help;
mod infile;
mod lineselect;
mod mouse;
mod picker;
mod pinned;
mod project_search;

use crate::annotation::AnnotationStore;
use crate::finder::FinderState;
use crate::focus_policy::{ActionTarget, PreviewTarget, next_focus, target_for};
use crate::git::{Baseline, Status};
use crate::help::{HelpSection, HelpSectionState, HelpState};
use crate::herdr::HerdrCli;
use crate::infile::{PromptMode, PromptState, SearchState};
use crate::intent::Intent;
use crate::picker::PickerState;
use crate::presenter::{
    AnnotationEditorKind, AnnotationEditorView, AnnotationIndicatorsView, AnnotationOverviewView,
    AnnotationRowView, AnnotationTargetView, CharSelView, ContentSearch, DiscardConfirmView,
    FinderKind, FinderView, Focus, HelpView, LineSelectView, PaneGeometry, PickerRowView,
    PickerView, PreviewProjection, PreviewViewports, ViewState,
};
use crate::preview::{
    BranchState, PreviewDocument, PreviewInteractionState, PreviewOrigin, PreviewPresentation,
    PreviewSelection, PreviewText,
};
use crate::project_search::ProjectSearchState;
use crate::render::Renderers;
use crate::rex::RexCli;
use crate::root::Resolved;
use crate::text_layout::{MarkedLines, RowMap, WrapIndex};
use crate::tree::{Node, NodeKind, TreeModel};
use crate::update::{self, NoticeSnapshot, UpdateState};
use crate::view_policy::{
    ChangedFileView, FileDescriptor, ViewMode, applicable_modes, default_mode,
};
use annotation::{AnnotationEditorState, AnnotationListState};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use git_apply::{DeferredPreview, GitRefresh, PendingGit, PreviewStamp};
use pinned::{PendingPin, PinnedSnapshot};
use ratatui::layout::Position;
use ratatui::text::{Line, Text};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

/// Clamp an interaction's viewport offsets to the preview it scrolls.
fn clamp_offsets(
    interaction: &mut PreviewInteractionState,
    rows: &RowMap,
    text: &PreviewText,
    wrap: bool,
) {
    interaction.vertical_scroll = interaction
        .vertical_scroll
        .min(max_scroll(interaction, rows));
    interaction.horizontal_scroll =
        interaction
            .horizontal_scroll
            .min(max_hscroll(interaction, text, wrap));
}

/// The largest valid vertical offset: the preview's rows minus the viewport height.
fn max_scroll(interaction: &PreviewInteractionState, rows: &RowMap) -> u16 {
    clamped_rows(rows).saturating_sub(interaction.viewport_height)
}

/// The largest valid horizontal offset: the widest line minus the viewport width. Zero while
/// wrapping, where no line overflows the pane.
fn max_hscroll(interaction: &PreviewInteractionState, text: &PreviewText, wrap: bool) -> u16 {
    if wrap {
        return 0;
    }
    (text.max_width().min(u16::MAX as usize) as u16).saturating_sub(interaction.viewport_width)
}

/// A preview's row count as a scroll offset can address it.
fn clamped_rows(rows: &RowMap) -> u16 {
    rows.total().min(u16::MAX as usize) as u16
}

/// Tree-column width as a percentage of the pane: its default and the bounds the resize keys
/// clamp to, so neither column can be squeezed to nothing.
// The split range is owned by `crate::config` (the single source of truth), so the config-value
// clamp (`resolve`) and this live keyboard/drag-resize clamp can never drift. `SPLIT_DEFAULT` seeds
// the initial `split_pct` before any `apply_tree_width` from the effective config.
const SPLIT_DEFAULT: u16 = crate::config::DEFAULT_TREE_WIDTH;
const SPLIT_MIN: u16 = crate::config::MIN_TREE_WIDTH;
const SPLIT_MAX: u16 = crate::config::MAX_TREE_WIDTH;
/// How many percentage points one resize keypress moves the divider.
const SPLIT_STEP: u16 = 5;
/// Bounds and one-key increment for the pinned/active preview divider. These are independent of
/// the outer tree/content split: a pin is the only precondition for mutating this ratio.
const PREVIEW_SPLIT_MIN: u16 = 20;
const PREVIEW_SPLIT_MAX: u16 = 80;
const PREVIEW_SPLIT_STEP: u16 = 5;
// The floor for an INTERACTIVE resize (grow/shrink keys, divider drag), below the config/startup
// floor `SPLIT_MIN`. A hand resize may pull the tree narrower than the startup minimum — down to the
// same 10% the Presenter's `columns()` renders at — so on a wide pane the tree can be shrunk below a
// `tree_max_cols`-capped default (which can sit below `SPLIT_MIN`, leaving "shrink" nowhere to go
// otherwise). `SPLIT_MIN` still bounds the config-seeded startup value; this only widens the
// interactive range.
const SPLIT_DRAG_MIN: u16 = 10;
/// How many columns one horizontal-scroll keypress moves the content pane.
const HSCROLL_STEP: u16 = 8;
/// How long a background refresh waits for git. Even a huge repository that nothing has read yet
/// answers sooner, and `r` replaces a refresh that hangs at once.
const REFRESH_PATIENCE: Duration = Duration::from_secs(30);
/// How long a [`Flash`] stays at full brightness before it starts to dim.
const FLASH_FULL: Duration = Duration::from_millis(1600);
/// How long a [`Flash`] lingers dimmed after [`FLASH_FULL`] before it disappears entirely. The
/// bright→dim→gone progression is the terminal-idiomatic "fade" for an auto-dismissing hint.
const FLASH_DIM: Duration = Duration::from_millis(700);
/// How long a launch open-target **range** keeps a passive content highlight. Display
/// only: no line-select modal, no key capture. Cleared early on content change or Esc.
const OPEN_RANGE_FLASH: Duration = Duration::from_secs(1);

/// A self-expiring, one-line status hint (e.g. "Diff: side-by-side" after `D`). Unlike
/// [`Controller::action_notice`] — which persists until the next intent because a failure message
/// must not vanish on its own — a flash fades on a timer: full brightness for [`FLASH_FULL`], then
/// dimmed for [`FLASH_DIM`], then removed. The event loop advances it via
/// [`Controller::tick_flash`].
struct Flash {
    text: String,
    /// When the flash switches from full brightness to dimmed.
    dim_at: Instant,
    /// When the flash disappears entirely.
    deadline: Instant,
    /// The phase currently reflected on screen, so [`Controller::tick_flash`] only asks for a
    /// redraw on a real transition (full→dim, or →gone) rather than every idle tick.
    dim: bool,
}

/// Inclusive 1-based source-line range to highlight passively after a launch open target.
struct OpenRangeFlash {
    start: usize,
    end: usize,
    deadline: Instant,
}
/// The help overlay's self-operating key-hints footer (AC-11) — at minimum how to switch sections
/// and how to close. Carried in `HelpView` so the Presenter stays mode-agnostic; matches the keys
/// `handle_help_key` actually handles (Tab/←→ switch · digits/1-9 also; Esc/q/`?` close).
const HELP_FOOTER_HINT: &str = "Tab/←→ switch · 1-9 jump · j/k scroll · Esc/q/? close";

/// Read-only git queries the controller coordinates. Behind a trait so tests stub it and
/// the run loop injects an implementation bound to the real repository. `Send + Sync` so the
/// diff query can run on the render worker thread, off the input path (AC-23).
pub trait GitService: Send + Sync {
    /// Working-tree status per repo-root-relative path (drives tree markers, AC-7).
    fn status(&self) -> BTreeMap<PathBuf, Status>;
    /// The set of files changed against `baseline` (drives the changed-only filter, AC-6,
    /// and is recomputed when the baseline toggles, AC-16).
    fn changed_set(&self, baseline: Baseline) -> BTreeMap<PathBuf, Status>;
    /// [`status`](Self::status) and [`changed_set`](Self::changed_set) for one refresh. The live
    /// service overrides it: the changed-set is built from the status, so asking for the two
    /// separately scans the working tree twice.
    fn refresh(&self, baseline: Baseline) -> StatusResult {
        (self.status(), self.changed_set(baseline))
    }
    /// Raw unified diff text for one repo-root-relative path against `baseline` (AC-9). With
    /// `full_context`, git emits the whole file as context (for the full-file diff view);
    /// otherwise it returns the compact hunks-only diff.
    fn diff(&self, rel_path: &Path, baseline: Baseline, full_context: bool) -> String;
    /// Raw unified diff for every tracked change under a repo-root-relative directory against
    /// `baseline`. Empty `rel_dir` means the whole tree root. Used by git-status mode (`d`)
    /// when a directory is selected.
    fn diff_directory(&self, rel_dir: &Path, baseline: Baseline) -> String;
    /// [`diff`](Self::diff), giving up with `None` once `superseded` says the answer is no longer
    /// wanted. The render worker asks this way, because it cannot start the next preview until the
    /// answer is in: a git that hangs would keep every later preview from showing. The live service
    /// overrides it.
    fn diff_unless(
        &self,
        rel_path: &Path,
        baseline: Baseline,
        full_context: bool,
        superseded: &dyn Fn() -> bool,
    ) -> Option<String> {
        let _ = superseded;
        Some(self.diff(rel_path, baseline, full_context))
    }
    /// [`diff_directory`](Self::diff_directory) on the same terms. A folder of new files takes one
    /// git call each, so a large one runs for seconds. The live service overrides it.
    fn diff_directory_unless(
        &self,
        rel_dir: &Path,
        baseline: Baseline,
        superseded: &dyn Fn() -> bool,
    ) -> Option<String> {
        let _ = superseded;
        Some(self.diff_directory(rel_dir, baseline))
    }
    /// [`refresh`](Self::refresh), giving up with `None` once `give_up` says so. A background refresh
    /// asks this way, so that a git that hangs can be stopped. The live service overrides it.
    fn refresh_unless(
        &self,
        baseline: Baseline,
        give_up: &dyn Fn() -> bool,
    ) -> Option<StatusResult> {
        let _ = give_up;
        Some(self.refresh(baseline))
    }
    /// The branch and HEAD's commit as they are now, or `None` when git has not said so by the time
    /// `give_up` does. The live service overrides it; one that does not has no answer.
    fn head_unless(&self, give_up: &dyn Fn() -> bool) -> Option<(Option<String>, Option<String>)> {
        let _ = give_up;
        None
    }
}

/// Which command the Diff/FullDiff views delegate to. Cycled by `D`:
/// `Delta` → `DeltaSideBySide` → `Raw` → `Delta`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffRenderMode {
    /// The configured `delta` renderer, unified (delta's default layout).
    #[default]
    Delta,
    /// The configured `delta` renderer with `--side-by-side` appended — old/new shown in two
    /// columns instead of interleaved.
    DeltaSideBySide,
    /// A plain, unstyled `git diff` passthrough — bypasses `delta` entirely.
    Raw,
}

impl DiffRenderMode {
    /// The next mode in the cycle (wraps at the end).
    pub fn next(self) -> Self {
        match self {
            DiffRenderMode::Delta => DiffRenderMode::DeltaSideBySide,
            DiffRenderMode::DeltaSideBySide => DiffRenderMode::Raw,
            DiffRenderMode::Raw => DiffRenderMode::Delta,
        }
    }

    /// A short human label for the flash hint shown when `D` cycles to this mode.
    pub fn label(self) -> &'static str {
        match self {
            DiffRenderMode::Delta => "Diff: unified",
            DiffRenderMode::DeltaSideBySide => "Diff: side-by-side",
            DiffRenderMode::Raw => "Diff: raw (plain git diff)",
        }
    }
}

/// The rendered content pane for one file: ingested text plus any non-fatal notices
/// (truncation AC-13, renderer fallback AC-25).
pub struct RenderResult {
    pub content: Text<'static>,
    pub notices: Vec<String>,
    /// The raw SOURCE lines behind a source-mapped (`SyntaxContent`) render — the file text the
    /// renderer was fed, split into lines, 1:1 with `content.lines` — so the copy paths can
    /// produce byte-faithful text (real tabs, no renderer decoration) and anchor the gutter
    /// width exactly instead of heuristically. `None` for transformed views (markdown / diffs,
    /// where no per-display-line source exists) and for providers that don't supply it; the
    /// copy paths then fall back to display-text extraction.
    pub source: Option<Vec<String>>,
}

/// Produce the content-pane text for `(file, mode)`. `Send` so the render worker can run it
/// on a worker thread (AC-23). Behind a trait so tests stub it instead of spawning glow/delta/bat.
pub trait ContentProvider: Send {
    fn render(&self, path: &Path, mode: ViewMode, raw_diff: Option<&str>) -> RenderResult;

    /// Render honoring the content pane's drawable text `width` (columns), so a width-sensitive
    /// delegate (glow, for markdown) can lay out and wrap tables to fit the pane rather than
    /// overflow it. `None` (or `0`) means "unknown / no bound" — behave exactly as [`render`].
    ///
    /// Defaulted to call [`render`], so a test double (which never spawns a real width-sensitive
    /// renderer) need not implement it; only the live [`LiveContent`] overrides it to thread the
    /// width into glow's `-w`.
    ///
    /// [`render`]: ContentProvider::render
    ///
    /// `diff_render_mode` picks which command the Diff/FullDiff modes delegate to — `delta`
    /// unified, `delta --side-by-side`, or a plain `git diff` passthrough (`D` cycles it).
    /// Ignored by every other mode.
    ///
    /// `width` is the width to wrap markdown at. `pane_width` is passed to delta's `--width` because
    /// the renderer is piped rather than attached to a terminal; it is ignored by every mode except
    /// Diff/FullDiff. Both are `None` when the view does not depend on the pane (unwrapped markdown,
    /// a raw diff, a code file), and before the pane is measured.
    fn render_at_width(
        &self,
        path: &Path,
        mode: ViewMode,
        raw_diff: Option<&str>,
        width: Option<u16>,
        pane_width: Option<u16>,
        diff_render_mode: DiffRenderMode,
    ) -> RenderResult {
        let _ = width;
        let _ = pane_width;
        let _ = diff_render_mode;
        self.render(path, mode, raw_diff)
    }
}

/// The outcome of an editor hand-off (AC-19). Distinguishing the failure modes lets the
/// controller word its user-facing notice correctly:
/// - [`EditorOutcome::TookOver`] — the editor ran and drew over the terminal; the run loop
///   must force a full repaint afterwards.
/// - [`EditorOutcome::NoTakeover`] — the hand-off returned without a terminal takeover (no
///   repaint/refresh needed); used by stubs and any future no-op path.
/// - [`EditorOutcome::NotLaunched`] — the editor process could not be started (e.g. missing
///   binary, no `$EDITOR` configured). The terminal was not handed over.
/// - [`EditorOutcome::NonZeroExit`] — the editor launched and ran, then exited with a
///   non-zero status. The hand-off took place; only the exit code signals a problem.
///
/// Behind the trait so the controller never edits or even spawns directly — and tests
/// launch nothing.
pub enum EditorOutcome {
    /// The editor took the terminal (it ran, with any exit status). The run loop forces a
    /// full repaint to recover from the screen the editor drew over.
    TookOver,
    /// The hand-off returned without a terminal takeover — no repaint or git refresh is
    /// needed. (Used by test stubs that don't really launch an editor, and any future no-op
    /// hand-off path.)
    NoTakeover,
    /// The editor process could not be started — nothing ran. `reason` is a short,
    /// user-facing message (e.g. "no editor configured (set $EDITOR)").
    NotLaunched(String),
    /// The editor launched and ran, then exited with a non-zero status. `detail` is a
    /// short, user-facing description of the status (e.g. "exit status: 1").
    NonZeroExit(String),
}

/// Why the content pane is empty — selects the empty-state copy shown instead of a blank
/// pane. A directory has nothing to render; an empty/zero-match tree (no files, or
/// a filter — changed-only / gitignore / hidden — that matched nothing) leaves no selection.
/// The label is a short, first-party, control-byte-free string rendered through the normal
/// content path (no AC-27 sanitization needed for static first-party text).
enum EmptyReason {
    /// A directory is selected — it has no file content to render.
    Directory,
    /// The tree is empty or a filter matched no files (no selection at all).
    NoFiles,
}

/// What the active content region currently displays.
///
/// Only `Document` is a settled file preview. Keeping loading, directory (including a rendered
/// status-mode directory diff), and empty-tree output as distinct variants makes it impossible to
/// mistake guidance or an in-flight placeholder for a pinnable file.
enum ActiveDisplay {
    Loading {
        content: PreviewText,
        previous_title: Option<String>,
        previous_presentation: Option<PreviewPresentation>,
        previous_origin: Option<PreviewOrigin>,
    },
    Directory {
        content: PreviewText,
        notices: Vec<String>,
        presentation: PreviewPresentation,
    },
    EmptyTree(PreviewText),
    Document(PreviewDocument),
}

impl ActiveDisplay {
    fn text(&self) -> &PreviewText {
        match self {
            Self::Loading { content, .. }
            | Self::EmptyTree(content)
            | Self::Directory { content, .. } => content,
            Self::Document(document) => document.preview_text(),
        }
    }

    fn notices(&self) -> &[String] {
        match self {
            Self::Directory { notices, .. } => notices,
            Self::Document(document) => document.notices(),
            Self::Loading { .. } | Self::EmptyTree(_) => &[],
        }
    }

    fn source(&self) -> Option<&[String]> {
        match self {
            Self::Document(document) => document.source(),
            _ => None,
        }
    }

    fn presentation(&self) -> Option<&PreviewPresentation> {
        match self {
            Self::Directory { presentation, .. } => Some(presentation),
            Self::Document(document) => Some(document.presentation()),
            Self::Loading {
                previous_presentation,
                ..
            } => previous_presentation.as_ref(),
            Self::EmptyTree(_) => None,
        }
    }

    fn document(&self) -> Option<&PreviewDocument> {
        match self {
            Self::Document(document) => Some(document),
            _ => None,
        }
    }

    /// Replace the settled document as one complete value when a layout-only projection changes.
    /// The public preview model remains immutable, while the controller keeps its captured
    /// presentation in lockstep with what the active pane projects.
    fn replace_document_presentation(&mut self, presentation: PreviewPresentation) {
        let Self::Document(document) = self else {
            return;
        };
        *document = document.with_presentation(presentation);
    }

    fn displayed_origin(&self) -> Option<&PreviewOrigin> {
        match self {
            Self::Loading {
                previous_origin, ..
            } => previous_origin.as_ref(),
            Self::Document(document) => Some(document.origin()),
            Self::Directory { .. } | Self::EmptyTree(_) => None,
        }
    }

    fn is_loading(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }

    fn title(&self) -> Option<String> {
        match self {
            Self::Loading { previous_title, .. } => previous_title.clone(),
            Self::Document(document) => document
                .origin()
                .absolute_path()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Self::Directory { .. } | Self::EmptyTree(_) => None,
        }
    }
}

impl EmptyReason {
    /// The empty-state guidance copy for this case.
    fn label(self) -> &'static str {
        match self {
            EmptyReason::Directory => "Directory: select a file to view",
            EmptyReason::NoFiles => "No files",
        }
    }
}

/// Hand the selected file to an external editor (AC-19). Behind a trait so tests launch
/// nothing; see [`EditorOutcome`] for the distinguished failure modes.
pub trait EditorHandoff {
    fn open(&mut self, file: &Path) -> EditorOutcome;
}

/// Copy a string to the system clipboard (the `y` / `Y` path-copy keys). Behind a trait so
/// the controller never touches the terminal directly — the live implementation emits an
/// OSC 52 sequence — and tests record the copied text instead of writing a real clipboard.
/// Read-only with respect to files: it only ever copies a path string (AC-N3).
pub trait Clipboard {
    fn copy(&mut self, text: &str) -> io::Result<()>;
}

/// The root-bound providers rebuilt on every (re-)root. Editor/clipboard are NOT here — they
/// survive a re-root unchanged, so they live on [`Components`] directly. ADR-0004.
pub struct RootProviders {
    /// Shared (`Arc`) because both the controller (status / changed-set) and the render
    /// worker (diff, off the input thread) query git.
    pub git: Arc<dyn GitService>,
    pub content: Box<dyn ContentProvider>,
}

/// The injected components the controller orchestrates.
pub struct Components {
    /// Builds the root-bound providers for a given [`Resolved`]. Called once at launch, and
    /// again per re-root. `Fn` (not `FnOnce`) because a re-root re-invokes it.
    /// ADR-0004.
    pub providers: Box<dyn Fn(&Resolved) -> RootProviders>,
    pub editor: Box<dyn EditorHandoff>,
    pub clipboard: Box<dyn Clipboard>,
    /// The external renderer commands used for independently rendering the in-app Help What's New
    /// documents through the injected markdown command.
    /// `None` ⇒ the markdown renderer is absent; `render::render` falls back to plain text
    /// and a notice (AC-15) — the same fallback it applies for any missing renderer.
    pub renderers: Option<Renderers>,
}

/// What the run loop should do after an intent is handled.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Effects {
    /// Repaint the frame.
    pub redraw: bool,
    /// Tear down and exit (AC-20).
    pub quit: bool,
    /// Force a full clear before repainting — set after an external program (an editor)
    /// has drawn over the screen, so the diffing renderer can't leave stale cells.
    pub clear: bool,
}

impl Effects {
    fn redraw() -> Self {
        Effects {
            redraw: true,
            ..Default::default()
        }
    }
    fn noop() -> Self {
        Effects::default()
    }
}

/// A unit of off-thread rendering work sent to the worker. `seq` orders jobs so a stale
/// result (one whose selection has been superseded) is discarded on arrival. The diff itself
/// is *not* carried here — the worker fetches it from git so nothing git-related (and no
/// unbounded diff text) touches the input thread (AC-23).
struct RenderJob {
    seq: u64,
    path: PathBuf,
    /// Root/worktree identity captured when this render was dispatched.
    root: PathBuf,
    /// Branch identity captured with `root`; never inferred from the cursor when the result lands.
    branch: BranchState,
    /// Repo-root-relative path for the git diff query (`None` if outside the root).
    rel: Option<PathBuf>,
    mode: ViewMode,
    baseline: Baseline,
    is_git: bool,
    /// When true, the worker runs [`GitService::diff_directory`] on `rel` (directory-scoped
    /// working-tree / baseline diff) instead of a single-file [`GitService::diff`]. Used by
    /// git-status mode when a directory is selected.
    directory_diff: bool,
    /// The width to render at, for the delegates that lay out to one: glow's `-w`, so a table fits
    /// the pane instead of being shattered by the Presenter's re-wrap, and delta's `--width`, which
    /// delta cannot detect because its stdout is a pipe. `None` when the result does not depend on
    /// it and when `fit` is to choose it, 0 before the first draw has measured the pane.
    width: Option<u16>,
    /// The pane to find the width for, trying `width` first if it is given. `None` renders at `width`
    /// and nothing else.
    fit: Option<PaneFit>,
    /// Which command a Diff/FullDiff render delegates to (`D`). Ignored by other modes.
    diff_render_mode: DiffRenderMode,
    /// Presentation facts captured for the exact render request.
    presentation: PreviewPresentation,
}

impl RenderJob {
    /// Render at the width the result is then drawn at, which depends on whether it needs a
    /// scrollbar, which depends on the width.
    ///
    /// The likelier width goes first, and the other only when it could change whether the file fits.
    /// A frame that shows another choice corrects it. At worst a file stays two columns narrower than
    /// it could be: one cut short, or one that delta was configured to break into columns.
    fn render(
        &self,
        content: &dyn ContentProvider,
        raw_diff: Option<&str>,
        superseded: &dyn Fn() -> bool,
    ) -> LaidOut {
        let run = |width: Option<u16>| {
            let known = width.filter(|width| *width > 0);
            LaidOut {
                result: content.render_at_width(
                    &self.path,
                    self.mode,
                    raw_diff,
                    known,
                    known,
                    self.diff_render_mode,
                ),
                width,
                rows_for_all_columns: None,
            }
        };
        let Some(pane) = self.fit else {
            return run(self.width);
        };
        let height = usize::from(pane.height);
        // `None` when nobody wants the file any more: counting the rows of a long one takes a while,
        // and the next preview waits for it. That is asked once more before a second run.
        let rows_to_fit = |laid_out: &LaidOut| {
            (!superseded()).then(|| pane.rows_to_fit(&laid_out.result, self.presentation))
        };
        // A renderer that failed or stalled is not waited for again, and a file cut short says little
        // about its length.
        let noticed = |laid_out: &LaidOut| !laid_out.result.notices.is_empty();
        let likely_long = match self.width {
            Some(width) => width < pane.full,
            None => self.likely_longer_than(pane, raw_diff),
        };
        if likely_long {
            let narrow = run(Some(pane.beside_bar));
            if noticed(&narrow) {
                return narrow;
            }
            let Some(rows) = rows_to_fit(&narrow) else {
                return narrow;
            };
            let at_least = rows.div_ceil(self.most_rows_saved());
            if at_least > height {
                return LaidOut {
                    rows_for_all_columns: Some(at_least),
                    ..narrow
                };
            }
            if superseded() {
                return narrow;
            }
            let whole = run(Some(pane.full));
            let Some(needed) = rows_to_fit(&whole) else {
                return narrow;
            };
            if needed <= height && !noticed(&whole) {
                return whole;
            }
            LaidOut {
                rows_for_all_columns: Some(needed.max(height + 1)),
                ..narrow
            }
        } else {
            let whole = run(Some(pane.full));
            if noticed(&whole) {
                return whole;
            }
            match rows_to_fit(&whole) {
                Some(needed) if needed > height && !superseded() => LaidOut {
                    rows_for_all_columns: Some(needed),
                    ..run(Some(pane.beside_bar))
                },
                _ => whole,
            }
        }
    }

    /// Whether the result is likely to overflow `pane`, from what is known before running anything.
    /// A wrong guess costs a second run, which for a long file is hundreds of milliseconds.
    fn likely_longer_than(&self, pane: PaneFit, raw_diff: Option<&str>) -> bool {
        if let Some(diff) = raw_diff {
            return diff.lines().nth(pane.height.into()).is_some();
        }
        // Prose with its blank lines fills about half of the columns its rows have.
        let bytes = std::fs::metadata(&self.path).map_or(0, |meta| meta.len());
        2 * bytes > u64::from(pane.full) * u64::from(pane.height)
    }

    /// How many times fewer rows the result can take in two columns more: twice where the renderer
    /// breaks the lines itself, in any pane wide enough to read. A unified diff has the same lines at
    /// every width.
    fn most_rows_saved(&self) -> usize {
        let markdown = self.mode == ViewMode::RenderedMarkdown;
        let unified = !markdown && self.diff_render_mode == DiffRenderMode::Delta;
        if unified { 1 } else { 2 }
    }
}

/// The content pane as last measured while it was drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ContentPane {
    /// Inside the border.
    width: u16,
    /// The rows left under the notices.
    rows: u16,
    /// Those and the rows of the notices a file or a key press put there. Not the one for a pinned
    /// preview that has no room, which stays.
    height: u16,
    /// What a transformed view's left gap takes from the width. 0 when the caller measured only the
    /// text area.
    left_gap: u16,
    /// Whether a whole frame was measured, and not only the text area.
    framed: bool,
}

impl ContentPane {
    /// The width a file has when it needs no scrollbar.
    fn full_width(&self, pad_left: bool) -> u16 {
        self.width
            .saturating_sub(if pad_left { self.left_gap } else { 0 })
    }
}

/// The two widths the content pane can give a file, and the height that decides between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaneFit {
    /// With no scrollbar.
    full: u16,
    /// With one.
    beside_bar: u16,
    /// The rows for the file and its notices.
    height: u16,
}

impl PaneFit {
    /// The rows a pane needs to show `result` in all of its columns without a scrollbar, its notices
    /// included, by the rule the Presenter goes by.
    fn rows_to_fit(&self, result: &RenderResult, presentation: PreviewPresentation) -> usize {
        #[cfg(test)]
        tests::ROW_COUNTS.set(tests::ROW_COUNTS.get() + 1);
        let (lines, wrap) = (&result.content.lines, presentation.wrap());
        // Without measuring all of a file that is far too long as it is.
        let long = lines.len() > 2 * usize::from(self.height);
        let rows = if wrap && !long {
            RowMap::Wrapped(Arc::new(WrapIndex::new(lines, self.full, None))).total()
        } else {
            lines.len()
        };
        let sideways = if wrap || long {
            0
        } else {
            crate::presenter::sideways_bar_rows(result.content.width(), self.full, wrap)
        };
        result.notices.len() + rows + sideways
    }
}

struct RenderCompletion {
    job: RenderJob,
    laid_out: LaidOut,
}

/// A render and what laying it out showed.
struct LaidOut {
    result: RenderResult,
    /// The width it was rendered at.
    width: Option<u16>,
    /// The rows it needs in all of the pane's columns, or at least needs, when they are too many.
    rows_for_all_columns: Option<usize>,
}

/// One off-thread project-content search request. The root and ignore scope are captured when the
/// modal opens/edits so a later re-root or filter change cannot silently change an in-flight scan.
struct ProjectSearchJob {
    seq: u64,
    request: crate::repo_search::SearchRequest,
}

/// A project-content scan's result: the cumulative hits so far (`done == false`, streamed while the
/// scan runs) or the final result (`done == true`).
struct ProjectSearchCompletion {
    seq: u64,
    /// `None` when the scan crashed.
    output: Option<crate::repo_search::SearchOutput>,
    done: bool,
}

/// One refresh's git result: the working-tree status (tree markers, AC-7) and the changed-set
/// against the active baseline (the changed-only filter, AC-6), both keyed by repo-root-relative
/// path. A re-root carries it over a one-shot channel from the worker it spawns to the `poll` that
/// applies it.
pub type StatusResult = (BTreeMap<PathBuf, Status>, BTreeMap<PathBuf, Status>);

/// The single open modal overlay, or [`Modal::None`] when the columns have focus. Opening any
/// variant replaces the previous one; `Modal::None` closes it (including on
/// [`re_root`](Controller::re_root)).
///
/// - `Picker`: the worktree picker (AC-1); a re-root closes it (its candidate list is old-root).
/// - `Finder`: the go-to-file finder (AC-1), opened by `f`; closed by confirm/cancel/re-root.
/// - `ProjectSearch`: the project-content finder, opened by `s`; captures the current ignored-file
///   scope and owns raw query/navigation keys until confirm/cancel/re-root.
/// - `Prompt`: the in-file-nav bottom prompt (go-to-line / search). While open the run loop routes
///   raw keys to `handle_prompt_key` and the mouse is inert, so the selection can't change beneath it.
/// - `Help`: the help overlay (AC-1, AC-6), opened by `?`; dismissed by Esc/`q`/`?`. While open,
///   global intents are ignored; `handle_mouse` routes to `handle_help_mouse`
///   (wheel scroll and tab click).
/// - `LineSelect`: the copy-line-reference selection (a content-pane marker, not a popup). While
///   active `handle()` returns early and the run loop routes keys to its own handler. A re-root
///   or exit resets it to `Modal::None` (no clipboard touch here).
/// - `Annotations`: the session annotation overview.
/// - `AnnotationEditor`: the add/edit annotation prompt.
/// - `DiscardConfirm`: the confirm raised when an action would discard unexported annotations.
///   While open the run loop routes raw keys to `handle_discard_confirm_key`, and `handle()` /
///   `handle_mouse()` return early, so a leaked intent can't replace it or move the tree beneath.
enum Modal {
    None,
    Picker(PickerState),
    Finder(FinderState),
    ProjectSearch(ProjectSearchState),
    Prompt(PromptState),
    Help(HelpState),
    LineSelect(PreviewSelection),
    Annotations(AnnotationListState),
    AnnotationEditor(AnnotationEditorState),
    /// The confirm raised when an action would discard unexported annotations. Carries what to do
    /// once the user decides; the store it guards is the controller's.
    DiscardConfirm(DiscardAction),
}

/// What a [`Modal::DiscardConfirm`] proceeds with once the user confirms: the two paths that
/// destroy session annotations. Both clear the store, so both are guarded identically.
#[derive(Debug, Clone)]
pub(crate) enum DiscardAction {
    /// Close the viewer.
    Quit,
    /// Re-root to an already-resolved worktree. Boxed: `Resolved` is much larger than the other
    /// variants, and this enum lives inside every `Modal`.
    SwitchRoot(Box<crate::root::Resolved>),
}

impl DiscardAction {
    /// The verb shown in the confirm's key hints (`copy & quit` / `copy & switch`).
    fn verb(&self) -> &'static str {
        match self {
            DiscardAction::Quit => "quit",
            DiscardAction::SwitchRoot(_) => "switch",
        }
    }

    /// The key that proceeds and discards: `q` mirrors the key that raised the quit confirm, and
    /// `Enter` mirrors the picker's own confirm key for a switch.
    fn proceed_key(&self) -> KeyCode {
        match self {
            DiscardAction::Quit => KeyCode::Char('q'),
            DiscardAction::SwitchRoot(_) => KeyCode::Enter,
        }
    }
}

impl Modal {
    /// The picker state when the picker is the open modal, else `None`.
    fn picker(&self) -> Option<&PickerState> {
        match self {
            Modal::Picker(s) => Some(s),
            _ => None,
        }
    }
    fn picker_mut(&mut self) -> Option<&mut PickerState> {
        match self {
            Modal::Picker(s) => Some(s),
            _ => None,
        }
    }
    fn finder(&self) -> Option<&FinderState> {
        match self {
            Modal::Finder(s) => Some(s),
            _ => None,
        }
    }
    fn finder_mut(&mut self) -> Option<&mut FinderState> {
        match self {
            Modal::Finder(s) => Some(s),
            _ => None,
        }
    }
    fn project_search(&self) -> Option<&ProjectSearchState> {
        match self {
            Modal::ProjectSearch(s) => Some(s),
            _ => None,
        }
    }
    fn project_search_mut(&mut self) -> Option<&mut ProjectSearchState> {
        match self {
            Modal::ProjectSearch(s) => Some(s),
            _ => None,
        }
    }
    fn prompt(&self) -> Option<&PromptState> {
        match self {
            Modal::Prompt(s) => Some(s),
            _ => None,
        }
    }
    fn prompt_mut(&mut self) -> Option<&mut PromptState> {
        match self {
            Modal::Prompt(s) => Some(s),
            _ => None,
        }
    }
    fn help(&self) -> Option<&HelpState> {
        match self {
            Modal::Help(s) => Some(s),
            _ => None,
        }
    }
    fn help_mut(&mut self) -> Option<&mut HelpState> {
        match self {
            Modal::Help(s) => Some(s),
            _ => None,
        }
    }
    fn line_select(&self) -> Option<&PreviewSelection> {
        match self {
            Modal::LineSelect(s) => Some(s),
            _ => None,
        }
    }
    fn line_select_mut(&mut self) -> Option<&mut PreviewSelection> {
        match self {
            Modal::LineSelect(s) => Some(s),
            _ => None,
        }
    }
    fn annotations(&self) -> Option<&AnnotationListState> {
        match self {
            Modal::Annotations(s) => Some(s),
            _ => None,
        }
    }
    fn annotations_mut(&mut self) -> Option<&mut AnnotationListState> {
        match self {
            Modal::Annotations(s) => Some(s),
            _ => None,
        }
    }
    fn annotation_editor(&self) -> Option<&AnnotationEditorState> {
        match self {
            Modal::AnnotationEditor(s) => Some(s),
            _ => None,
        }
    }
    fn annotation_editor_mut(&mut self) -> Option<&mut AnnotationEditorState> {
        match self {
            Modal::AnnotationEditor(s) => Some(s),
            _ => None,
        }
    }
}

/// The active preview's wrapped rows, kept until its content, width or line-select marks change.
struct ActiveWrap {
    /// Held as a `Weak` so replaced documents free their lines while still keeping the `ArcInner`
    /// address reserved (preventing ABA reuse).
    content: Weak<Text<'static>>,
    /// The latest two: at the width the text is drawn at, and at all of the pane's.
    indexes: [Option<Arc<WrapIndex>>; 2],
}

/// More lines than almost any pane has rows, which makes a file need a scrollbar at every width.
const LONG_FILE_LINES: usize = 1_000;

fn scroll_effects(moved: bool) -> Effects {
    if moved {
        Effects::redraw()
    } else {
        Effects::noop()
    }
}

/// The interaction orchestrator and the ephemeral session state.
pub struct Controller {
    root: PathBuf,
    is_git_repo: bool,
    baseline: Baseline,
    show_ignored: bool,
    hide_hidden: bool,
    /// Whether quitting with annotations held raises the discard confirm (config
    /// `confirm_discard`, default `true`). When `false`, `q` quits and discards, which
    /// is the pre-confirm behavior.
    confirm_discard: bool,
    /// Whether a chain of single-child directories is drawn as one row (config `compact_dirs`,
    /// default `false`). A session preference carried across a re-root (like `show_ignored` /
    /// `hide_hidden`), so the new root's fresh tree is rebuilt with the same shape.
    compact_dirs: bool,
    /// Whether a newly changed file opens the folders above it (config `expand_changed`).
    expand_changed: bool,
    changed_only: bool,
    /// Which command a Diff/FullDiff render delegates to (`D`, cycling Delta →
    /// DeltaSideBySide → Raw). Carried
    /// across a re-root like the other display preferences (`show_ignored`, `hide_hidden`,
    /// `changed_only`, `baseline`).
    diff_render_mode: DiffRenderMode,
    /// Sticky git-status mode (`d`): tree filtered to current working-tree status and content
    /// forced to working-tree diffs (file or directory-scoped). Mutually exclusive with
    /// [`Self::changed_only`] (baseline-aware `c`). Cleared only by a second `d` (or by
    /// entering `c`, which turns this off).
    status_mode: bool,
    /// Working-tree status (`git status`), cached separately from the baseline-dependent
    /// [`Self::changed`] set so status mode can filter independently of `b`.
    git_status: BTreeMap<PathBuf, Status>,
    /// The tree's horizontal scroll offset (columns), for reading long / deeply-nested rows. Like
    /// the cursor it is navigation state: reset on a re-root (AC-13), not carried.
    tree_hscroll: u16,
    focus: Focus,
    /// The interaction state an open in-file prompt was created for. It is deliberately not
    /// inferred from later focus changes, so incremental search cannot leak across previews.
    prompt_target: PreviewTarget,
    /// Mutable viewport, search, and displayed-text selection state for the active preview.
    /// A pinned snapshot owns a distinct clone of this value.
    active_interaction: PreviewInteractionState,
    active_wrap_index: RefCell<Option<ActiveWrap>>,
    /// How many times a wheel/key scroll missed an extent memo and re-walked the document.
    extent_recomputes: Cell<usize>,
    /// The one optional frozen document and independently evolving interaction state.
    pinned_snapshot: Option<PinnedSnapshot>,
    /// The pinned preview's share of the preview area, preserved across removal/recreation.
    preview_split_pct: u16,
    /// How many lines (or finder list items, or help-overlay lines) one mouse-wheel event advances
    /// — the effective **scroll step** (config `scroll_lines`, else [`crate::config::DEFAULT_SCROLL_LINES`]).
    /// Set once at startup via [`apply_scroll_lines`](Self::apply_scroll_lines). Held as `isize`
    /// because the wheel handlers negate it for wheel-up. The directory tree ignores the magnitude
    /// (it advances one row per event via the delta's sign), so this only affects the content pane,
    /// the finder list, and the help overlay.
    wheel_step: isize,
    /// What double-clicking a **file** row in the tree does (`double_click_file` config key).
    /// Seeded once at startup via [`apply_double_click_file`](Self::apply_double_click_file) and
    /// carried across a re-root (like `wheel_step` and `tree_position`). Directories always keep
    /// expand/collapse.
    double_click_file: crate::config::DoubleClickFile,
    /// The tree column's share of the width, as a percentage (the rest is the content pane).
    /// Adjustable from the keyboard since the viewer owns both columns (ADR-0002). Seeded at
    /// startup from the effective config via [`apply_tree_width`](Self::apply_tree_width).
    split_pct: u16,
    /// Which side of the content pane the tree is drawn on. Seeded at startup from the effective
    /// config via [`apply_tree_position`](Self::apply_tree_position); a session preference carried
    /// across a re-root (like `split_pct`). The Presenter reads it through the view state.
    tree_position: crate::config::TreePosition,
    /// The maximum tree width in character columns (`tree_max_cols`): the tree is drawn at
    /// `min(split_pct% of the pane, tree_max_cols)` so it never over-allocates on a very wide pane.
    /// Seeded at startup via [`apply_tree_max_cols`](Self::apply_tree_max_cols); read by the
    /// Presenter through the view state. Carried across a re-root (like `split_pct`).
    tree_max_cols: u16,
    /// Whether the user has resized the split by hand this session (grow/shrink keys or a divider
    /// drag). `tree_max_cols` caps the tree only while this is `false`; the first manual resize seeds
    /// `split_pct` from the currently-displayed width and lifts the cap, so the resize is honoured
    /// exactly instead of looking frozen on a wide, capped pane. Carried across a re-root (like
    /// `split_pct`).
    split_manual: bool,
    /// User override of the per-mode wrap default (the `w` toggle). `None` ⇒ the per-mode default
    /// applies (prose wraps, code/diffs don't); `Some(true)` ⇒ force wrap on everywhere (read long
    /// code/diff lines); `Some(false)` ⇒ force wrap off everywhere — which, for rendered markdown,
    /// switches glow to natural-width layout so a wide table renders in full and the pane scrolls
    /// horizontally to reveal it (instead of the fit-to-pane view that ellipsizes over-long cells).
    wrap_override: Option<bool>,
    /// Hide the tree so the content pane fills the frame (the `z` zoom toggle). Pure layout
    /// state — the selection and rendered content are unchanged.
    zoomed: bool,
    /// Whether **this viewer** currently holds the pane in full-screen via `Z`
    /// ([`Intent::OpenFullscreen`]). Owned intent, not a herdr query: it drives the `Z` toggle and,
    /// crucially, lets every exit path (a second `Z`, `Esc`/`q`, `z`, a re-root, quit) release the
    /// host pane zoom. Only ever set through [`host_zoom`](Self::host_zoom), so it stays paired with
    /// the actual `pane zoom --on`/`--off` calls, and only ever in response to the user pressing
    /// `Z` — never on its own.
    ///
    /// One consequence of tracking intent rather than querying herdr: pressing `Z` while the pane
    /// is *already* full-screen (because the user zoomed it with herdr's own pane-zoom key) makes
    /// the viewer **adopt** that full-screen — the `--on` is a harmless no-op, but a later `Z` /
    /// `Esc` / `z` then issues `--off` and returns to the split. That is the deliberate trade-off
    /// for a toggle that works with no live herdr; the alternative (a `pane layout` query on every
    /// `Z`) is heavier and still can't tell "the user's zoom" from "ours". `Z` is only ever a no-op
    /// on the host when there is nothing to change.
    host_zoomed: bool,
    tree: TreeModel,
    /// Changed-set vs the active baseline, cached; recomputed on a baseline toggle (AC-16).
    changed: BTreeMap<PathBuf, Status>,
    /// Per-file view-mode override set by cycling (AC-11); absent ⇒ the policy default.
    overrides: HashMap<PathBuf, ViewMode>,
    /// Configured automatic view policy for Git-changed files. Session-level and carried across
    /// re-roots; per-file `v` overrides always win outside forced git-status mode.
    changed_file_view: ChangedFileView,
    /// The complete applied active render, or a typed non-file display state. This is the sole
    /// source of truth for active content, content notices/source, presentation, and origin path.
    active_display: ActiveDisplay,
    /// A transient notice from the last action (e.g. an editor-launch failure); shown until
    /// the next intent is handled.
    action_notice: Option<String>,
    /// A self-expiring status hint (`D`'s diff-presentation label). Fades on a timer rather than
    /// on the next intent — see [`Flash`].
    flash: Option<Flash>,
    /// Session-only annotations, bound to the current root and never persisted.
    annotations: AnnotationStore,
    git: Arc<dyn GitService>,
    editor: Box<dyn EditorHandoff>,
    clipboard: Box<dyn Clipboard>,
    /// The provider factory (ADR-0004), kept so a re-root can rebuild the root-bound providers
    /// (Git Service + Content Renderer) against the new root.
    providers: Box<dyn Fn(&Resolved) -> RootProviders>,
    /// The external renderer commands for independently rendering Help's What's New documents.
    /// Built from `Components::renderers` at construction; `None` ⇒ fallback.
    renderers: Renderers,
    /// Render dispatch to the worker thread (AC-23). `latest_seq` is the most recently
    /// dispatched job; a `poll`ed result with a smaller seq is stale and dropped.
    job_tx: mpsc::Sender<RenderJob>,
    result_rx: mpsc::Receiver<RenderCompletion>,
    latest_seq: u64,
    /// `latest_seq` as the render worker sees it, so a directory diff nobody is waiting for any more
    /// stops instead of holding up the next preview.
    render_latest: Arc<AtomicU64>,
    content_pane: ContentPane,
    /// The width the displayed file was rendered for. `None` when it does not depend on one.
    laid_out_width: Option<u16>,
    /// The rows the displayed file needs, or at least needs, to be shown in all of the pane's columns,
    /// once it turned out too long for them.
    rows_for_all_columns: Option<usize>,
    /// Dedicated project-content search worker. Its sequence is bumped synchronously on every query
    /// edit, open, close, and re-root, so [`poll`](Self::poll) can discard results for a superseded
    /// query or closed modal. `project_search_latest` mirrors the sequence for the worker, whose
    /// running scan polls it between files and stops as soon as it is superseded.
    project_search_tx: mpsc::Sender<ProjectSearchJob>,
    project_search_rx: mpsc::Receiver<ProjectSearchCompletion>,
    project_search_seq: u64,
    project_search_latest: Arc<AtomicU64>,
    /// The `seq` of an in-flight markdown re-render triggered by a content-pane *resize*
    /// ([`rerender_markdown_for_width`]), as opposed to a selection change. When [`poll`] applies a
    /// result whose seq matches, it preserves the current scroll and recomputes an active search
    /// (a resize must not jump to the top or drop the search), instead of the from-scratch reset a
    /// selection-change render gets. `None` when no resize re-render is pending.
    ///
    /// [`rerender_markdown_for_width`]: Controller::rerender_markdown_for_width
    reflow_seq: Option<u64>,
    /// The file behind the latest dispatched preview and what it was rendered against,
    /// recorded by [`dispatch_render`] / [`dispatch_reflow`]. Focus-gain compares it with the file
    /// on disk so an edit made in another pane reloads the open preview (#180). `None` when the
    /// last dispatch was not of a file (a directory, an empty tree).
    ///
    /// [`dispatch_render`]: Controller::dispatch_render
    /// [`dispatch_reflow`]: Controller::dispatch_reflow
    preview_stamp: Option<PreviewStamp>,
    /// The re-render put off while the displayed document is held
    /// ([`preview_held`](Self::preview_held)), done when the hold ends
    /// ([`reconcile_deferred_preview`](Self::reconcile_deferred_preview)).
    deferred_preview: DeferredPreview,
    /// HEAD's commit id, read with the branch at launch, re-root and every git refresh. `None`
    /// outside a repo or before the first commit. Stamped onto a diff preview so focus-gain can
    /// tell that HEAD moved under it.
    head_oid: Option<String>,
    /// Hit-test geometry from the last drawn frame (fed back by the Presenter), so a mouse
    /// event can be mapped to a tree row / the content pane / the divider.
    geom: PaneGeometry,
    /// The previous left-click `(col, row, time, origin)`, for double-click detection.
    /// `origin` is a [`ClickOrigin`] so tree / title / finder pairs cannot cross-match on the same
    /// screen row (same-row matching is intentional within one origin for touchpad column jitter).
    last_click: Option<(u16, u16, Instant, ClickOrigin)>,
    /// The `(path, kind)` of the tree row hit by click 1 of a pending tree double-click, so click
    /// 2 only pairs when the row still names that exact entry (a vanished row shifting the next
    /// file into the same index cannot accidentally open or activate the fallback row).
    last_tree_click: Option<(PathBuf, NodeKind)>,
    /// What the held left button is dragging (divider resize or a scrollbar), so the release is
    /// treated as the end of the drag, not a click. `None` ⇒ no drag in progress.
    drag: Option<Drag>,
    /// The last complete remote-notice state. Background results replace this value atomically,
    /// so release and spotlight state never land on different redraws.
    notice_snapshot: NoticeSnapshot,
    /// The pre-formatted Settings section body (AC-15, AC-18), or `None` before
    /// [`set_settings_display`](Self::set_settings_display) is called. Injected post-construction
    /// (mirrors [`set_update`](Self::set_update)) so the controller stays hermetic in tests: a
    /// test that never calls the setter keeps the overlay unchanged.
    settings_display: Option<String>,
    /// The pre-formatted Keybindings section body (AC-16, AC-19, AC-20), or `None` before
    /// [`set_keybindings_display`](Self::set_keybindings_display) is called. Injected
    /// post-construction (mirrors [`settings_display`](Self::settings_display)) so the controller
    /// stays hermetic in tests — a test that never calls the setter keeps its overlay unchanged.
    keybindings_display: Option<String>,
    /// Hides the status line for the rest of this session after a remote-notice dismissal (the
    /// `u` key). It is never reset by a later background replacement, so the current process
    /// cannot revive a dismissed line.
    update_dismissed: bool,
    /// Only the last accepted spotlight explicitly dismissed by the user; independent of refreshes.
    dismissed_spotlight: Option<update::dismissal::DismissedSpotlight>,
    /// Injected advisory persistence. `None` keeps construction and tests free of cache I/O.
    spotlight_dismissal_store: Option<Box<dyn update::dismissal::SpotlightDismissalStore>>,
    /// One-shot receiver for a background notice replacement (`None` when no check ran).
    notice_rx: Option<mpsc::Receiver<NoticeSnapshot>>,
    /// The git query running off the input thread, for a refresh or a re-root (AC-17). `Some` until
    /// the tick that takes its answer, or until something newer makes that worthless.
    pending_git: Option<PendingGit>,
    /// Whether `current_branch` is what git said last. It is not while a query is on its way, nor
    /// after one that got no answer.
    branch_known: bool,
    /// What the document on screen was dispatched against: `preview_stamp`, once that has landed.
    displayed_stamp: Option<PreviewStamp>,
    /// A pin that waits for git to name the branch.
    pending_pin: Option<PendingPin>,
    /// Whether focus, `r` and editor return read git off the input thread.
    background_refresh: bool,
    /// The currently open modal overlay, or [`Modal::None`] when the columns have focus.
    /// See [`Modal`]. A re-root resets it to `Modal::None`, since a re-root invalidates the
    /// picker/finder candidate lists and must not strand a prompt or help overlay over the
    /// freshly re-rooted tree.
    modal: Modal,
    /// The herdr query channel for the agent-active overlay (AC-3), injected post-construction
    /// via [`set_host`](Self::set_host). `None` until then ⇒ a git-only picker (AC-15).
    /// Session-level — survives a re-root unchanged.
    herdr: Option<Box<dyn HerdrCli>>,
    /// The viewer's own herdr workspace id (the agent-overlay's Tier-1 hint). Session-level —
    /// survives a re-root unchanged.
    our_workspace_id: Option<String>,
    /// The Rex CLI query/layout channel when running inside a Rex terminal block. Session-level —
    /// survives a re-root unchanged.
    rex: Option<Box<dyn RexCli>>,
    /// The Rex session id (`REX_SESSION`) when running inside Rex. Session-level.
    rex_session_id: Option<String>,
    /// The Rex block id (`REX_BLOCK`) when running inside Rex. Session-level.
    rex_block_id: Option<String>,
    /// The launch base-branch hint (the branch a worktree forked from), carried into a re-root's
    /// re-resolution so the post-switch Base-mode baseline can recover the common shared-base case.
    /// Session-level — survives a re-root unchanged: the herdr per-worktree
    /// hint isn't available cross-worktree, so the launch hint is the best shared-base recovery.
    base_branch: Option<String>,
    /// The current git branch (e.g. `"main"`, `"feat/x"`), shown on the tree's bottom border.
    /// `None` outside a repo or on a detached HEAD. Cached here, never queried per frame.
    current_branch: Option<String>,
    /// A queued go-to-line jump awaiting its re-render: `(render seq, 1-based source line)`. Set when
    /// `:` confirms in a **transformed** view (RenderedMarkdown / Diff / FullDiff) — the view is
    /// switched to the source-mapped content view and the jump can't run until that render lands, so
    /// it is queued against the dispatched render's seq and applied by [`poll`] (AC-7). `None` when no
    /// jump is pending; superseded (cleared) by any newer render dispatch.
    pending_goto: Option<(u64, usize)>,
    /// After a successful launch **open target**, zoom on the first layout that reports a hidden
    /// content column (`content_width == 0`, the narrow tree-only layout). Cleared on the first
    /// [`set_content_viewport`](Self::set_content_viewport) either way so a wide pane is not forced
    /// into zoom. At apply time no frame has been drawn yet, so content_width is always 0 then and
    /// cannot be used as the signal directly (that would always zoom).
    pending_open_zoom: bool,
    /// Passive range highlight after a launch open target of the form `path:start-end`. Soft
    /// content highlight only (no modal); expires at `deadline` or earlier on content change / Esc.
    open_range_flash: Option<OpenRangeFlash>,
    /// A queued line-select entry awaiting its source re-render: the render seq to wait for. Set when
    /// `L` enters line-select in a **transformed** view (RenderedMarkdown / Diff / FullDiff) or while a
    /// source render is still in flight — the file is switched to the source-mapped content view and the
    /// marker can't be placed until that render lands, so it is queued against the dispatched render's
    /// seq and applied by [`poll`] (AC-15). Unlike [`pending_goto`](Self::pending_goto) there is no
    /// user-specified target line: the marker always lands on the **top visible source line** of the
    /// freshly-switched view (line 1 after the render resets the scroll). `None` when no entry is
    /// pending; superseded (cleared) by any newer render dispatch — exactly like `pending_goto`.
    pending_line_select: Option<u64>,
    /// The seq of the render result currently held in [`content`](Self::content), bumped by [`poll`]
    /// each time it applies a result. Equal to `latest_seq` exactly when the latest dispatched render
    /// has landed; lagging while one is in flight. Lets a synchronous go-to-line jump tell "content is
    /// current" from "a render is still coming" — so `:N` only jumps in-place when the source-mapped
    /// content is actually applied, and otherwise queues against the in-flight render (AC-3/AC-7).
    applied_seq: u64,
    /// The OS opener seam used by the `O` / `R` hand-offs (open-with-default-app / reveal-in-file-
    /// manager). Injected post-construction via [`set_opener`](Self::set_opener) (like
    /// [`herdr`](Self::herdr)) so the controller stays hermetic in tests. `None` until then.
    opener: Option<Box<dyn crate::opener::Opener>>,
    /// The effective key -> intent bindings the run loop decodes against: the keybinding registry
    /// resolved with the config's `[keys]` overrides (config > default). Initialized to
    /// [`default_bindings`](crate::input::default_bindings) so a controller always holds a valid
    /// map (including in tests that never wire config); `app::run` replaces it via
    /// [`set_keybindings`](Self::set_keybindings). Read-only input, never persisted (AC-23).
    bindings: crate::input::EffectiveBindings,
    /// The outcome of resolving the config's `[keys]` table: every rejected entry and why, so the
    /// Keybindings overlay can surface which bindings were ignored (AC-16). Empty until
    /// [`set_keybindings`](Self::set_keybindings) forwards the resolver's outcome.
    key_load_outcome: crate::input::KeyLoadOutcome,
}

impl Controller {
    /// Build the controller for the resolved root. The root-bound providers (Git Service +
    /// Content Renderer) are built by the factory in `components` for this `resolved` (ADR-0004),
    /// the seam a later re-root re-invokes. When `resolved.is_git_repo`, the initial working-tree
    /// status (tree markers, AC-7) and the changed-set against `baseline` are loaded from git;
    /// otherwise the viewer is a plain browser (AC-26). The initial selection's content is
    /// rendered so the first frame is populated.
    pub fn new(resolved: Resolved, baseline: Baseline, components: Components) -> Self {
        Self::new_with_changed_file_view(resolved, baseline, components, ChangedFileView::default())
    }

    /// Build the controller with an explicit changed-file initial-view policy.
    ///
    /// This construction-time input is set before [`refresh_git_state`](Self::refresh_git_state)
    /// and the first render dispatch, so startup queues exactly one job in the effective mode. The
    /// ordinary [`new`](Self::new) constructor preserves the original diff-first default for tests
    /// and callers without resolved config.
    pub fn new_with_changed_file_view(
        resolved: Resolved,
        baseline: Baseline,
        components: Components,
        changed_file_view: ChangedFileView,
    ) -> Self {
        let Components {
            providers,
            editor,
            clipboard,
            renderers,
        } = components;
        // Materialise the renderers: `None` ⇒ a Renderers with an absent markdown command so
        // `render::render` falls back to plain text + a notice (AC-15) without extra branching.
        let renderers = renderers.unwrap_or_else(|| Renderers {
            markdown: vec!["herdr-no-such-markdown-renderer".into()],
            diff: vec!["herdr-no-such-diff-renderer".into()],
            full_diff: vec!["herdr-no-such-full-diff-renderer".into()],
            syntax: vec!["herdr-no-such-syntax-renderer".into()],
            timeout: std::time::Duration::from_millis(100),
        });
        let RootProviders { git, content } = providers(&resolved);
        let root = resolved.root.clone();
        let is_git_repo = resolved.is_git_repo;
        // The launch base-branch hint is session-level — recorded once here and carried across
        // re-roots (F). It is `None` outside a repo / when herdr gave no hint.
        let base_branch = resolved.base_branch.clone();
        // The Content Renderer (and the diff query it needs) live on a worker thread; the
        // controller talks to it over a job channel and reads finished renders off a result
        // channel (AC-23). The worker exits when the job sender (held by the controller) is
        // dropped — which is also how a re-root retires the old worker.
        let render_latest = Arc::new(AtomicU64::new(0));
        let (job_tx, result_rx) =
            Self::spawn_worker(Arc::clone(&git), content, Arc::clone(&render_latest));
        let project_search_latest = Arc::new(AtomicU64::new(0));
        let (project_search_tx, project_search_rx) = Self::spawn_project_search_worker(
            Arc::new(crate::repo_search::search_with),
            Arc::clone(&project_search_latest),
        );

        let mut ctrl = Controller {
            tree: TreeModel::new(root.clone()),
            root,
            is_git_repo,
            baseline,
            show_ignored: false,
            hide_hidden: false,
            // Defaults ON, matching the resolver: a Controller built without config still guards.
            confirm_discard: true,
            compact_dirs: false,
            expand_changed: false,
            tree_hscroll: 0,
            changed_only: false,
            diff_render_mode: DiffRenderMode::default(),
            status_mode: false,
            git_status: BTreeMap::new(),
            focus: Focus::Tree,
            prompt_target: PreviewTarget::Active,
            active_interaction: PreviewInteractionState::default(),
            active_wrap_index: RefCell::new(None),
            extent_recomputes: Cell::new(0),
            pinned_snapshot: None,
            preview_split_pct: 50,
            wheel_step: crate::config::DEFAULT_SCROLL_LINES as isize,
            double_click_file: crate::config::DoubleClickFile::default(),
            split_pct: SPLIT_DEFAULT,
            tree_position: crate::config::TreePosition::Left,
            tree_max_cols: crate::config::DEFAULT_TREE_MAX_COLS,
            split_manual: false,
            wrap_override: None,
            zoomed: false,
            host_zoomed: false,
            changed: BTreeMap::new(),
            overrides: HashMap::new(),
            changed_file_view,
            active_display: ActiveDisplay::EmptyTree(PreviewText::new(Text::raw(""))),
            action_notice: None,
            flash: None,
            annotations: AnnotationStore::new(),
            git,
            editor,
            clipboard,
            providers,
            renderers,
            job_tx,
            result_rx,
            latest_seq: 0,
            render_latest,
            content_pane: ContentPane::default(),
            laid_out_width: None,
            rows_for_all_columns: None,
            project_search_tx,
            project_search_rx,
            project_search_seq: 0,
            project_search_latest,
            reflow_seq: None,
            preview_stamp: None,
            deferred_preview: DeferredPreview::None,
            head_oid: None,
            geom: PaneGeometry::default(),
            last_click: None,
            last_tree_click: None,
            drag: None,
            notice_snapshot: NoticeSnapshot::default(),
            settings_display: None,
            keybindings_display: None,
            update_dismissed: false,
            dismissed_spotlight: None,
            spotlight_dismissal_store: None,
            notice_rx: None,
            pending_git: None,
            branch_known: true,
            displayed_stamp: None,
            pending_pin: None,
            background_refresh: false,
            modal: Modal::None,
            pending_goto: None,
            pending_open_zoom: false,
            open_range_flash: None,
            pending_line_select: None,
            applied_seq: 0,
            herdr: None,
            our_workspace_id: None,
            rex: None,
            rex_session_id: None,
            rex_block_id: None,
            base_branch,
            // Read with the rest of the git state by `refresh_git_state` below.
            current_branch: None,
            opener: None,
            // Valid default bindings so the run loop can decode before (and if) `app::run` wires the
            // config's `[keys]` overrides via `set_keybindings`; tests inherit these unchanged.
            bindings: crate::input::default_bindings(),
            key_load_outcome: crate::input::KeyLoadOutcome::default(),
        };
        // Bound the tree's ancestor `.gitignore` search at this repo's own boundary rather than
        // letting it climb into an unrelated enclosing directory/repository (see
        // `index::walk_builder`); a no-op (stays `false`) outside a repo.
        ctrl.tree.set_is_git_repo(is_git_repo);
        ctrl.refresh_git(GitRefresh::Fresh);
        ctrl
    }

    /// Spawn the off-thread render worker that owns `git` (for the diff query) and `content`
    /// (the Content Renderer), returning the job sender and result receiver the controller keeps
    /// (AC-23). The worker runs until the job sender is dropped, so `new` spawns it once, and a
    /// re-root spawns a fresh one and drops the old sender to retire the old worker.
    fn spawn_worker(
        git: Arc<dyn GitService>,
        content: Box<dyn ContentProvider>,
        latest: Arc<AtomicU64>,
    ) -> (mpsc::Sender<RenderJob>, mpsc::Receiver<RenderCompletion>) {
        let (job_tx, job_rx) = mpsc::channel::<RenderJob>();
        let (result_tx, result_rx) = mpsc::channel::<RenderCompletion>();
        std::thread::spawn(move || {
            while let Ok(mut job) = job_rx.recv() {
                // Collapse any backlog: under rapid navigation only the most recent selection
                // matters, so skip superseded jobs rather than render each in turn.
                while let Ok(newer) = job_rx.try_recv() {
                    job = newer;
                }
                // Contain a panic anywhere in the per-job work (the diff read and the render)
                // so the worker thread always survives to send a result. The diff is read here,
                // off the input thread, so a large/slow diff never blocks input (AC-23); other
                // modes don't need git, the full-file diff view asks git for whole-file context,
                // the compact diff uses git's default. The diff read MUST sit inside this guard.
                // A queued job installs `ActiveDisplay::Loading { previous_title, .. }`; the title
                // during load is `previous_title`, and `poll` replaces `active_display` when a
                // result arrives. A panic outside the guard kills the worker before that send, so
                // the pane stays on the `Rendering…` placeholder for the session.
                //
                // Only git is abandoned part-way. A superseded job that has its diff goes on through
                // the renderer, which has a time limit of its own, but no further, and `poll` drops
                // its result by seq.
                let superseded = || latest.load(Ordering::Acquire) > job.seq;
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    let raw_diff = if matches!(job.mode, ViewMode::Diff | ViewMode::FullDiff)
                        && job.is_git
                    {
                        if job.directory_diff {
                            // Status mode on a directory: pathspec-scoped working-tree/baseline
                            // diff (rel is empty for the tree root).
                            let rel = job.rel.as_deref().unwrap_or_else(|| Path::new(""));
                            Some(git.diff_directory_unless(rel, job.baseline, &superseded)?)
                        } else {
                            let full = job.mode == ViewMode::FullDiff;
                            match job.rel.as_deref() {
                                Some(rel) => {
                                    Some(git.diff_unless(rel, job.baseline, full, &superseded)?)
                                }
                                None => None,
                            }
                        }
                    } else {
                        None
                    };
                    Some(job.render(content.as_ref(), raw_diff.as_deref(), &superseded))
                }))
                .unwrap_or_else(|_| {
                    let result = RenderResult {
                        content: Text::raw("[content unavailable: renderer error]"),
                        notices: vec![
                            "the renderer failed unexpectedly; showing a placeholder".into(),
                        ],
                        source: None,
                    };
                    Some(LaidOut {
                        result,
                        width: None,
                        rows_for_all_columns: None,
                    })
                });
                let Some(laid_out) = result else {
                    continue; // superseded: the controller has already moved on
                };
                if result_tx.send(RenderCompletion { job, laid_out }).is_err() {
                    break; // controller gone
                }
            }
        });
        (job_tx, result_rx)
    }

    /// Spawn the single long-lived project-content search worker. It collapses queued edits to the
    /// newest query before scanning and cancels a running scan once `latest` moves past its seq,
    /// streaming partial hits while it runs. It never filters what it sends by seq: the controller's
    /// `poll` guard alone decides which completion is current.
    fn spawn_project_search_worker(
        searcher: crate::repo_search::Searcher,
        latest: Arc<AtomicU64>,
    ) -> (
        mpsc::Sender<ProjectSearchJob>,
        mpsc::Receiver<ProjectSearchCompletion>,
    ) {
        let (job_tx, job_rx) = mpsc::channel::<ProjectSearchJob>();
        let (result_tx, result_rx) = mpsc::channel::<ProjectSearchCompletion>();
        std::thread::spawn(move || {
            while let Ok(mut job) = job_rx.recv() {
                while let Ok(newer) = job_rx.try_recv() {
                    job = newer;
                }
                let seq = job.seq;
                let cancelled = || latest.load(Ordering::Relaxed) != seq;
                if cancelled() {
                    continue;
                }
                let partial = |output: &crate::repo_search::SearchOutput| {
                    let _ = result_tx.send(ProjectSearchCompletion {
                        seq,
                        output: Some(output.clone()),
                        done: false,
                    });
                };
                let control = crate::repo_search::SearchControl {
                    cancelled: &cancelled,
                    partial: &partial,
                };
                let output = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                    searcher(&job.request, &control)
                })) {
                    Ok(Some(output)) => Some(output),
                    Ok(None) => continue, // cancelled: a newer job (or a close) superseded it
                    Err(_) => None,
                };
                if result_tx
                    .send(ProjectSearchCompletion {
                        seq,
                        output,
                        done: true,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        (job_tx, result_rx)
    }

    /// Re-root the running session to `target`: re-resolve it through the same Root Resolver used
    /// at launch, rebuild the root-bound providers (Git Service + Content Renderer) via the stored
    /// factory (ADR-0004), and respawn the render worker — overwriting `job_tx`/`result_rx` drops
    /// the old sender, so the previous worker (which owns the old providers) exits. A fresh
    /// [`TreeModel`] and reset navigation/view state follow (AC-13), while the user's *preferences*
    /// — `show_ignored`, `hide_hidden`, `changed_only`, `split_pct`, `wrap_override`, `baseline`,
    /// and the frozen pinned preview plus its ratio — are carried across unchanged (AC-12). The
    /// structural re-root (resolve + fresh tree + worker respawn +
    /// carried prefs + nav reset) is **synchronous**, so the tree is immediately navigable; the
    /// heavier git status + changed-set fills in **asynchronously**, applied by [`poll`] (AC-17),
    /// so input is never blocked. Finally the first frame is rendered. A missing or
    /// non-directory `target` produces a non-fatal notice and leaves all state unchanged
    /// (AC-16); re-selecting the current root is a silent no-op (AC-11).
    pub fn re_root(&mut self, target: &Path) {
        // AC-16: a missing or non-directory target aborts with a non-fatal notice. No state
        // change — the viewer stays on its current root with all state intact.
        if !target.is_dir() {
            self.action_notice = Some(format!(
                "cannot switch worktree: {} is not an accessible directory",
                target.display()
            ));
            return;
        }
        // Carry the launch base-branch hint into the re-resolution: herdr's
        // per-worktree hint isn't available cross-worktree, so the launch hint is the best
        // shared-base recovery. `resolve_base_branch` re-validates it against the target repo's
        // refs (worktrees share the repo's refs), recovering a shared base; otherwise it falls
        // back to main/master as before.
        let resolved = crate::root::resolve(&crate::context::LaunchContext {
            cwd: target.to_path_buf(),
            base_branch: self.base_branch.clone(),
            ..Default::default()
        });
        // AC-11: re-selecting the worktree we're already rooted at is a clean no-op — no
        // rebuild, no notice, no state change (canonicalize so /tmp vs /private/tmp matches).
        let target_canon = resolved
            .root
            .canonicalize()
            .unwrap_or_else(|_| resolved.root.clone());
        let current_canon = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        if target_canon == current_canon {
            return;
        }

        // Past both early-returns the switch is really going to happen, so this is the first point
        // where the annotations are genuinely at risk: a switch clears them exactly like a quit
        // does. Guarding earlier (at the picker) would confirm for a switch that would have
        // no-opped and lost nothing. `resolved` rides along so confirming costs no re-resolve.
        if self.confirm_discard && !self.annotations.is_empty() {
            self.modal = Modal::DiscardConfirm(DiscardAction::SwitchRoot(Box::new(resolved)));
            return;
        }
        self.apply_re_root(resolved);
    }

    /// Perform an already-resolved, already-confirmed re-root: rebuild the root-bound services and
    /// reset the per-root state (including clearing the annotations, whose targets belong to the old
    /// root). Split out of [`re_root`](Self::re_root) so the discard confirm can hold the resolved
    /// target and apply it later without re-resolving.
    fn apply_re_root(&mut self, resolved: crate::root::Resolved) {
        // Rebuild the root-bound providers for the new root and respawn the worker. Overwriting
        // `job_tx` drops the old sender, so the old worker (holding the old git Arc + content)
        // exits; the new worker owns the new providers.
        let RootProviders { git, content } = (self.providers)(&resolved);
        let (job_tx, result_rx) =
            Self::spawn_worker(Arc::clone(&git), content, Arc::clone(&self.render_latest));
        self.git = git;
        self.job_tx = job_tx;
        self.result_rx = result_rx;

        // New root + fresh tree (this alone clears the cursor + expansions).
        self.root = resolved.root.clone();
        self.is_git_repo = resolved.is_git_repo;
        self.tree = TreeModel::new(resolved.root.clone());
        self.tree.set_is_git_repo(self.is_git_repo);
        self.tree.set_compact_dirs(self.compact_dirs); // a carried session preference (AC-12)
        // Recompute the cached branch for the new root's bottom-border title. Cheap and
        // synchronous: a single `git rev-parse` against the already-resolved repo root, done once
        // per re-root (not per-frame). `None` when the new root is outside a repo / detached.
        (self.current_branch, self.head_oid) = resolved
            .repo_root
            .as_deref()
            .map_or((None, None), crate::git::head_state);
        self.branch_known = true;
        // Nobody asks about the old root's branch any more.
        let unpinned = self.pending_pin.take().is_some();

        // Reset navigation/view state (AC-13). The picker is closed on a switch (AC-13 "picker
        // is closed"); `herdr`/`our_workspace_id` are session-level and deliberately left intact.
        self.focus = Focus::Tree;
        self.zoomed = false;
        // Re-rooting returns to the two-column split, so release the viewer's own host pane zoom
        // too (no-op if `Z` was never used); otherwise the pane would stay full-screen while the
        // plugin resets to the split (`herdr` is session-level and survives the re-root).
        self.leave_host_zoom();
        self.active_interaction.vertical_scroll = 0;
        self.active_interaction.horizontal_scroll = 0;
        self.tree_hscroll = 0;
        self.overrides.clear();
        // The old root's rendered content is invalid under the new root. The dispatch below
        // installs a typed loading state until the new root's first document lands.
        self.active_display = ActiveDisplay::EmptyTree(PreviewText::new(Text::raw("")));
        *self.active_wrap_index.get_mut() = None;
        let cleared_annotations = self.annotations.clear();
        self.action_notice = (cleared_annotations > 0).then(|| {
            format!(
                "Cleared {cleared_annotations} annotation{} after switching root",
                if cleared_annotations == 1 { "" } else { "s" }
            )
        });
        if unpinned {
            let dropped = "Not pinned: git did not name the branch";
            self.action_notice = Some(match self.action_notice.take() {
                Some(cleared) => format!("{cleared}. {dropped}"),
                None => dropped.into(),
            });
        }
        self.changed = BTreeMap::new();
        self.git_status = BTreeMap::new();
        // The diff-presentation flash is bound to the file it was raised over; drop it so a stale
        // hint can't linger over the freshly re-rooted tree.
        self.flash = None;
        // Close whatever modal is open (one assignment, since `modal` is now a single value). A
        // re-root only fires via picker-confirm, so in practice it's the picker being torn down —
        // but a re-root also invalidates the finder's old-root candidate list and must not strand a
        // prompt/help over the freshly re-rooted tree, so closing the lot here stays correct for any
        // future re-root trigger.
        self.modal = Modal::None;
        self.last_click = None;
        self.last_tree_click = None;
        self.bump_project_search(); // cancel a scan of the old root

        // PREFERENCES ARE CARRIED (AC-12) — deliberately NOT reset: show_ignored, hide_hidden,
        // changed_only, status_mode, changed_file_view, wheel_step, double_click_file, split_pct,
        // tree_position, tree_max_cols, split_manual, wrap_override, baseline, pinned_snapshot,
        // and preview_split_pct keep their current values. The frozen pin is a root-independent
        // reference; active/root-bound content above is reset. The fresh
        // TreeModel starts with default filter flags. `show_ignored` and `hide_hidden` are
        // git-independent, so apply them now. The changed-only *filter* is NOT applied here: it
        // must be applied against the REAL changed-set, which `dispatch_status_refresh` computes
        // off-thread — applying it now would filter against the just-cleared empty set. `poll`
        // applies it when the changed-set lands.
        self.tree.set_show_ignored(self.show_ignored);
        self.tree.set_hide_hidden(self.hide_hidden);

        // A re-root happens mid-session, so input must never block (AC-17): compute the new root's
        // status + changed-set OFF the input thread and let `poll` apply the markers + changed-only
        // filter when they arrive (as content rendering does, AC-23). The structural re-root above
        // is synchronous, so the tree is immediately navigable. Then render the first frame.
        self.dispatch_status_refresh();
        self.dispatch_render();
    }

    /// Compute the new root's working-tree status + changed-set OFF the input thread (AC-17),
    /// to be applied by [`poll`]. A non-repo has no git state — apply the (empty) changed-only
    /// filter synchronously and clear any pending fetch. Unlike at launch, nothing waits for git: this
    /// happens mid-session, where the heavier status/changed-set work must not block input.
    fn dispatch_status_refresh(&mut self) {
        if !self.is_git_repo {
            // Non-repo: both filters collapse to empty. Prefer the active mode's set.
            if self.status_mode {
                self.tree.set_changed_only(true, &self.git_status);
            } else {
                self.tree.set_changed_only(self.changed_only, &self.changed); // empty
            }
            self.drop_pending_status();
            return;
        }
        self.drop_pending_status(); // the old root's
        self.request_git_state(GitRefresh::Late);
    }

    /// Run later git refreshes (focus, `r`, editor return) off the input thread. Off by default, so a
    /// controller answers a refresh before it returns; launch always does, so the first frame has
    /// its markers.
    pub fn set_background_refresh(&mut self, on: bool) {
        self.background_refresh = on;
    }

    // ---- state accessors (used by the Presenter wiring and tests) ----------------------

    pub fn show_ignored(&self) -> bool {
        self.show_ignored
    }
    pub fn hide_hidden(&self) -> bool {
        self.hide_hidden
    }
    pub fn changed_only(&self) -> bool {
        self.changed_only
    }
    /// Whether sticky git-status mode (`d`) is active.
    pub fn status_mode(&self) -> bool {
        self.status_mode
    }
    pub fn baseline(&self) -> Baseline {
        self.baseline
    }
    pub fn focus(&self) -> Focus {
        self.focus
    }
    pub fn zoomed(&self) -> bool {
        self.zoomed
    }
    /// The tree column's width as a percentage of the pane (carried across a re-root, AC-12).
    pub fn split_pct(&self) -> u16 {
        self.split_pct
    }
    /// Whether the `w` override is currently forcing wrap ON (carried across a re-root, AC-12).
    /// `Some(false)` (force wrap off / horizontal-scroll) and `None` (per-mode default) both read
    /// as `false` here — the getter reports the force-on state the tests assert after toggling.
    pub fn wrap_override(&self) -> bool {
        self.wrap_override == Some(true)
    }
    pub fn tree(&self) -> &TreeModel {
        &self.tree
    }
    /// The current tree root. Exposed so tests can assert re-root results.
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn content(&self) -> &Text<'static> {
        self.active_display.text().text()
    }

    /// The complete settled active file preview, or `None` for loading, directory, and empty-tree
    /// displays. This is the copy seam used by the pinned-snapshot lifecycle.
    pub fn active_document(&self) -> Option<&PreviewDocument> {
        self.active_display.document()
    }

    fn active_lines(&self) -> &[Line<'static>] {
        &self.active_display.text().text().lines
    }

    fn active_source(&self) -> Option<&[String]> {
        self.active_display.source()
    }

    /// The transient action notice from the last intent, if any. Exposed for tests that need
    /// to inspect it directly (e.g. the re-root failure guard, AC-16).
    pub fn action_notice(&self) -> Option<&str> {
        self.action_notice.as_deref()
    }

    /// Show a self-expiring status hint. It fades on its own (see [`Flash`]); unlike
    /// [`action_notice`](Self::action_notice) it survives an idle screen but is replaced whenever
    /// a newer flash is set.
    fn set_flash(&mut self, text: impl Into<String>) {
        let now = Instant::now();
        self.flash = Some(Flash {
            text: text.into(),
            dim_at: now + FLASH_FULL,
            deadline: now + FLASH_FULL + FLASH_DIM,
            dim: false,
        });
    }

    /// Advance the flash clock to `now`, expiring or dimming it as time passes. Returns `true`
    /// only when the visible state changed (dim transition or removal) so the event loop redraws
    /// exactly once per transition, never on every idle tick. Called from the run loop each tick.
    pub fn tick_flash(&mut self, now: Instant) -> bool {
        let Some(f) = self.flash.as_mut() else {
            return false;
        };
        if now >= f.deadline {
            self.flash = None;
            return true;
        }
        let should_dim = now >= f.dim_at;
        if should_dim != f.dim {
            f.dim = should_dim;
            return true;
        }
        false
    }

    /// The active flash's text, if any. Exposed for tests.
    pub fn flash_text(&self) -> Option<&str> {
        self.flash.as_ref().map(|f| f.text.as_str())
    }

    /// The open worktree picker's state, or `None` when it is closed. Exposed so the Presenter
    /// can draw it and tests can assert the rows / pre-selected cursor.
    pub fn picker(&self) -> Option<&PickerState> {
        self.modal.picker()
    }

    /// Whether a re-root's off-thread status/changed-set fetch is still pending (not yet applied
    /// by [`poll`]). Exposed so a test can assert that a synchronous refresh drops the pending
    /// async fetch, so a stale async result cannot later clobber the freshly-refreshed state.
    pub fn status_refresh_pending(&self) -> bool {
        self.pending_git.is_some()
    }

    /// The session-level launch base-branch hint, carried across re-roots.
    /// Exposed so a test can assert the hint survives a re_root.
    pub fn base_branch_hint(&self) -> Option<&str> {
        self.base_branch.as_deref()
    }

    /// All notices to surface: the transient action notice (if any) followed by the content
    /// pane's own notices.
    pub fn notices(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(n) = &self.action_notice {
            out.push(n.clone());
        }
        out.extend(self.active_display.notices().iter().cloned());
        out
    }

    /// The effective view mode for the selected file (override or policy default), or `None`
    /// when nothing is selected. Directories normally have no view mode, except in git-status
    /// mode (`d`) where they render a directory-scoped working-tree Diff.
    pub fn selected_view_mode(&self) -> Option<ViewMode> {
        let node = self.tree.selected()?;
        if node.kind != NodeKind::File {
            return if self.status_mode && self.is_git_repo {
                Some(ViewMode::Diff)
            } else {
                None
            };
        }
        Some(self.effective_mode(&node.path))
    }

    /// Inject the optional spotlight dismissal record before the first draw. No remote I/O.
    pub fn set_spotlight_dismissal_store(
        &mut self,
        store: Box<dyn update::dismissal::SpotlightDismissalStore>,
    ) {
        self.dismissed_spotlight = store.load();
        self.spotlight_dismissal_store = Some(store);
    }

    /// Install the initial remote-notice snapshot plus the receiver a background probe uses to
    /// deliver one complete replacement. Called once by the run loop after construction; the
    /// default snapshot keeps every existing no-update call site inert.
    pub fn set_update(&mut self, state: UpdateState) {
        self.notice_snapshot = state.initial;
        self.notice_rx = state.rx;
    }

    /// The last complete remote-notice state applied by the controller. Exposed for integration
    /// tests and the later notice presenters; callers receive the same atomic unit `poll` applies.
    pub fn notice_snapshot(&self) -> &NoticeSnapshot {
        &self.notice_snapshot
    }

    /// Install the formatted Settings section body (AC-15, AC-18), so [`open_help`](Self::open_help)
    /// appends a third "Settings" section to the `?` overlay. Called once by `app::run` after
    /// construction (mirrors [`set_update`](Self::set_update)); a test that never calls this keeps
    /// the pre-existing two-section overlay.
    pub fn set_settings_display(
        &mut self,
        eff: &crate::config::EffectiveSettings,
        outcome: &crate::config::LoadOutcome,
        config_path: &std::path::Path,
        wired: &crate::help::SettingsWired,
    ) {
        self.settings_display = Some(crate::help::settings_text(eff, outcome, config_path, wired));
    }

    /// Inject the host query channel + the viewer's own workspace id (mirrors [`set_update`]).
    /// Called by `app::run` after construction; tests that exercise the picker call it with a
    /// fake [`HerdrCli`]. Session-level — NOT reset on a re-root (the viewer's workspace doesn't
    /// change when the tree does). Absent ⇒ a git-only picker with no agent overlay (AC-15).
    ///
    /// [`set_update`]: Self::set_update
    pub fn set_host(&mut self, herdr: Box<dyn HerdrCli>, workspace_id: Option<String>) {
        self.herdr = Some(herdr);
        self.our_workspace_id = workspace_id;
    }

    /// Inject the Rex host channel + session/block identifiers for `Z` pane zoom and the `W`
    /// worktree picker's agent overlay when running inside Rex terminal. Session-level — NOT reset
    /// on a re-root.
    pub fn set_rex_host(
        &mut self,
        rex: Box<dyn RexCli>,
        session_id: Option<String>,
        block_id: Option<String>,
    ) {
        self.rex = Some(rex);
        self.rex_session_id = session_id;
        self.rex_block_id = block_id;
    }

    /// Inject the OS opener seam used by the `O` / `R` hand-offs (open-with-default-app /
    /// reveal-in-file-manager). Injected post-construction (like `set_host`) so the controller
    /// stays hermetic in tests — a test injects a fake; production injects the live opener (AC-13).
    pub fn set_opener(&mut self, opener: Box<dyn crate::opener::Opener>) {
        self.opener = Some(opener);
    }

    /// Install the effective key bindings resolved from the registry + the config's `[keys]` table,
    /// plus the resolver's [`KeyLoadOutcome`](crate::input::KeyLoadOutcome). Called once by
    /// `app::run` after construction (mirrors [`set_settings_display`](Self::set_settings_display));
    /// a test that never calls it keeps the [`default_bindings`](crate::input::default_bindings) set
    /// from `Controller::new`. Read-only wiring: it only stores in-memory state, never writes (AC-23).
    pub(crate) fn set_keybindings(
        &mut self,
        bindings: crate::input::EffectiveBindings,
        outcome: crate::input::KeyLoadOutcome,
    ) {
        self.bindings = bindings;
        self.key_load_outcome = outcome;
    }

    /// The effective key bindings the run loop decodes each key event against.
    pub(crate) fn bindings(&self) -> &crate::input::EffectiveBindings {
        &self.bindings
    }

    /// The `[keys]` resolution outcome (rejected entries), for the Keybindings overlay to
    /// surface which bindings were ignored (AC-16).
    pub(crate) fn key_load_outcome(&self) -> &crate::input::KeyLoadOutcome {
        &self.key_load_outcome
    }

    /// Apply the startup hide-dotfiles default from config (AC-9). Called once by `app::run`
    /// right after construction, before the first draw. Mirrors `toggle_hidden`'s two-field
    /// update (the controller's own `hide_hidden` mirror plus the tree's filter) so the later
    /// interactive `.` toggle reads a value already in sync with what it's hiding, rather than
    /// re-applying (or silently undoing) the configured default on the very first press.
    pub fn apply_hide_dotfiles(&mut self, hide: bool) {
        if hide == self.hide_hidden {
            // No change from the current (startup) state — `Controller::new`'s initial render
            // already reflects it, so re-rendering would be redundant. This is the common
            // no-config case, where `hide` is the default `false`.
            return;
        }
        self.hide_hidden = hide;
        self.tree.set_hide_hidden(hide);
        // Hiding dotfiles can shift which node the cursor lands on (e.g. a leading dotfile
        // sorting first at cursor 0), so re-render the content pane for the (possibly) new
        // selection — mirrors toggle_hidden's own post-filter re-render, and supersedes
        // `Controller::new`'s single unfiltered render dispatched just before this runs.
        self.dispatch_render();
    }

    /// Apply the startup show-ignored default from config (issue #119). Called once by `app::run`
    /// right after construction, before the first draw. Mirrors `apply_hide_dotfiles`'s two-field
    /// update (the controller's own `show_ignored` mirror plus the tree's filter) so the later
    /// interactive `i` toggle reads a value already in sync with what it's revealing, rather than
    /// re-applying (or silently undoing) the configured default on the very first press. `.git/`
    /// is unaffected either way -- the tree never browses into it regardless of this filter.
    pub fn apply_show_ignored(&mut self, show: bool) {
        if show == self.show_ignored {
            // No change from the current (startup) state -- `Controller::new`'s initial render
            // already reflects it, so re-rendering would be redundant. This is the common
            // no-config case, where `show` is the default `false`.
            return;
        }
        self.show_ignored = show;
        self.tree.set_show_ignored(show);
        // Revealing ignored entries can shift which node the cursor lands on, so re-render the
        // content pane for the (possibly) new selection -- mirrors `toggle_ignore`'s own
        // post-filter re-render, and `apply_hide_dotfiles`'s same reasoning.
        self.dispatch_render();
    }

    /// Apply the config-driven `confirm_discard` switch. Pure in-memory wiring.
    pub fn apply_confirm_discard(&mut self, confirm: bool) {
        self.confirm_discard = confirm;
    }

    /// Apply the config-driven `compact_dirs` tree shape: draw a chain of single-child directories
    /// as one row. Called once by `app::run` right after construction, before the first draw, and
    /// re-applied on a re-root (the tree is rebuilt, but this is a session preference). Compaction
    /// changes only how rows are grouped and labelled — never which files the tree shows — so
    /// unlike `apply_hide_dotfiles` it cannot move the selection onto a different file and needs no
    /// re-render.
    pub fn apply_compact_dirs(&mut self, on: bool) {
        self.compact_dirs = on;
        self.tree.set_compact_dirs(on);
    }

    /// Apply the config-driven `expand_changed` switch. Called once by `app::run` right after
    /// construction, so turning it on opens the folders of every file the launch status already
    /// lists; from then on each status that lands opens the folders of its newly changed files.
    pub fn apply_expand_changed(&mut self, on: bool) {
        self.expand_changed = on;
        if on {
            let status = self.git_status.clone();
            self.expand_new_changes(&status, &BTreeMap::new());
        }
    }

    /// Apply the config-driven `changed_only` startup switch: start as if `c` had already been
    /// pressed once (the changed-only tree against the active baseline). Called once by `app::run`
    /// right after construction, before the launch open target. Reuses the `c` toggle, so it is
    /// inert outside a git repo (the full tree shows) and re-renders for the filtered selection.
    /// The flag then lives on like a pressed `c`: later refreshes, `b`, and re-roots carry it, and
    /// `c` turns it off. `false` changes nothing. A clean checkout filters to an empty tree, which
    /// a config key (unlike a pressed `c`) leaves unexplained, so that case raises a notice saying
    /// why and how to get the full tree back.
    pub fn apply_changed_only(&mut self, on: bool) {
        if on && !self.changed_only {
            let _ = self.toggle_changed_only();
            if self.changed_only && self.tree.visible_nodes().is_empty() {
                self.action_notice = Some("Changed only: no changed files (c shows all)".into());
            }
        }
    }

    /// Apply a launch **open target** once at startup: resolve `path` under the tree **root**,
    /// **reveal in tree**, dispatch a render, and (when a line is set) queue a **go to line** via
    /// [`pending_goto`](Self::pending_goto) after forcing the source-mapped view when needed.
    ///
    /// Soft failures only: a path outside the root, or a missing / non-file path, sets a non-fatal
    /// [`action_notice`](Self::action_notice) and leaves the selection unchanged (AC-N5, AC-20).
    ///
    /// Narrow-pane zoom is deferred: on success sets [`pending_open_zoom`](Self::pending_open_zoom)
    /// so the first [`set_content_viewport`](Self::set_content_viewport) zooms only when the
    /// content column is actually hidden (tree-only layout), matching the file finder's confirm
    /// path without always zooming on a wide first paint.
    pub fn apply_open_target(&mut self, target: &crate::open_target::OpenTarget) {
        let Some(abs) = crate::open_target::resolve_under_root(&self.root, &target.path) else {
            self.action_notice = Some(format!("Could not open {}: outside tree root", target.path));
            return;
        };
        if !self.tree.reveal(&abs) {
            self.action_notice = Some(format!("Could not open {}", target.path));
            return;
        }
        // reveal() may have relaxed changed_only / hide_hidden / show_ignored — re-sync controller
        // mirrors (same as the file finder's confirm path, plus show_ignored for launch targets).
        self.resync_filter_mirrors();
        // Defer zoom until the first real layout measurement (see `set_content_viewport`).
        self.pending_open_zoom = true;
        // Success notice: echo the open target as a line reference. Cleared on the next intent,
        // same as other action notices.
        self.action_notice = Some(format!("Opened {}", target.display_ref()));

        if let Some(line) = target.goto_line() {
            // Mirror `:` confirm: a transformed view (diff / rendered md) has no 1:1 source row,
            // so force SyntaxContent and queue the jump for when that render lands. The same while a
            // git status is on its way: it could turn the view into a diff.
            if (self.selected_view_mode() != Some(ViewMode::SyntaxContent)
                || self.status_refresh_pending())
                && let Some(path) = self
                    .tree
                    .selected()
                    .filter(|n| n.kind == NodeKind::File)
                    .map(|n| n.path.clone())
            {
                self.overrides.insert(path, ViewMode::SyntaxContent);
            }
            self.dispatch_render();
            if self.active_display.is_loading()
                && self.tree.selected().as_ref().map(|n| n.path.as_path()) == Some(abs.as_path())
            {
                self.pending_goto = Some((self.latest_seq, line));
            }
        } else {
            self.dispatch_render();
        }
        // After dispatch (which clears prior flash), arm a passive range highlight for
        // `path:start-end` only — display-only, auto-expires, no line-select modal.
        if let (Some(a), Some(b)) = (target.line, target.end_line) {
            let (start, end) = if a <= b { (a, b) } else { (b, a) };
            self.open_range_flash = Some(OpenRangeFlash {
                start,
                end,
                deadline: Instant::now() + OPEN_RANGE_FLASH,
            });
        }
    }

    /// Advance the launch open-range highlight clock. Returns `true` when the highlight expired
    /// so the event loop redraws once.
    pub fn tick_open_range_flash(&mut self, now: Instant) -> bool {
        let Some(f) = &self.open_range_flash else {
            return false;
        };
        if now >= f.deadline {
            self.open_range_flash = None;
            true
        } else {
            false
        }
    }

    /// Inclusive range of the active passive open-range flash, if any. Exposed for tests.
    pub fn open_range_flash_lines(&self) -> Option<(usize, usize)> {
        self.open_range_flash.as_ref().map(|f| (f.start, f.end))
    }

    /// Set the mouse-wheel **scroll step** from the effective config (`scroll_lines`). Called once
    /// at startup, mirroring [`apply_hide_dotfiles`](Self::apply_hide_dotfiles). The resolver has
    /// already clamped the value to ≥ 1, so a wheel event always advances at least one line/item;
    /// storing it as `isize` lets the wheel handlers negate it for wheel-up. Affects the content
    /// pane, the finder list, and the help overlay (not the tree, which is sign-only).
    pub fn apply_scroll_lines(&mut self, lines: u16) {
        // Defensive floor at the public boundary: the resolver already clamps to >= 1, but a `0`
        // reaching here (a future caller, a direct test) would freeze wheel scrolling — guard it
        // locally so the invariant holds regardless of how the value arrives.
        self.wheel_step = lines.max(1) as isize;
    }

    /// Seed the tree file double-click action from the effective config (`double_click_file`).
    /// Called once at startup, mirroring [`apply_scroll_lines`](Self::apply_scroll_lines).
    /// Directories always keep expand/collapse regardless of this setting.
    pub fn apply_double_click_file(&mut self, action: crate::config::DoubleClickFile) {
        self.double_click_file = action;
    }

    /// Seed the startup split ratio from the effective config (`tree_width`). Called once at
    /// startup, mirroring [`apply_hide_dotfiles`](Self::apply_hide_dotfiles). The live keyboard/drag
    /// resize adjusts `split_pct` afterward within the session; this only sets its initial value.
    pub fn apply_tree_width(&mut self, pct: u16) {
        // Defensive clamp at the public boundary: the resolver already clamps to
        // `SPLIT_MIN..=SPLIT_MAX`, but guard locally so a direct/out-of-range caller can never
        // collapse a column (matches the live-resize clamp).
        self.split_pct = pct.clamp(SPLIT_MIN, SPLIT_MAX);
    }

    /// Seed the startup tree side from the effective config (`tree_position`). Called once at
    /// startup, mirroring [`apply_hide_dotfiles`](Self::apply_hide_dotfiles). Pure layout state read
    /// by the Presenter through the view state — no re-render needed (the content is unchanged).
    pub fn apply_tree_position(&mut self, position: crate::config::TreePosition) {
        self.tree_position = position;
    }

    /// Seed the startup tree column cap from the effective config (`tree_max_cols`). Called once at
    /// startup, mirroring [`apply_hide_dotfiles`](Self::apply_hide_dotfiles). Pure layout state read
    /// by the Presenter through the view state — no re-render needed (the content is unchanged).
    pub fn apply_tree_max_cols(&mut self, cols: u16) {
        // Defensive floor at the public boundary: the resolver already clamps to >= MIN_TREE_MAX_COLS,
        // but guard locally so a direct/out-of-range caller can never cap the tree to nothing.
        self.tree_max_cols = cols.max(crate::config::MIN_TREE_MAX_COLS);
    }

    /// Record the active content viewport `(width, height)` the Presenter last drew into, so content
    /// scrolling can be clamped to it. Called by the run loop after each draw.
    ///
    /// Returns `true` when the run loop should redraw immediately: a deferred launch-open zoom
    /// just activated because this frame's content column was hidden (`width == 0`). The current
    /// frame already painted tree-only; the next paint shows the zoomed file.
    pub fn set_content_viewport(&mut self, width: u16, height: u16) -> bool {
        let text_only = ContentPane {
            width,
            height,
            rows: height,
            ..ContentPane::default()
        };
        self.measure_content(width, height, text_only)
    }

    /// [`set_content_viewport`](Self::set_content_viewport) with the pane around the text area. The
    /// text width alone cannot tell a resize from a scrollbar that comes and goes: `Rendering…` is
    /// one line, so between two long files the text area widens and narrows again though the pane
    /// never changed.
    fn measure_content(&mut self, width: u16, height: u16, pane: ContentPane) -> bool {
        // Launch open target (narrow pane): first real measurement decides zoom. Must run even
        // when width/height are unchanged from the initial (0, 0), otherwise a tree-only first
        // frame would never trigger the zoom.
        let mut need_redraw = false;
        if self.pending_open_zoom {
            self.pending_open_zoom = false;
            if width == 0 {
                // Same as finder confirm / tree Enter on a file when content is not visible.
                self.zoomed = true;
                self.focus = Focus::Content;
                need_redraw = true;
            }
        }
        // A hidden pane measures 0. It keeps its last size, so hiding it renders nothing and showing
        // it again renders nothing either unless it comes back at another width.
        let shown = pane.width > 0;
        let changed = shown && pane != self.content_pane;
        let resized = shown && pane.width != self.content_pane.width;
        if shown {
            self.content_pane = pane;
        }
        // The frame decided on a scrollbar by the rows counted for the pane as it was before. Paint
        // again when the pane as it is now calls for the other one.
        need_redraw |= changed && self.text_width() != width;
        if width != self.active_interaction.viewport_width
            || height != self.active_interaction.viewport_height
        {
            self.active_interaction.viewport_width = width;
            self.active_interaction.viewport_height = height;
            // A changed viewport can shrink the max offset (e.g. a taller pane or a vanished
            // notice), so an existing scroll could now point past the end, leaving blank space;
            // re-clamp both axes to the new geometry and ask for another paint if either offset
            // moved (since this frame already painted at the pre-clamp offset).
            let offsets = |interaction: &PreviewInteractionState| {
                (interaction.vertical_scroll, interaction.horizontal_scroll)
            };
            let before = offsets(&self.active_interaction);
            self.clamp_active_interaction();
            need_redraw |= offsets(&self.active_interaction) != before;
        }
        // A width-sensitive delegate must reflow to the new width, preserving scroll and search
        // (unlike a selection-change render). Only the latest render says anything about the current
        // file's scrollbar.
        if resized || shown && self.settled() && self.laid_out_for_another_pane() {
            self.rerender_after_resize();
        } else if shown
            && self.settled()
            && let Some(width) = self.corrected_width(width)
        {
            self.rerender_for_width(Some(width));
        }
        need_redraw
    }

    /// The width the displayed text gets in the content pane: all of it, or what a scrollbar leaves
    /// when the text is too long for that. The Presenter decides by the same rule and row count.
    fn text_width(&self) -> u16 {
        let full = self.full_text_width();
        if !self.content_pane.framed {
            return full;
        }
        let wrap = self.active_wrap();
        crate::presenter::content_text_width(
            (full, self.content_pane.rows),
            self.rows_without_scrollbar(wrap),
            self.active_display.text().max_width(),
            wrap,
        )
    }

    /// The rows the pane needs to show the displayed text without a scrollbar, its notices included.
    fn rows_to_fit(&self) -> usize {
        let wrap = self.active_wrap();
        let width = self.active_display.text().max_width();
        self.active_display.notices().len()
            + self.rows_without_scrollbar(wrap)
            + crate::presenter::sideways_bar_rows(width, self.full_text_width(), wrap)
    }

    /// The rows the pane has for a file and the file's own notices, as long as what else it says now
    /// stays there.
    fn rows_for_a_file(&self) -> u16 {
        self.content_pane
            .height
            .saturating_sub(self.passing_notices())
    }

    /// The rows taken by the answer to the last key press and by a flash. Both go away again.
    fn passing_notices(&self) -> u16 {
        u16::from(self.action_notice.is_some()) + u16::from(self.flash.is_some())
    }

    /// The width the displayed text has when it needs no scrollbar.
    fn full_text_width(&self) -> u16 {
        let pad_left = self
            .active_display
            .presentation()
            .is_some_and(PreviewPresentation::pad_left);
        self.content_pane.full_width(pad_left)
    }

    /// Whether the displayed text suits neither width this pane can give it. Its render was on its way
    /// or held back when the pane was resized, or sent before the pane was ever drawn.
    fn laid_out_for_another_pane(&self) -> bool {
        let full = self.full_text_width();
        let beside_bar = full.saturating_sub(crate::presenter::SCROLLBAR_COLUMNS);
        self.content_pane.framed
            && self
                .laid_out_width
                .is_some_and(|width| width != full && width != beside_bar)
    }

    /// The width to render the settled file for instead, now that it was drawn at `drawn`.
    ///
    /// Some text takes fewer rows in fewer columns. If it is too long for the full width and fits
    /// beside a scrollbar it then does not need, neither width agrees with itself, and correcting one
    /// for the other would never end. The narrower layout is complete, so it stays.
    fn corrected_width(&mut self, drawn: u16) -> Option<u16> {
        let laid_out = self.laid_out_width?;
        let full = self.full_text_width();
        let height = usize::from(self.rows_for_a_file());
        if laid_out == drawn {
            // Beside a scrollbar, in a pane that has as many rows now as all of the columns took.
            let fits_now = self.rows_for_all_columns.is_some_and(|rows| rows <= height);
            return (drawn < full && fits_now).then_some(full);
        }
        if drawn < full {
            if laid_out == full {
                // The frame has shown that it is too long, whatever the count says.
                self.rows_for_all_columns = Some(self.rows_to_fit().max(height + 1));
            }
        } else if self.rows_for_all_columns.is_some_and(|rows| rows > height) {
            return None;
        }
        Some(drawn)
    }

    /// Take everything the Presenter measured while drawing one frame. Returns `true` when the run
    /// loop should paint again at once, as [`set_preview_viewports`](Self::set_preview_viewports).
    pub fn set_drawn_frame(&mut self, viewports: PreviewViewports, geom: PaneGeometry) -> bool {
        let (width, height) = viewports.active;
        let rows = geom.content_rows();
        let notices = self.active_display.notices().len() as u16 + self.passing_notices();
        let active_redraw = self.measure_content(
            width,
            height,
            ContentPane {
                width: geom.content_title_rect.map_or(0, |title| title.width),
                rows,
                height: rows.saturating_add(notices),
                left_gap: crate::presenter::LEFT_GAP_COLUMNS,
                framed: true,
            },
        );
        let pinned_redraw = self.set_pinned_viewport(viewports.pinned);
        self.set_pane_geometry(geom);
        active_redraw || pinned_redraw
    }

    /// Forward the Presenter's preview viewport feedback to `set_content_viewport` (active pane)
    /// and `set_pinned_viewport` (pin). Returns `true` when either pane needs an immediate
    /// repaint (deferred launch-open zoom, post-draw scroll clamp, or hidden-pin focus hand-off).
    pub fn set_preview_viewports(&mut self, viewports: PreviewViewports) -> bool {
        let active_redraw = self.set_content_viewport(viewports.active.0, viewports.active.1);
        let pinned_redraw = self.set_pinned_viewport(viewports.pinned);
        active_redraw || pinned_redraw
    }

    /// Receive the hit-test geometry the Presenter drew this frame (fed back from the draw
    /// closure), so the next mouse event is mapped against the live layout.
    ///
    /// Also re-clamps the finder's stored horizontal scroll to the maximum the Presenter just
    /// measured (`finder_max_hscroll`) — mirroring how [`set_content_viewport`](Self::set_content_viewport)
    /// re-clamps `active_interaction.horizontal_scroll` (via `clamp_active_interaction`).
    /// `scroll_right` is monotonic, so over-scrolling right would otherwise leave the offset parked
    /// past the widest row, making the first few left presses appear to do nothing until the
    /// overshoot burned down.
    pub fn set_pane_geometry(&mut self, geom: PaneGeometry) {
        // Read the measured maxima before `geom` is moved into `self.geom`, then clamp each modal's
        // stored hscroll to it — both Expand (finder/picker scroll_right) are monotonic, so without
        // this an over-scroll right parks the offset past the widest row.
        let finder_max_hscroll = geom.finder_max_hscroll;
        let picker_max_hscroll = geom.picker_max_hscroll;
        // The help body's measured viewport height and its WRAPPED row total — used to enforce the
        // scroll bottom-bound that was deferred (AC-9): `scroll_by` only saturates at 0, so the lower
        // clamp is applied here against the live geometry, exactly as the finder/picker re-clamp their
        // hscroll. The body is drawn with `Paragraph::wrap`, so its offset is in wrapped rows — clamp
        // against the wrapped total the Presenter measured (`help_body_rows`), NOT raw `lines.len()`,
        // or a long changelog's last entries stay unreachable (mirrors the content pane's clamp).
        let help_body_height = geom.help_body_height;
        let help_body_rows = geom.help_body_rows;
        self.geom = geom;
        if let Some(finder) = self.modal.finder_mut() {
            finder.clamp_hscroll(finder_max_hscroll);
        }
        if let Some(search) = self.modal.project_search_mut() {
            search.clamp_hscroll(finder_max_hscroll);
        }
        if let Some(picker) = self.modal.picker_mut() {
            picker.clamp_hscroll(picker_max_hscroll);
        }
        if let Some(help) = self.modal.help_mut() {
            help.clamp_scroll(help_body_rows, help_body_height);
        }
    }

    /// The content scroll offset (lines). Exposed for the Presenter wiring and tests.
    pub fn content_scroll(&self) -> u16 {
        self.active_interaction.vertical_scroll
    }

    /// The active preview's complete mutable interaction state.
    pub fn active_interaction(&self) -> &PreviewInteractionState {
        &self.active_interaction
    }

    /// Mutably access the active preview's interaction state.
    ///
    /// The controller clamps and projects this state through its regular input and
    /// presentation paths.
    pub fn active_interaction_mut(&mut self) -> &mut PreviewInteractionState {
        &mut self.active_interaction
    }

    /// How many times the active or pinned preview's wrapped rows were laid out, instead of reusing
    /// the layout already made for the same document, width and line-select marks.
    ///
    /// A test seam like [`crate::tree::TreeModel::walk_counts`]: take it before and after a burst of
    /// scrolls or draws and assert the delta, so "wrapped rows are not re-walked" is proved by a
    /// count rather than a stopwatch. Monotonic.
    pub fn extent_recomputes(&self) -> usize {
        self.extent_recomputes.get()
    }

    /// The most recently dispatched render's sequence number.
    ///
    /// A read-only observability seam for tests: both [`dispatch_render`](Self::dispatch_render)
    /// and [`dispatch_reflow`](Self::dispatch_reflow) bump this SYNCHRONOUSLY before the job is
    /// sent to the (already running, single) render worker, so an unchanged value proves no render
    /// was dispatched. That is the deterministic
    /// way to assert a negative here — sleeping to "give a wrong render time to land" passes
    /// vacuously whenever the render lands after the window (see AGENTS.md, "Tests prove things
    /// deterministically").
    pub fn render_seq(&self) -> u64 {
        self.latest_seq
    }

    /// Assemble the [`ViewState`] the Presenter draws from: the visible tree rows + cursor,
    /// the current content and notices, and focus. The narrow-split decision (AC-21) is the
    /// Presenter's, from the live frame width.
    pub fn view_state(&self) -> ViewState {
        // Build the visible node list once and read the selection from it, rather than calling
        // `tree.selected()` (which builds the whole list again) a second time
        // for the wrap decision — `visible_nodes()` is the hot, per-frame path.
        let nodes = self.tree.visible_nodes();
        let selected = self.tree.cursor_in(&nodes);
        // Active wrapping follows the settled display's captured presentation (so layout and
        // scrolling stay in lockstep without rebuilding the rows on every scroll), and falls
        // back to the selected node while a render is still in flight or no file is loaded.
        let wrap = self.active_wrap_with(nodes.get(selected));
        // The wrapped-aware row layout, so the scrollbar is sized by the SAME rows the scroll clamp
        // uses (raw `lines.len()` undercounts under wrap). Built with the wrap we already have — no
        // extra tree walk.
        let rows = self.active_rows_for(wrap);
        // Inset the transformed views (rendered markdown / diff) one column from the left border so
        // their delegate output — which starts at column 0 — doesn't hug it; syntax/plain files
        // already get that gap from bat's line-number gutter, so they stay flush (no double gap).
        // Captured with the applied display so the gap changes in lockstep with the body.
        let content_pad_left = self
            .active_display
            .presentation()
            .is_some_and(PreviewPresentation::pad_left);
        // Gutter width for a character selection's highlight (0 when not applicable); computed once
        // here so the line-select snapshot below stays a pure read.
        let sel_gutter = self.selection_gutter_len();
        let line_select = self
            .modal
            .line_select()
            .map(|s| {
                let (start, end) = s.selection();
                let char_sel = if s.is_char_mode() {
                    let ((sl, sc), (el, ec)) = s.char_span();
                    Some(CharSelView {
                        start_line: sl,
                        start_col: sc,
                        end_line: el,
                        end_col: ec,
                        gutter: sel_gutter,
                    })
                } else {
                    None
                };
                LineSelectView {
                    marker: s.marker(),
                    start,
                    end,
                    char_sel,
                    passive: false,
                }
            })
            .or_else(|| {
                self.open_range_flash.as_ref().map(|f| LineSelectView {
                    marker: f.start,
                    start: f.start,
                    end: f.end,
                    char_sel: None,
                    passive: true,
                })
            });
        let selection = self
            .active_interaction
            .selection
            .as_ref()
            .filter(|s| {
                let (a, b) = s.char_span();
                a != b
            })
            .map(|s| {
                let ((sl, sc), (el, ec)) = s.char_span();
                CharSelView {
                    start_line: sl,
                    start_col: sc,
                    end_line: el,
                    end_col: ec,
                    gutter: self.content_gutter_len(sl),
                }
            });
        ViewState {
            nodes,
            selected,
            active: PreviewProjection {
                content: self.active_display.text().shared(),
                max_width: Some(self.active_display.text().max_width()),
                notices: self.notices(),
                flash: self.flash.as_ref().map(|f| crate::presenter::FlashLine {
                    text: f.text.clone(),
                    dim: f.dim,
                }),
                title: self.active_display.title(),
                rendering: self.active_display.is_loading(),
                scroll: self.active_interaction.vertical_scroll,
                hscroll: self.active_interaction.horizontal_scroll,
                rows: self.rows_without_scrollbar(wrap).min(u16::MAX.into()) as u16,
                wrap,
                wrap_index: rows.into_wrap_index(),
                pad_left: content_pad_left,
                search: self
                    .active_interaction
                    .search
                    .as_ref()
                    .map(|s| ContentSearch {
                        matches: s.matches.clone(),
                        current: s.current,
                    }),
                line_select,
                selection,
                origin: None,
            },
            pinned: self.pinned_projection(),
            focus: self.focus,
            // Last frame's tree offset, so the Presenter scrolls minimally from it (#45): selecting
            // a row already in view — e.g. a mouse click — never jumps the viewport.
            tree_scroll: self.geom.tree_scroll,
            tree_hscroll: self.tree_hscroll,
            preview_split_pct: self.preview_split_pct,
            split_pct: self.split_pct,
            tree_position: self.tree_position,
            tree_max_cols: self.tree_max_cols,
            split_manual: self.split_manual,
            zoomed: self.zoomed,
            remote_notice_status: self.remote_notice_status(),
            picker: self.picker_view(),
            finder: self.project_search_view().or_else(|| self.finder_view()),
            annotation_count: self.annotations.len(),
            annotation_overview: self.annotation_overview_view(),
            annotation_editor: self.annotation_editor_view(),
            discard_confirm: self.discard_confirm_view(),
            annotation_indicators: self.annotation_indicators_view(),
            // The tree's top-border title is the root directory basename; the bottom is the cached
            // current branch. The basename is empty only for a filesystem-root `/`, where
            // the Presenter falls back to "Files".
            root_name: self
                .root
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            branch: self.current_branch.clone(),
            // AC-12: name the pin's worktree only when it is not the one being viewed. Compare the
            // full root paths, never the basenames — two checkouts of the same repo commonly share
            // a basename, and a basename comparison would hide exactly the cross-worktree pin the
            // label exists to mark.
            pinned_foreign_root: self.pinned_snapshot.as_ref().and_then(|pin| {
                let origin_root = pin.document.origin().root();
                (origin_root != self.root).then(|| {
                    origin_root
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| origin_root.to_string_lossy().into_owned())
                })
            }),
            prompt: self.bottom_line(),
            help: self.help_view(),
        }
    }

    /// Build the bottom-line string shown in `ViewState.prompt`. Single source of truth for all
    /// three cases: an open prompt (go-to-line or search while typing), a committed search (prompt
    /// closed but the focused preview's committed `search` is Some), and nothing active (returns
    /// `None`).
    ///
    /// Priority:
    ///   1. Open prompt → label + query + (for Search) live match count.
    ///   2. Committed search (no open prompt) → query + count + n/N/Esc hint.
    ///   3. Neither → `None` (Presenter draws nothing on the bottom row).
    fn bottom_line(&self) -> Option<String> {
        if let Some(p) = self.modal.prompt() {
            match p.mode {
                crate::infile::PromptMode::GoToLine => {
                    Some(format!("Go to line: {}", p.input.query()))
                }
                crate::infile::PromptMode::Search => {
                    let q = p.input.query();
                    let count = self.search_count_fragment(q, self.prompt_target);
                    Some(format!("Search: {q}{count}"))
                }
            }
        } else {
            self.search_status_line()
        }
    }

    /// The count/hint fragment appended after the query while a search is active.
    ///
    /// - Empty query → empty string (nothing appended; label reads `Search: `).
    /// - Non-empty, 0 matches → ` (no matches)`.
    /// - Non-empty, ≥1 match → ` ({current+1}/{total})`.
    fn search_count_fragment(&self, query: &str, target: PreviewTarget) -> String {
        if query.is_empty() {
            return String::new();
        }
        match self.target_search(target) {
            None => String::new(),
            Some(s) if s.matches.is_empty() => " (no matches)".to_owned(),
            Some(s) => format!(" ({}/{})", s.current + 1, s.matches.len()),
        }
    }

    /// Build the committed-search status + hint bar shown while a search is committed (prompt
    /// closed, the focused preview's committed `search` is `Some`). Returns `None` when no
    /// committed search is active.
    ///
    /// Format:
    /// - ≥1 match: `Search: {query} ({current+1}/{total}) · n next · N prev · Esc clear`
    /// - 0 matches: `Search: {query} (no matches) · Esc clear`
    fn search_status_line(&self) -> Option<String> {
        let s = self.target_search(self.focus_preview_target())?;
        let q = &s.query;
        let line = if s.matches.is_empty() {
            format!("Search: {q} (no matches) · Esc clear")
        } else {
            format!(
                "Search: {q} ({}/{}) · n next · N prev · Esc clear",
                s.current + 1,
                s.matches.len()
            )
        };
        Some(line)
    }

    /// Whether the currently displayed active preview wraps.
    ///
    /// For a settled document or directory display, this reads the applied presentation directly
    /// (O(1), no filesystem walk) so the view state, scroll clamp, extent memo, and line-select
    /// math always agree even if files change on disk before a refresh. While loading or empty it
    /// falls back to the selected node's mode.
    pub(super) fn active_wrap(&self) -> bool {
        match &self.active_display {
            ActiveDisplay::Document(doc) => self.wrap_override.unwrap_or(doc.presentation().wrap()),
            ActiveDisplay::Directory { presentation, .. } => {
                self.wrap_override.unwrap_or(presentation.wrap())
            }
            ActiveDisplay::Loading { .. } | ActiveDisplay::EmptyTree(_) => self.effective_wrap(),
        }
    }

    fn active_wrap_with(&self, node: Option<&Node>) -> bool {
        match &self.active_display {
            ActiveDisplay::Document(doc) => self.wrap_override.unwrap_or(doc.presentation().wrap()),
            ActiveDisplay::Directory { presentation, .. } => {
                self.wrap_override.unwrap_or(presentation.wrap())
            }
            ActiveDisplay::Loading { .. } | ActiveDisplay::EmptyTree(_) => self.wrap_for(node),
        }
    }

    /// Whether the content pane wraps for `node`: the `w` override when set (`Some(true)` forces
    /// wrap on, `Some(false)` forces it off), else the per-mode default — prose (rendered markdown /
    /// plain text) wraps; diffs and code stay unwrapped so their columns align. Takes the node so
    /// the draw path needn't re-walk.
    fn wrap_for(&self, node: Option<&Node>) -> bool {
        let mode = match node {
            Some(n) if n.kind == NodeKind::File => Some(self.effective_mode(&n.path)),
            _ => None,
        };
        self.wrap_override
            .unwrap_or(mode == Some(ViewMode::RenderedMarkdown))
    }

    fn preview_presentation(&self, mode: ViewMode) -> PreviewPresentation {
        let wrap = self
            .wrap_override
            .unwrap_or(mode == ViewMode::RenderedMarkdown);
        let pad_left = matches!(
            mode,
            ViewMode::RenderedMarkdown | ViewMode::Diff | ViewMode::FullDiff
        );
        PreviewPresentation::new(mode, wrap, pad_left)
    }

    fn captured_branch(&self) -> BranchState {
        // Not the last name known: left and come back to, that branch would seem never to have been
        // left, and what was read in between would be filed under it.
        if !self.branch_known {
            return BranchState::Unknown;
        }
        self.current_branch
            .clone()
            .map(BranchState::Named)
            .unwrap_or(BranchState::Detached)
    }

    // ---- intent handling ---------------------------------------------------------------

    /// Apply one intent, returning the effects the run loop should act on.
    pub fn handle(&mut self, intent: Intent) -> Effects {
        // The action notice is transient: clear it at the top of each intent so a stale
        // failure message does not linger past the next action. Clearing a visible notice is
        // itself a screen change, so an intent that otherwise changes nothing (a scroll key at
        // an edge) still repaints to erase it.
        let had_notice = self.action_notice.take().is_some();
        let mut effects = self.handle_intent(intent);
        if had_notice {
            effects.redraw = true;
        }
        effects
    }

    fn handle_intent(&mut self, intent: Intent) -> Effects {
        // While the picker is open, Nav/Activate/Close drive the picker, not the tree;
        // every other intent is inert (a modal selection). (AC-5) Every other open modal,
        // including discard confirm, owns its keys outside `handle`, so a leaked intent is inert.
        match self.modal {
            Modal::Picker(_) => return self.handle_picker_intent(intent),
            Modal::Finder(_)
            | Modal::ProjectSearch(_)
            | Modal::Prompt(_)
            | Modal::Help(_)
            | Modal::LineSelect(_)
            | Modal::Annotations(_)
            | Modal::AnnotationEditor(_)
            | Modal::DiscardConfirm(_) => return Effects::noop(),
            Modal::None => {}
        }
        if target_for(self.focus, intent) == ActionTarget::Rejected {
            self.action_notice = Some("Unavailable from pinned preview".into());
            return Effects::redraw();
        }
        match intent {
            Intent::NavUp => self.navigate(-1),
            Intent::NavDown => self.navigate(1),
            // One screenful, measured from the focused pane's live height so it follows a resize.
            // navigate() already routes by focus and scroll_content() clamps to [0, max].
            Intent::PageUp => self.navigate(-self.page_step()),
            Intent::PageDown => self.navigate(self.page_step()),
            Intent::Expand => self.expand(),
            Intent::Collapse => self.collapse(),
            Intent::CloseAll => self.close_all(),
            Intent::Activate => self.activate(),
            Intent::OpenFullscreen => self.open_fullscreen(),
            Intent::ToggleIgnore => self.toggle_ignore(),
            Intent::ToggleHidden => self.toggle_hidden(),
            Intent::ToggleChangedOnly => self.toggle_changed_only(),
            Intent::ToggleStatusMode => self.toggle_status_mode(),
            Intent::ToggleBaseline => self.toggle_baseline(),
            Intent::CycleDiffRender => self.cycle_diff_render(),
            Intent::CycleView => self.cycle_view(),
            Intent::OpenInEditor => self.open_in_editor(),
            Intent::OpenWithApp => self.open_with_app(),
            Intent::RevealInFileManager => self.reveal_in_file_manager(),
            Intent::CopyRepoPath => self.copy_path(PathKind::Repo),
            Intent::CopyAbsPath => self.copy_path(PathKind::Absolute),
            Intent::AddAnnotation => self.add_annotation(),
            Intent::ShowAnnotations => self.show_annotations(),
            Intent::ToggleFocus => self.toggle_focus(),
            Intent::ShrinkTree => self.resize_split(-(SPLIT_STEP as i16)),
            Intent::GrowTree => self.resize_split(SPLIT_STEP as i16),
            Intent::ShrinkPreview => self.resize_preview_split(-(PREVIEW_SPLIT_STEP as i16)),
            Intent::GrowPreview => self.resize_preview_split(PREVIEW_SPLIT_STEP as i16),
            Intent::ToggleWrap => self.toggle_wrap(),
            Intent::ToggleZoom => self.toggle_zoom(),
            Intent::PinPreview => self.pin_active_preview(),
            Intent::Refresh => self.refresh(),
            Intent::DismissUpdate => self.dismiss_update(),
            Intent::SwitchWorktree => self.open_worktree_picker(),
            Intent::OpenFinder => self.open_finder(),
            Intent::OpenProjectSearch => self.open_project_search(),
            Intent::OpenGoToLine => self.open_go_to_line(),
            Intent::OpenSearch => self.open_search(),
            Intent::NextMatch => self.next_match(),
            Intent::PrevMatch => self.prev_match(),
            Intent::NextChanged => self.navigate_changed(true),
            Intent::PrevChanged => self.navigate_changed(false),
            Intent::TreeScrollLeft => self.scroll_tree_h_focus(-(HSCROLL_STEP as i32)),
            // `L` is focus-gated (ADR-0010): on tree focus it still scrolls (`scroll_tree_h_focus`,
            // AC-2); on content focus it enters line-select at the top visible line (AC-1). The
            // `is_empty()` inert branch below (AC-3) fires only once a render has completed with a
            // zero-line body. A render still in flight shows the non-empty "Rendering..."
            // placeholder, and no-file-selected/directory states show non-empty guidance text
            // (`clear_content`), so `L` enters line-select in both of those. `H` is untouched;
            // only `L` is overloaded.
            Intent::TreeScrollRight => match self.focus {
                Focus::Tree => self.scroll_tree_h_focus(HSCROLL_STEP as i32), // AC-2: unchanged
                Focus::Content => {
                    if self.active_lines().is_empty() {
                        Effects::noop() // AC-3: no rendered content → inert
                    } else {
                        self.enter_line_select_at_top(); // AC-1
                        Effects::redraw()
                    }
                }
                // Keep this inert if the focus policy changes. The pin has neither a tree row
                // nor a line-select action, so this key must never abort the viewer.
                Focus::Pinned => Effects::noop(),
            },
            Intent::ShowHelp => self.open_help(),
            Intent::Close => self.close_or_unzoom(),
        }
    }

    /// One screenful of movement, in rows: the drawn height of the pane [`navigate`](Self::navigate)
    /// will move, so each pane pages by its own viewport. The panes differ in height, and in the
    /// narrow (< 80 column) layout only the focused one is drawn at all — the content viewport
    /// stays `(0, 0)` for as long as the tree holds focus there, so paging by `content_height`
    /// would step the tree cursor a single row per press. Falls back to one row while the focused
    /// pane has no measured geometry (before the first layout pass), so a page key is never a no-op.
    fn page_step(&self) -> isize {
        let rows = match self.focus {
            Focus::Content => self.active_interaction.viewport_height,
            Focus::Pinned => self.pinned_viewport_height(),
            Focus::Tree => self.geom.tree_inner.map_or(0, |inner| inner.height),
        };
        (rows as isize).max(1)
    }

    /// Up/down navigation is focus-aware: it moves the tree cursor when the tree is focused
    /// (selecting a file, which re-renders the content), and scrolls the content pane when the
    /// content is focused (`Tab` switches focus). This reads each pane's natural keys without
    /// adding a separate scroll intent.
    fn navigate(&mut self, delta: isize) -> Effects {
        match self.focus {
            Focus::Content => scroll_effects(self.scroll_content(delta)),
            Focus::Pinned => scroll_effects(self.scroll_pinned(delta)),
            Focus::Tree => {
                self.tree.move_cursor(delta);
                self.dispatch_render(); // new selection → re-render (and reset the scroll)
                Effects::redraw()
            }
        }
    }

    /// Jump the tree cursor to the next / previous **changed file** (`]` / `[`), wrapping at the
    /// ends with a notice — the tree-level counterpart to `n`/`N` over search matches. Reviewing a
    /// branch is a walk over the changed files, and in a deep tree that walk costs a lot of `j`
    /// presses through directory rows; this makes it one key.
    ///
    /// The set walked is the one the tree is filtered by: the working-tree status while status
    /// mode (`d`) is on, else the baseline-aware changed-set that `c` and `b` drive. Focus-blind
    /// on purpose — it moves the *tree*, so it works while reading the content pane too. Inert
    /// without git (AC-26) or with nothing changed, which gets a notice rather than silence so the
    /// key never looks broken — as does a set whose every file the current filters hide, since the
    /// jump skips those rather than unfiltering the tree to reach them. Selecting re-renders, so
    /// the jump lands on the file's diff.
    fn navigate_changed(&mut self, forward: bool) -> Effects {
        if !self.is_git_repo {
            return Effects::noop(); // inert without git (AC-26)
        }
        // Borrowing two disjoint fields: `tree` mutably, the changed-set immutably.
        let set = if self.status_mode {
            &self.git_status
        } else {
            &self.changed
        };
        let Some(wrapped) = self.tree.select_changed(forward, set) else {
            self.action_notice = Some("No changed files".into());
            return Effects::redraw();
        };
        // No filter-mirror re-sync here, unlike the finder confirm and the launch open target:
        // `select_changed` expands ancestors but never relaxes a filter, so the mirrors cannot go
        // stale. A candidate the current filters hide is skipped instead of forced into view.
        if wrapped {
            self.action_notice = Some(if forward {
                "Changed files: wrapped to the first".into()
            } else {
                "Changed files: wrapped to the last".into()
            });
        }
        self.dispatch_render(); // new selection → re-render (and reset the scroll)
        Effects::redraw()
    }

    /// Re-sync the controller's filter mirrors (`changed_only`, `status_mode`, `hide_hidden`,
    /// `show_ignored`) from the tree after a [`TreeModel::reveal`], which relaxes a filter that
    /// would otherwise hide the revealed target. Without this a later `c` / `.` / `i` / `d` toggle
    /// would flip against a stale mirror and appear to do nothing.
    ///
    /// Status mode and baseline-aware changed-only share the tree's single `changed_only` flag, so
    /// a relaxed filter must clear both mirrors; while status mode is on it owns the flag, which
    /// leaves `changed_only` false. A relaxed status mode also hands the tree back the baseline
    /// changed-set, which `d` had swapped for working-tree status, so full-tree markers stay
    /// baseline-aware (the same restore as leaving `d` by key).
    pub(super) fn resync_filter_mirrors(&mut self) {
        if self.tree.changed_only() {
            self.changed_only = !self.status_mode;
        } else {
            if self.status_mode {
                self.tree.set_changed_only(false, &self.changed);
            }
            self.changed_only = false;
            self.status_mode = false;
        }
        self.hide_hidden = self.tree.hide_hidden();
        self.show_ignored = self.tree.show_ignored();
    }

    /// Scroll the content pane by `delta` rows, clamped to `[0, max]`.
    fn scroll_content(&mut self, delta: isize) -> bool {
        let before = self.active_interaction.vertical_scroll;
        self.scroll_vertical(
            delta,
            before,
            |this| this.max_content_scroll(),
            |this, next| this.active_interaction.vertical_scroll = next,
        )
    }

    fn scroll_pinned(&mut self, delta: isize) -> bool {
        if self.pinned_snapshot.is_none() {
            return false;
        }
        let before = self
            .pinned_interaction()
            .map(|state| state.vertical_scroll)
            .unwrap_or(0);
        self.scroll_vertical(
            delta,
            before,
            |this| this.max_pinned_scroll(),
            |this, next| {
                if let Some(interaction) = this.pinned_interaction_mut() {
                    interaction.vertical_scroll = next;
                }
            },
        )
    }

    fn scroll_vertical(
        &mut self,
        delta: isize,
        before: u16,
        max_of: impl FnOnce(&Self) -> u16,
        set: impl FnOnce(&mut Self, u16),
    ) -> bool {
        if delta == 0 || (delta < 0 && before == 0) {
            return false;
        }
        let max = max_of(self);
        let next = (before as isize + delta).clamp(0, max as isize) as u16;
        if next == before {
            return false;
        }
        set(self, next);
        true
    }

    fn pinned_viewport_height(&self) -> u16 {
        self.pinned_interaction()
            .map_or(0, |state| state.viewport_height)
    }

    /// The frozen preview's largest valid vertical offset, computed only from its own immutable
    /// document and independently measured viewport.
    fn max_pinned_scroll(&self) -> u16 {
        self.pinned_snapshot.as_ref().map_or(0, |pin| {
            max_scroll(&pin.interaction, &self.pinned_rows(pin))
        })
    }

    fn scroll_pinned_to_line(&mut self, line_1based: usize) {
        let Some(pin) = self.pinned_snapshot.as_ref() else {
            return;
        };
        let line = line_1based.clamp(1, pin.document.content().lines.len().max(1));
        let rows = self.pinned_rows(pin);
        let offset = rows.row_of(line - 1).min(u16::MAX as usize) as u16;
        let max = max_scroll(&pin.interaction, &rows);
        if let Some(interaction) = self.pinned_interaction_mut() {
            interaction.vertical_scroll = offset.min(max);
        }
    }

    /// The largest valid scroll offset: total rendered rows minus the viewport height.
    fn max_content_scroll(&self) -> u16 {
        max_scroll(&self.active_interaction, &self.active_rows())
    }

    /// Clamp the active interaction's two viewport offsets against the currently displayed lines.
    fn clamp_active_interaction(&mut self) {
        let wrap = self.active_wrap();
        let rows = self.active_rows_for(wrap);
        let text = self.active_display.text();
        clamp_offsets(&mut self.active_interaction, &rows, text, wrap);
    }

    /// The rows the active content is drawn on: one per source line, or as many as ratatui wraps
    /// each to. The scroll clamp, a jump to a line, the line-select marker and the mouse all map
    /// through this one layout, and the Presenter draws from it, so they always agree (AC-3/AC-4).
    fn active_rows(&self) -> RowMap {
        self.active_rows_for(self.active_wrap())
    }

    /// [`active_rows`](Self::active_rows) for a caller that already knows the wrap flag
    /// (`view_state`, which has just built the visible nodes), sparing it the extra tree walk.
    ///
    /// The wrapped layout is kept and reused while the content, its width and the line-select marks
    /// stay the same, so scrolling and drawing never re-wrap the file.
    fn active_rows_for(&self, wrap: bool) -> RowMap {
        let text = self.active_display.text();
        if !wrap {
            return RowMap::PerLine(text.text().lines.len());
        }
        self.wrapped_rows_at(self.active_interaction.viewport_width)
    }

    /// The rows that decide whether the content pane needs a scrollbar: those the text takes with
    /// the whole pane to itself. Counted at the width of the last frame instead, a scrollbar would
    /// decide on itself.
    fn rows_without_scrollbar(&self, wrap: bool) -> usize {
        let lines = self.active_display.text().text().lines.len();
        if !wrap || lines > LONG_FILE_LINES.max(self.content_pane.rows.into()) {
            return lines; // enough to tell, without wrapping all of them once more
        }
        // Lines that fill a wider pane take two rows each in this one, until they are laid out for it.
        // What they took there says more about how long the result will be.
        let full = self.full_text_width();
        let wider = self.laid_out_width.filter(|width| *width > full);
        self.wrapped_rows_at(wider.unwrap_or(full)).total()
    }

    fn wrapped_rows_at(&self, width: u16) -> RowMap {
        let text = self.active_display.text();
        let marked = self.marked_lines();
        let content = Arc::downgrade(&text.shared());
        let mut kept = self.active_wrap_index.borrow_mut();
        let kept = match kept.as_mut() {
            Some(kept) if Weak::ptr_eq(&kept.content, &content) => kept,
            _ => kept.insert(ActiveWrap {
                content,
                indexes: [None, None],
            }),
        };
        let fitting = |index: &&Arc<WrapIndex>| index.fits(width, marked);
        if let Some(index) = kept.indexes.iter().flatten().find(fitting) {
            return RowMap::Wrapped(Arc::clone(index));
        }
        self.extent_recomputes.set(self.extent_recomputes.get() + 1);
        let index = Arc::new(WrapIndex::new(&text.text().lines, width, marked));
        kept.indexes.swap(0, 1);
        kept.indexes[0] = Some(Arc::clone(&index));
        RowMap::Wrapped(index)
    }

    /// The 0-based display-row offset at which 1-based source `line` begins: `line - 1` without
    /// wrap, or the rows every earlier line wraps to.
    fn content_row_of_line(&self, line: usize) -> usize {
        self.active_rows().row_of(line.saturating_sub(1))
    }

    /// The inverse of [`content_row_of_line`]: the 1-based source line displayed at 0-based
    /// display-row offset `row`. Used to place the line-select marker at the top visible source line
    /// on entry and to map a mouse click's screen row back to a source line. Under wrap, a `row` past
    /// the end gives the last line.
    fn line_at_content_row(&self, row: usize) -> usize {
        match self.active_rows() {
            RowMap::PerLine(_) => row + 1,
            rows => (rows.locate(row).0 + 1).min(self.active_lines().len().max(1)),
        }
    }

    /// Scroll the content pane horizontally by `delta` columns, clamped to `[0, max]`.
    fn scroll_content_h(&mut self, delta: i32) -> Effects {
        let before = self.active_interaction.horizontal_scroll;
        let wrap = self.active_wrap();
        scroll_effects(self.scroll_horizontal(
            delta,
            before,
            wrap,
            |this| this.max_content_hscroll(),
            |this, next| this.active_interaction.horizontal_scroll = next,
        ))
    }

    fn scroll_pinned_h(&mut self, delta: i32) -> Effects {
        let Some(pin) = self.pinned_snapshot.as_ref() else {
            return Effects::noop();
        };
        let before = pin.interaction.horizontal_scroll;
        let wrap = pin.document.presentation().wrap();
        scroll_effects(self.scroll_horizontal(
            delta,
            before,
            wrap,
            |this| this.max_pinned_hscroll(),
            |this, next| {
                if let Some(interaction) = this.pinned_interaction_mut() {
                    interaction.horizontal_scroll = next;
                }
            },
        ))
    }

    fn scroll_horizontal(
        &mut self,
        delta: i32,
        before: u16,
        wrap: bool,
        max_of: impl FnOnce(&Self) -> u16,
        set: impl FnOnce(&mut Self, u16),
    ) -> bool {
        if delta == 0 || (delta < 0 && before == 0) || (wrap && before == 0) {
            return false;
        }
        let max = if wrap { 0 } else { max_of(self) } as i32;
        let next = (before as i32 + delta).clamp(0, max) as u16;
        if next == before {
            return false;
        }
        set(self, next);
        true
    }

    /// The frozen preview's largest valid horizontal offset. Wrapping and viewport width belong
    /// solely to the snapshot interaction state, so this cannot affect active horizontal scroll.
    fn max_pinned_hscroll(&self) -> u16 {
        self.pinned_snapshot.as_ref().map_or(0, |pin| {
            max_hscroll(
                &pin.interaction,
                pin.document.preview_text(),
                pin.document.presentation().wrap(),
            )
        })
    }

    /// The active content's largest valid horizontal offset.
    fn max_content_hscroll(&self) -> u16 {
        max_hscroll(
            &self.active_interaction,
            self.active_display.text(),
            self.active_wrap(),
        )
    }

    /// Right (→/l): expand the selected directory when the tree is focused, or scroll the
    /// content pane right when it is focused (so long unwrapped lines can be read).
    fn expand(&mut self) -> Effects {
        if self.focus == Focus::Content {
            return self.scroll_content_h(HSCROLL_STEP as i32);
        }
        if self.focus == Focus::Pinned {
            return self.scroll_pinned_h(HSCROLL_STEP as i32);
        }
        if let Some(node) = self.tree.selected()
            && node.kind == NodeKind::Dir
        {
            self.expand_selected(&node.path);
            return Effects::redraw();
        }
        Effects::noop()
    }

    /// Open the selected folder. If it is no longer one on disk, the selection falls back to
    /// another row instead, and the pane follows it.
    fn expand_selected(&mut self, path: &Path) {
        if self.tree.drop_vanished_selection() {
            self.dispatch_render();
        } else {
            self.tree.expand(path);
        }
    }

    /// Left (←/h): collapse the selected directory when the tree is focused, or scroll the
    /// content pane left when it is focused. In the normal tree, a file or already-collapsed
    /// directory instead walks to its nearest visible ancestor and collapses it. Changed-only and
    /// status trees keep their existing behavior because their directory rows are synthetic and
    /// always expanded.
    fn collapse(&mut self) -> Effects {
        if self.focus == Focus::Content {
            return self.scroll_content_h(-(HSCROLL_STEP as i32));
        }
        if self.focus == Focus::Pinned {
            return self.scroll_pinned_h(-(HSCROLL_STEP as i32));
        }
        let Some(node) = self.tree.selected() else {
            return Effects::noop();
        };
        // During an asynchronous re-root refresh, the fresh tree has not received its
        // changed-only filter yet. The controller's carried mode state is authoritative during
        // that interval, so c/d cannot briefly fall through to normal-tree walk-up behavior.
        if self.changed_only || self.status_mode {
            if node.kind == NodeKind::Dir {
                self.tree.collapse(&node.path);
                return Effects::redraw();
            }
            return Effects::noop();
        }
        if node.kind == NodeKind::Dir && node.expanded {
            self.tree.collapse(&node.path);
            return Effects::redraw();
        }

        let mut current = node.path.as_path();
        while let Some(parent) = current.parent() {
            if parent == self.root || !parent.starts_with(&self.root) {
                return Effects::noop();
            }
            if self.tree.select(parent) {
                self.tree.collapse(parent);
                self.dispatch_render();
                return Effects::redraw();
            }
            current = parent;
        }
        Effects::noop()
    }

    /// Close every open folder. Tree focus only, like `H`: from the content pane (zoomed or not)
    /// or the pinned preview it is inert, so `x` never swaps the file being read for its
    /// collapsed ancestor. Inert in changed-only and status mode, whose trees always show every
    /// folder open. Re-renders when the selection moves up to its top-level ancestor, like
    /// walking up with [`Self::collapse`].
    fn close_all(&mut self) -> Effects {
        if self.focus != Focus::Tree || self.changed_only || self.status_mode {
            return Effects::noop();
        }
        let before = self.tree.selected().map(|n| n.path);
        self.tree.collapse_all();
        if self.tree.selected().map(|n| n.path) != before {
            self.dispatch_render();
        }
        Effects::redraw()
    }

    /// Activate the selected node (Enter / double-click): a directory toggles expand/collapse;
    /// a file opens in **zoom mode** — the content pane fills the frame (focused), so the file
    /// is read full-screen. Read-only: opening in an external editor stays on `e`
    /// ([`Intent::OpenInEditor`]). The content was already rendered when the file was selected,
    /// so this only flips the layout/focus — no re-render is dispatched.
    fn activate(&mut self) -> Effects {
        let Some(node) = self.tree.selected() else {
            return Effects::noop();
        };
        match node.kind {
            NodeKind::Dir => {
                if node.expanded {
                    self.tree.collapse(&node.path);
                } else {
                    self.expand_selected(&node.path);
                }
                Effects::redraw()
            }
            NodeKind::File => {
                self.zoomed = true;
                self.focus = Focus::Content;
                Effects::redraw()
            }
        }
    }

    /// `Z` (Shift+`z`): a full-screen **toggle** for reading the selected file. When the pane is
    /// not already full-screen, open the selection the way [`activate`](Self::activate) does and —
    /// for a **file** — additionally zoom this pane in herdr so the file takes over the whole
    /// terminal, not just the plugin's split. When the pane IS full-screen, reverse it: un-zoom the
    /// pane and restore the two-column split, back to browsing.
    ///
    /// The toggle keys off [`host_zoomed`](Self::host_zoomed) — the viewer's own record of whether
    /// it opened the host zoom — so it works with **or without** a live herdr (with herdr absent the
    /// flag still flips and the in-plugin zoom toggles). Because it is owned state, every other exit
    /// path releases it too: `Esc`/`q` ([`close_or_unzoom`](Self::close_or_unzoom)), `z`
    /// ([`toggle_zoom`](Self::toggle_zoom)), and a re-root ([`re_root`](Self::re_root)) all call
    /// [`leave_host_zoom`](Self::leave_host_zoom), so the host pane never lingers zoomed after the
    /// viewer returns to the split. Read-only w.r.t. files/git (herdr layout only). A directory
    /// (only reachable when not full-screen) just expands/collapses. The file kind is read — and the
    /// tree borrow dropped — *before* `activate` so the borrow checker is satisfied.
    fn open_fullscreen(&mut self) -> Effects {
        if self.host_zoomed {
            // Full-screen is on (the viewer opened it) → a second `Z` returns to the split.
            self.leave_host_zoom();
            self.zoomed = false;
            self.focus = Focus::Tree;
            return Effects::redraw();
        }
        // Not full-screen → open the selection; a file additionally goes full-screen.
        let is_file = matches!(self.tree.selected().map(|n| n.kind), Some(NodeKind::File));
        let effects = self.activate();
        if is_file {
            self.host_zoom(true);
        }
        effects
    }

    /// Zoom this pane to full-screen (`on`) or restore it (`!on`) via
    /// `herdr pane zoom --current --on|--off`, and record the viewer's intent in
    /// [`host_zoomed`](Self::host_zoomed). `--current` resolves to the focused pane, always the
    /// viewer while it is processing a keystroke. The argv is entirely static — no pane id is
    /// interpolated — so there is no option-injection surface. Best-effort and read-only w.r.t.
    /// files/git (a herdr layout op): a missing or failing herdr is swallowed, and the flag still
    /// tracks intent so `Z` stays a toggle (and teardown still fires) even with no herdr present.
    fn host_zoom(&mut self, on: bool) {
        self.host_zoomed = on;
        let flag = if on { "--on" } else { "--off" };
        if let Some(herdr) = self.herdr.as_ref() {
            let _ = herdr.run(&["pane", "zoom", "--current", flag]);
        } else if let Some(rex) = self.rex.as_ref() {
            let _ = rex.run(&["zoom", flag]);
        }
    }

    /// Release the viewer's own host pane zoom if it holds one — the single teardown hook called
    /// from every path that leaves full-screen (a second `Z`, `Esc`/`q`, `z`, a re-root, quit), so
    /// the host pane never stays zoomed after the viewer has returned to (or left) the split. A
    /// no-op when the viewer did not zoom the pane, so an ordinary `Esc`/`z`/`W` never spawns a
    /// stray `pane zoom` call.
    /// Release host pane zoom if currently zoomed. Called on explicit transitions and on
    /// terminal-loop teardown so an I/O error never strands the host pane zoomed.
    pub fn leave_host_zoom(&mut self) {
        if self.host_zoomed {
            self.host_zoom(false);
        }
    }

    fn toggle_ignore(&mut self) -> Effects {
        self.show_ignored = !self.show_ignored;
        self.tree.set_show_ignored(self.show_ignored);
        // Revealing/hiding ignored entries can shift which node the cursor lands on, so the
        // content pane must re-render for the (possibly) new selection — otherwise it shows a
        // file that is no longer highlighted.
        self.dispatch_render();
        Effects::redraw()
    }

    fn toggle_hidden(&mut self) -> Effects {
        self.hide_hidden = !self.hide_hidden;
        self.tree.set_hide_hidden(self.hide_hidden);
        // Hiding/revealing dotfiles can shift which node the cursor lands on, so re-render the
        // content pane for the (possibly) new selection — mirrors toggle_ignore.
        self.dispatch_render();
        Effects::redraw()
    }

    fn toggle_changed_only(&mut self) -> Effects {
        if !self.is_git_repo {
            return Effects::noop(); // inert without git (AC-26)
        }
        // Mutually exclusive with status mode (`d`): entering baseline-aware `c` leaves `d`.
        if !self.changed_only && self.status_mode {
            self.status_mode = false;
        }
        self.changed_only = !self.changed_only;
        self.tree.set_changed_only(self.changed_only, &self.changed);
        self.dispatch_render();
        Effects::redraw()
    }

    /// Toggle sticky git-status mode (`d`): filter the tree to current working-tree status
    /// and force working-tree diffs. Mutually exclusive with baseline-aware `c`.
    fn toggle_status_mode(&mut self) -> Effects {
        // Entering status mode needs a repo (AC-26). Leaving it must stay possible even after a
        // re-root into a non-git directory, otherwise a carried-on `status_mode` can leave the
        // user stuck on an empty filtered tree with no way to turn `d` off.
        if !self.is_git_repo && !self.status_mode {
            return Effects::noop();
        }
        if self.status_mode {
            self.status_mode = false;
            // Leaving status mode: if `c` is not on, restore the full tree.
            if !self.changed_only {
                self.tree.set_changed_only(false, &self.changed);
            }
        } else {
            // Entering status mode turns off baseline-aware changed-only.
            self.changed_only = false;
            self.status_mode = true;
            self.tree.set_changed_only(true, &self.git_status);
        }
        self.dispatch_render();
        Effects::redraw()
    }

    fn toggle_baseline(&mut self) -> Effects {
        if !self.is_git_repo {
            return Effects::noop(); // inert without git (AC-26)
        }
        self.baseline = match self.baseline {
            Baseline::Head => Baseline::Base,
            Baseline::Base => Baseline::Head,
        };
        if self.status_refresh_pending() {
            // The new root's first status is still on its way, taken against the old baseline. It
            // carries the working-tree status too, which nothing else would supply, so replace the
            // whole of it here (this drops the pending fetch).
            self.refresh_git_state();
        } else {
            // Recompute the changed-set against the new baseline (AC-16) and keep the changed-only
            // filter consistent with it.
            self.set_changed(self.git.changed_set(self.baseline));
        }
        self.dispatch_render(); // a diff is relative to the baseline, so it must re-render
        Effects::redraw()
    }

    /// Cycle the Diff/FullDiff renderer (`delta` unified → side-by-side → raw git diff).
    /// The key is inert outside a diff view so it cannot reset unrelated content scroll/search.
    fn cycle_diff_render(&mut self) -> Effects {
        let Some(node) = self.tree.selected() else {
            return Effects::noop();
        };
        if node.kind != NodeKind::File {
            return Effects::noop();
        }
        let mode = self.effective_mode(&node.path);
        if !matches!(mode, ViewMode::Diff | ViewMode::FullDiff) {
            return Effects::noop();
        }
        self.diff_render_mode = self.diff_render_mode.next();
        self.set_flash(self.diff_render_mode.label());
        self.dispatch_render();
        Effects::redraw()
    }

    fn cycle_view(&mut self) -> Effects {
        let Some(node) = self.tree.selected() else {
            return Effects::noop();
        };
        if node.kind != NodeKind::File {
            return Effects::noop();
        }
        let modes = applicable_modes(&self.descriptor(&node.path), self.changed_file_view);
        let current = self.effective_mode(&node.path);
        let idx = modes.iter().position(|m| *m == current).unwrap_or(0);
        let next = modes[(idx + 1) % modes.len()];
        self.overrides.insert(node.path.clone(), next);
        self.dispatch_render();
        Effects::redraw()
    }

    /// Open the selected entry with the OS default app (`O`).
    fn open_with_app(&mut self) -> Effects {
        self.hand_off_to_opener(false)
    }

    /// Reveal the selected entry in the OS file manager (`R`).
    fn reveal_in_file_manager(&mut self) -> Effects {
        self.hand_off_to_opener(true)
    }

    /// The selected entry, checked against the disk before its path leaves the viewer (`e`, `O`,
    /// `R`): a cached row can outlive its file, and once a folder above it became a symlink its path
    /// opens a file outside the root (AC-N5). `Err` holds the effects when there is nothing to hand
    /// off. The row the selection falls back to is not opened instead; the user did not pick it.
    fn hand_off_target(&mut self) -> Result<Node, Effects> {
        let Some(node) = self.tree.selected() else {
            return Err(Effects::noop());
        };
        let problem = if self.tree.drop_vanished_selection() {
            self.dispatch_render();
            "is no longer in the tree"
        } else if self.tree.is_behind_symlink(&node.path) {
            "is behind a symlinked folder"
        } else {
            return Ok(node);
        };
        let shown = self.rel(&node.path).unwrap_or(node.path);
        let shown = crate::text_layout::sanitize_control(&shown.to_string_lossy());
        self.action_notice = Some(format!("{shown} {problem}"));
        Err(Effects::redraw())
    }

    /// Hand the selected entry off to the OS opener (open-with-default-app or reveal-in-file-
    /// manager). Read-only: resolves the tree selection (file OR directory, focus-independent) and
    /// launches an external process via the injected opener — never reads or writes the file
    /// (AC-1/2/3/4/12). Non-blocking: a successful hand-off does NOT take over the terminal (no
    /// `clear`), unlike the editor path (AC-6). A missing selection or absent opener is an inert
    /// no-op (AC-5).
    fn hand_off_to_opener(&mut self, reveal: bool) -> Effects {
        let path = match self.hand_off_target() {
            Ok(node) => node.path,
            Err(effects) => return effects, // AC-5: nothing selected, or it is gone
        };
        let Some(opener) = self.opener.as_mut() else {
            return Effects::noop(); // no opener injected (defensive; production always injects one)
        };
        let outcome = if reveal {
            opener.reveal(&path)
        } else {
            opener.open(&path)
        };
        match outcome {
            crate::opener::OpenerOutcome::Launched => Effects::redraw(), // AC-6: no `clear`
            crate::opener::OpenerOutcome::NotLaunched(reason) => {
                self.action_notice = Some(if reveal {
                    format!("Could not reveal in file manager: {reason}")
                } else {
                    format!("Could not open with default app: {reason}")
                });
                Effects::redraw()
            }
            crate::opener::OpenerOutcome::NonZeroExit(detail) => {
                self.action_notice = Some(if reveal {
                    format!("File manager exited with {detail}")
                } else {
                    format!("Opener exited with {detail}")
                });
                Effects::redraw()
            }
        }
    }

    fn open_in_editor(&mut self) -> Effects {
        let node = match self.hand_off_target() {
            Ok(node) => node,
            Err(effects) => return effects,
        };
        if node.kind != NodeKind::File {
            return Effects::noop();
        }
        match self.editor.open(&node.path) {
            EditorOutcome::TookOver => {
                // The editor took the terminal and may have changed the file: re-query git so
                // status markers and the changed-set reflect the edit, re-render the pane, and
                // force a full repaint (the external program drew over the screen).
                self.refresh_git(GitRefresh::Fresh);
                Effects {
                    redraw: true,
                    clear: true,
                    ..Default::default()
                }
            }
            EditorOutcome::NoTakeover => Effects::redraw(), // hand-off without a terminal takeover
            EditorOutcome::NotLaunched(reason) => {
                // The editor never ran: report the launch failure. The hand-off may
                // have suspended the terminal before failing, so force a full repaint to
                // recover from any partial screen state.
                self.action_notice = Some(format!("Could not open editor: {reason}"));
                Effects {
                    redraw: true,
                    clear: true,
                    ..Default::default()
                }
            }
            EditorOutcome::NonZeroExit(detail) => {
                // The editor DID run and exited non-zero: the terminal was handed
                // over, so the file may have changed and a full repaint is still needed — but
                // this is not a launch failure, so the notice says so (and stays silent-free
                // for callers that treat a non-zero exit as benign by returning TookOver).
                self.action_notice = Some(format!("Editor exited with {detail}"));
                self.refresh_git(GitRefresh::Fresh);
                Effects {
                    redraw: true,
                    clear: true,
                    ..Default::default()
                }
            }
        }
    }

    /// Copy the selected node's path to the clipboard (`y` repo-relative, `Y` absolute), or the
    /// captured origin of a focused pinned preview. Works for files and directories alike —
    /// copying a path mutates nothing (AC-N3). The outcome is surfaced as a transient notice
    /// ("Copied …" / a clipboard-failure message). Inert when nothing is selected. The
    /// repo-relative form falls back to the absolute path for a node outside the tree root (there
    /// is no relative form to give), which in practice cannot happen since every node is under
    /// the root.
    fn copy_path(&mut self, kind: PathKind) -> Effects {
        let raw = if self.focus == Focus::Pinned {
            let Some(origin) = self.pinned_document().map(PreviewDocument::origin) else {
                return Effects::noop();
            };
            match kind {
                PathKind::Absolute => origin.absolute_path().to_string_lossy().into_owned(),
                PathKind::Repo => origin.root_relative_path().to_string_lossy().into_owned(),
            }
        } else {
            let Some(node) = self.tree.selected() else {
                return Effects::noop();
            };
            match kind {
                PathKind::Absolute => node.path.to_string_lossy().into_owned(),
                PathKind::Repo => self
                    .rel(&node.path)
                    .unwrap_or_else(|| node.path.clone())
                    .to_string_lossy()
                    .into_owned(),
            }
        };
        // A filename is untrusted — an attacker can craft one in a browsed repo, and a path may
        // legally contain control bytes: ESC/BEL (a terminal escape, e.g. a forged OSC 52) or a
        // newline that would paste-inject into a shell. Strip them before the path reaches the
        // clipboard *or* the notice — the same AC-27 neutralizer the Presenter applies to every
        // filesystem-derived string it displays. (The OSC 52 payload is base64-encoded only for
        // transport; the terminal decodes it back to this exact string onto the clipboard, so the
        // encoding alone does not make a control-bearing path safe to paste.)
        let text = crate::text_layout::sanitize_control(&raw);
        self.action_notice = Some(match self.clipboard.copy(&text) {
            Ok(()) => format!("Copied {text}"),
            Err(e) => format!("Could not copy path: {e}"),
        });
        Effects::redraw()
    }

    fn toggle_focus(&mut self) -> Effects {
        // While zoomed the tree is hidden, so there is nothing to switch focus to: keep focus
        // pinned to the content pane (entering zoom set it there). Without this guard, Tab would
        // move focus to the invisible tree and route j/k to its cursor — silently re-rendering a
        // different file behind the full-screen content.
        if self.zoomed && self.pinned_snapshot.is_none() {
            return Effects::noop();
        }
        // A held pin may be omitted at the current width. Only a drawn pinned viewport belongs in
        // the focus cycle, so Tab cannot strand input on an invisible region (AC-17).
        let pinned_visible = self
            .pinned_snapshot
            .as_ref()
            .is_some_and(|_| self.pinned_viewport_height() > 0);
        self.focus = next_focus(self.focus, pinned_visible, self.zoomed);
        Effects::redraw()
    }

    /// Toggle zoom: hide the tree so the content pane fills the frame, and back. Entering zoom
    /// moves focus to the content pane so up/down keys scroll the now-full-screen file; leaving
    /// it returns focus to the tree (back to picking files). Pure layout state — the selection
    /// and rendered content are unchanged, so no re-render is dispatched.
    fn toggle_zoom(&mut self) -> Effects {
        self.zoomed = !self.zoomed;
        if self.zoomed {
            self.focus = if self.focus == Focus::Pinned && self.pinned_snapshot.is_some() {
                Focus::Pinned
            } else {
                Focus::Content
            };
        } else {
            self.focus = Focus::Tree;
            // `z` fully exits full-screen: if the viewer had host-zoomed the pane (via `Z`), release
            // it too, so the two-column split never reappears inside a still-full-screen host pane.
            self.leave_host_zoom();
        }
        Effects::redraw()
    }

    /// The close key (`q`/`Esc`): layered dismissal in order — clear a committed search first,
    /// then un-zoom if zoomed, then quit. So from a committed search the sequence is:
    /// Esc → clears the search; Esc again → un-zooms (if zoomed) or quits. (AC-20, owner UX.)
    fn close_or_unzoom(&mut self) -> Effects {
        // Esc drops an ambient selection first — the outermost layer of the Esc stack, ahead of
        // search / unzoom / quit. (A collapsed selection held mid-press is swallowed too; harmless.)
        if self.active_interaction.selection.take().is_some() {
            return Effects::redraw();
        }
        // Same layer: dismiss a launch open-range flash without quitting.
        if self.open_range_flash.take().is_some() {
            return Effects::redraw();
        }
        // A committed search (prompt closed, highlights persisting) is dismissed first — Esc/q
        // "come out of the search" before they unzoom or close (layered like unzoom). (owner UX)
        if !self.prompt_open() && self.clear_visible_search() {
            return Effects::redraw();
        }
        if self.zoomed {
            self.zoomed = false;
            self.focus = Focus::Tree;
            // Returning to the split also releases the viewer's own host pane zoom (no-op if `Z`
            // was never used), so `Esc`/`q` never leaves the host pane full-screen behind a split.
            self.leave_host_zoom();
            return Effects::redraw();
        }
        // Annotations are session-only, so quitting destroys them. Confirm first rather than lose
        // work to a stray `q`. The outermost layer, after search/unzoom have had their turn.
        // Opt out with `confirm_discard = false`.
        if self.confirm_discard && !self.annotations.is_empty() {
            self.modal = Modal::DiscardConfirm(DiscardAction::Quit);
            return Effects::redraw();
        }
        // Quitting: release any host pane zoom the viewer opened so it does not outlive the viewer.
        self.leave_host_zoom();
        Effects {
            quit: true,
            ..Default::default()
        }
    }

    fn clear_focused_search(&mut self) -> bool {
        match self.focus_preview_target() {
            PreviewTarget::Active => self.active_interaction.search.take().is_some(),
            PreviewTarget::Pinned => self
                .pinned_interaction_mut()
                .and_then(|interaction| interaction.search.take())
                .is_some(),
        }
    }

    /// The close layer's search dismissal: the focused preview's search first, then the *other*
    /// preview's — but only while that pane is on screen. Esc/q must never quit past highlights
    /// the user can still see, while a hidden pane's stale search must not demand an extra
    /// keypress that visibly changes nothing. "On screen" is the zero-viewport hidden-pane
    /// convention both previews maintain.
    fn clear_visible_search(&mut self) -> bool {
        if self.clear_focused_search() {
            return true;
        }
        match self.focus_preview_target() {
            PreviewTarget::Active => self
                .pinned_snapshot
                .as_mut()
                .filter(|pin| pin.interaction.viewport_width > 0)
                .and_then(|pin| pin.interaction.search.take())
                .is_some(),
            PreviewTarget::Pinned => {
                self.active_interaction.viewport_width > 0
                    && self.active_interaction.search.take().is_some()
            }
        }
    }

    /// Quit, releasing any host pane zoom the viewer opened so it does not outlive the viewer.
    fn quit_now(&mut self) -> Effects {
        self.modal = Modal::None;
        self.leave_host_zoom();
        Effects {
            quit: true,
            ..Default::default()
        }
    }

    /// Whether the discard confirm is the open modal. Drives the Presenter and the app's key
    /// routing.
    pub fn discard_confirm_open(&self) -> bool {
        matches!(self.modal, Modal::DiscardConfirm(_))
    }

    /// Carry out a confirmed [`DiscardAction`], discarding the annotations with it.
    fn proceed_with(&mut self, action: DiscardAction) -> Effects {
        match action {
            DiscardAction::Quit => self.quit_now(),
            DiscardAction::SwitchRoot(resolved) => {
                // The confirm held this target across arbitrary user think-time, and `apply_re_root`
                // validates nothing, so re-check what `re_root` checked before committing. Without
                // this, a worktree removed while the dialog was open would clear the annotations AND
                // re-root the viewer to a dead path: AC-16 says a failed switch leaves every piece of
                // state intact, and losing the notes to a switch that itself failed is precisely the
                // loss this confirm exists to prevent.
                self.modal = Modal::None;
                if !resolved.root.is_dir() {
                    self.action_notice = Some(format!(
                        "cannot switch worktree: {} is not an accessible directory",
                        resolved.root.display()
                    ));
                    return Effects::redraw();
                }
                // The current root can also have MOVED under us, making this a no-op switch (AC-11).
                let target_canon = resolved
                    .root
                    .canonicalize()
                    .unwrap_or_else(|_| resolved.root.clone());
                let current_canon = self
                    .root
                    .canonicalize()
                    .unwrap_or_else(|_| self.root.clone());
                if target_canon == current_canon {
                    return Effects::redraw();
                }
                // `apply_re_root` resets the modal and clears the store itself.
                self.apply_re_root(*resolved);
                Effects::redraw()
            }
        }
    }

    /// Route the discard confirm's fixed keys: `y` copies the annotations then proceeds, the
    /// action's own proceed key (`q` to quit, `Enter` to switch) discards them and proceeds, and
    /// `Esc` cancels back to the viewer. Every other key is an inert no-op the modal still owns, so
    /// nothing leaks to a global action.
    ///
    /// `y` only proceeds when the copy actually succeeded: proceeding on a failed clipboard write
    /// would destroy the annotations at the exact moment the viewer promised to save them, so a
    /// failure holds the dialog open with the error showing.
    pub fn handle_discard_confirm_key(&mut self, key: KeyEvent) -> Effects {
        if key.modifiers.difference(KeyModifiers::SHIFT) != KeyModifiers::NONE {
            return Effects::noop();
        }
        let Modal::DiscardConfirm(action) = &self.modal else {
            return Effects::noop();
        };
        let action = action.clone();
        if key.code == action.proceed_key() {
            return self.proceed_with(action);
        }
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                if self.copy_annotations_to_clipboard() {
                    self.proceed_with(action)
                } else {
                    Effects::redraw()
                }
            }
            KeyCode::Esc => {
                self.modal = Modal::None;
                Effects::redraw()
            }
            _ => Effects::noop(),
        }
    }

    /// Move the tree/content divider by `delta` percentage points, clamped so neither column
    /// can collapse. Pure layout state — no re-render is needed (the content is unchanged).
    fn resize_split(&mut self, delta: i16) -> Effects {
        self.engage_manual_split();
        let next =
            (self.split_pct as i16 + delta).clamp(self.split_floor_pct() as i16, SPLIT_MAX as i16);
        self.split_pct = next as u16;
        Effects::redraw()
    }

    /// Move only the divider between the frozen and active previews. A missing or currently
    /// undrawn pin leaves every session field unchanged, including the retained ratio, so resizing
    /// cannot change a divider the user cannot see (AC-22).
    fn resize_preview_split(&mut self, delta: i16) -> Effects {
        if self.pinned_snapshot.is_none() || self.pinned_viewport_height() == 0 {
            return Effects::noop();
        }
        self.preview_split_pct = (self.preview_split_pct as i16 + delta)
            .clamp(PREVIEW_SPLIT_MIN as i16, PREVIEW_SPLIT_MAX as i16)
            as u16;
        Effects::redraw()
    }

    /// First-manual-resize seam: mark the split user-controlled (which lifts the `tree_max_cols`
    /// cap) and, so the tree doesn't jump on that first keypress/drag, seed `split_pct` from the
    /// width the tree is *currently displayed* at (which may be capped below `split_pct`%). A no-op
    /// after the first call, and when no frame has been drawn yet (no geometry to read).
    fn engage_manual_split(&mut self) {
        if self.split_manual {
            return;
        }
        // Convert the displayed tree column to a percentage of the drawn body width, so the resize
        // continues from what's on screen rather than snapping to the uncapped `split_pct`%.
        // `tree_inner` is the tree's TEXT rect: reconstruct the outer column as interior + its two
        // block borders + the 2-cell scrollbar gutter the Presenter reserves when a tree vbar is drawn.
        if let Some(tree) = self.geom.tree_inner
            && self.geom.area_width > 0
        {
            let gutter = if self.geom.tree_vbar.is_some() { 2 } else { 0 };
            let tree_outer = tree.width.saturating_add(2).saturating_add(gutter);
            let pct = (tree_outer as u32 * 100 / self.geom.area_width as u32) as u16;
            self.split_pct = pct.clamp(self.split_floor_pct(), SPLIT_MAX);
        }
        self.split_manual = true;
    }

    /// The lowest split percentage an interactive resize may reach on the current frame: the
    /// pane-aware "≥ [`MIN_TREE_MAX_COLS`](crate::config::MIN_TREE_MAX_COLS) columns" floor, so a hand
    /// resize can pull the tree as narrow as the cap allows on any pane width (a fixed percentage
    /// floor would be far more than the cap's minimum on a very wide pane). Falls back to
    /// [`SPLIT_DRAG_MIN`] before the first frame is drawn (no geometry width yet).
    fn split_floor_pct(&self) -> u16 {
        if self.geom.area_width > 0 {
            crate::presenter::min_tree_split_pct(self.geom.area_width)
        } else {
            SPLIT_DRAG_MIN
        }
    }

    /// Flip the content-wrap state (the `w` key): force it to the opposite of what the current
    /// selection shows now, so a single press always visibly toggles. The override is a session
    /// preference applied uniformly — `Some(true)` wraps everywhere, `Some(false)` unwraps
    /// everywhere — so switching files doesn't spring a surprise wrap on the next one.
    ///
    /// For code/diffs this is pure layout (the delegate output is unchanged, only how the Presenter
    /// lays it out). For rendered markdown the wrap state changes glow's `-w` (fit-to-pane vs.
    /// natural width for horizontal scroll), so the content itself is re-rendered — preserving
    /// scroll and search, like a resize reflow. The scroll clamp recomputes from the new layout.
    fn toggle_wrap(&mut self) -> Effects {
        let wrap = !self.active_wrap();
        self.wrap_override = Some(wrap);
        if let Some(current) = self.active_display.document() {
            let presentation = PreviewPresentation::new(
                current.presentation().view_mode(),
                wrap,
                current.presentation().pad_left(),
            );
            self.active_display
                .replace_document_presentation(presentation);
        }
        self.clamp_active_interaction();
        // Markdown must re-render at the new wrap width (fit vs. natural); a no-op for other modes,
        // which only need the re-clamp above.
        self.rerender_after_wrap_toggle();
        Effects::redraw()
    }

    /// Whether the content pane wraps the current selection (the `w` override or the per-mode
    /// default). Off the per-frame path — the scroll-clamp helpers call it on a keypress —
    /// so resolving the selected node via `tree.selected()` here is fine.
    fn effective_wrap(&self) -> bool {
        self.wrap_for(self.tree.selected().as_ref())
    }

    /// `r` — explicitly re-read git state and re-render the current selection, so the viewer
    /// picks up changes made outside it (a merge, pull, or commit in another pane). A full
    /// refresh: it re-renders the content (resetting its scroll), since the user asked for it.
    fn refresh(&mut self) -> Effects {
        self.refresh_git(GitRefresh::Fresh);
        Effects::redraw()
    }

    /// Hide the visible remote-notice line for this session (`u`) and remember its spotlight.
    /// The snapshot and refresh cache stay unchanged, so What's New and release notices survive.
    fn dismiss_update(&mut self) -> Effects {
        if self.remote_notice_status().is_none() {
            return Effects::noop();
        }

        self.update_dismissed = true;
        // Persist only a spotlight the row actually showed: re-saving one already filtered out
        // would overwrite a newer dismissal another viewer recorded in the shared file.
        let already_hidden = self
            .dismissed_spotlight
            .as_ref()
            .is_some_and(|dismissed| dismissed.matches(&self.notice_snapshot.spotlight));
        if !already_hidden
            && let Some(dismissed) = update::dismissal::DismissedSpotlight::from_spotlight(
                &self.notice_snapshot.spotlight,
            )
        {
            if let Some(store) = &self.spotlight_dismissal_store {
                store.save(&dismissed);
            }
            self.dismissed_spotlight = Some(dismissed);
        }
        Effects::redraw()
    }

    /// The remote-notice status text to display, or `None` when there is no visible notice or the
    /// session dismissed it. Labels come from the controller's already-resolved bindings, never
    /// from raw config or a per-frame resolver.
    fn remote_notice_status(&self) -> Option<String> {
        let details_key = self.bindings.status_hint_label(Intent::ShowHelp);
        let dismiss_key = self.bindings.status_hint_label(Intent::DismissUpdate);
        update::status::format_status(
            &self.notice_snapshot,
            self.update_dismissed,
            self.dismissed_spotlight.as_ref(),
            details_key.as_deref(),
            dismiss_key.as_deref(),
        )
    }

    /// Whether the go-to-file finder overlay is currently open.
    pub fn finder_open(&self) -> bool {
        self.modal.finder().is_some()
    }

    /// Whether the open finder is still indexing or matching its current query.
    pub fn finder_busy(&self) -> bool {
        self.modal.finder().is_some_and(FinderState::busy)
    }

    /// Whether the display is the latest render, with none on its way.
    fn settled(&self) -> bool {
        self.applied_seq == self.latest_seq
    }

    /// Whether a worker owes a result that will change the screen, so the run loop should check for
    /// it soon. Every term must clear when its result lands or stops mattering, or the loop never
    /// goes back to its idle interval. `latest_seq != applied_seq` would not do: selecting a folder
    /// takes a sequence number without sending a job.
    pub fn awaiting_worker(&self) -> bool {
        self.finder_busy()
            || self
                .modal
                .project_search()
                .is_some_and(ProjectSearchState::searching)
            || self.active_display.is_loading()
            || self.reflow_seq == Some(self.latest_seq)
            || self.status_refresh_pending()
    }

    /// Whether the help overlay is currently open.
    pub fn help_open(&self) -> bool {
        self.modal.help().is_some()
    }

    /// The mode of the currently-open bottom-prompt, or `None` when no prompt is open.
    /// Exposed for tests that need to assert which prompt variant was opened.
    pub fn prompt_mode(&self) -> Option<PromptMode> {
        self.modal.prompt().map(|p| p.mode)
    }

    /// The pending auto-switch go-to-line target (1-based source line), or `None`. Set when `:`
    /// confirms in a transformed view (the jump waits for the source-mapped re-render); cleared by
    /// `poll` once that render lands and the jump applies (AC-7). Exposed for tests.
    pub fn pending_goto_line(&self) -> Option<usize> {
        self.pending_goto.map(|(_, line)| line)
    }

    /// Whether a deferred line-select entry is queued against an in-flight source render (AC-15):
    /// set when `L` enters on a transformed / still-rendering view (the marker waits for the
    /// source-mapped re-render), cleared by `poll` once that render lands and the marker is placed,
    /// or superseded by any newer render dispatch. Exposed for tests.
    pub fn line_select_pending(&self) -> bool {
        self.pending_line_select.is_some()
    }

    /// The current go-to-line prompt buffer, or `""` when no prompt is open. Exposed for tests
    /// (AC-2). Mirrors `finder_query()`.
    pub fn prompt_query(&self) -> &str {
        self.modal.prompt().map(|p| p.input.query()).unwrap_or("")
    }

    /// Route a key event while a bottom-prompt modal is open. The run loop calls this
    /// instead of the normal key→intent map while `prompt_open()`. Dispatches by the prompt's
    /// mode. (AC-2…AC-6)
    pub fn handle_prompt_key(&mut self, key: KeyEvent) -> Effects {
        // `PromptMode` is `Copy`; read it and drop the borrow before the per-mode handler runs.
        let Some(mode) = self.modal.prompt().map(|p| p.mode) else {
            return Effects::noop();
        };
        match mode {
            PromptMode::GoToLine => self.go_to_line_key(key),
            // Search key handling: incremental — every printable char or Backspace re-runs the
            // match query and refreshes the highlight overlay (AC-14); Enter commits, Esc cancels.
            PromptMode::Search => self.search_prompt_key(key),
        }
    }

    /// The live incremental-search state, or `None` when no search is active (no Search prompt
    /// has been typed into yet, or the prompt was closed and state cleared). Exposed for tests.
    pub fn search(&self) -> Option<&SearchState> {
        self.active_interaction.search.as_ref()
    }

    /// The full candidate list loaded when the finder was opened, or an empty slice when
    /// the finder is closed. Exposed for tests.
    pub fn finder_candidates(&self) -> &[String] {
        self.modal.finder().map(|f| f.candidates()).unwrap_or(&[])
    }

    /// The current finder query string, or `""` when the finder is closed or the query is
    /// empty. Exposed for tests.
    pub fn finder_query(&self) -> &str {
        self.modal.finder().map(|f| f.query()).unwrap_or("")
    }

    /// The current ranked match indices (into `finder_candidates()`), or `&[]` when the finder
    /// is closed or the query is empty. Exposed for tests and the Presenter.
    pub fn finder_matches(&self) -> &[usize] {
        self.modal.finder().map(|f| f.matches()).unwrap_or(&[])
    }

    /// The cursor position within the match list, or `0` when the finder is closed or the
    /// list is empty. Exposed for tests and the confirm path.
    pub fn finder_cursor(&self) -> usize {
        self.modal.finder().map(|f| f.cursor()).unwrap_or(0)
    }

    /// The horizontal scroll offset for the result rows, or `0` when the finder is closed.
    /// Exposed for tests that verify Left/Right keys and horizontal wheel move hscroll.
    pub fn finder_hscroll(&self) -> u16 {
        self.modal.finder().map(|f| f.hscroll()).unwrap_or(0)
    }

    // ---- content coordination ----------------------------------------------------------

    /// All of the pane's width, for a `mode` render: 0 before the first draw has measured the pane.
    /// `None` when the result does not depend on it.
    fn pane_width(&self, mode: ViewMode) -> Option<u16> {
        let pad_left = self.preview_presentation(mode).pad_left();
        self.depends_on_width(mode)
            .then(|| self.content_pane.full_width(pad_left))
    }

    /// The pane a `mode` render finds its width for. `None` when the width does not matter to it, or
    /// only the text area was measured.
    fn pane_fit(&self, mode: ViewMode) -> Option<PaneFit> {
        let full = self.pane_width(mode).filter(|_| self.content_pane.framed)?;
        let beside_bar = full.checked_sub(crate::presenter::SCROLLBAR_COLUMNS);
        Some(PaneFit {
            full,
            beside_bar: beside_bar.filter(|width| *width > 0)?,
            height: self.rows_for_a_file(),
        })
    }

    /// The width to render the displayed file for again: beside a scrollbar when it needs one now, as
    /// its next version mostly still will.
    fn reflow_width(&self, mode: ViewMode) -> Option<u16> {
        let scrollbar = self.full_text_width() - self.text_width();
        self.pane_width(mode)
            .map(|full| full.saturating_sub(scrollbar))
    }

    /// Whether a `mode` render is laid out to the pane's width: rendered markdown when fit-to-pane
    /// (glow lays tables out to it), or a Diff/FullDiff view whose `delta` mode isn't `Raw` (`Raw` is
    /// a plain passthrough).
    fn depends_on_width(&self, mode: ViewMode) -> bool {
        match mode {
            // `mode` is the job's own: looking it up from the tree would rebuild every row of it.
            ViewMode::RenderedMarkdown => self.wrap_override.unwrap_or(true),
            ViewMode::Diff | ViewMode::FullDiff => self.diff_render_mode != DiffRenderMode::Raw,
            ViewMode::SyntaxContent => false,
        }
    }

    /// `w` wrap toggle: re-render if the selection is rendered markdown, since wrap changes
    /// glow's `-w` (fit-to-pane vs. natural width). No-op for every other mode — wrap is pure
    /// Presenter layout there (diffs/code re-wrap in the Presenter alone; `delta`'s own output
    /// is width-, not wrap-, sensitive — see [`rerender_after_resize`](Self::rerender_after_resize)).
    fn rerender_after_wrap_toggle(&mut self) {
        self.rows_for_all_columns = None; // it takes other rows now
        let Some(node) = self.tree.selected() else {
            return;
        };
        if node.kind == NodeKind::File
            && self.effective_mode(&node.path) == ViewMode::RenderedMarkdown
        {
            self.dispatch_reflow(node.path, ViewMode::RenderedMarkdown);
        }
    }

    /// Content-pane resize (a terminal resize or a split-bar drag): re-render if the selection
    /// delegates to something width-sensitive ([`depends_on_width`](Self::depends_on_width)). Every
    /// other case is width-independent here and a no-op.
    fn rerender_after_resize(&mut self) {
        self.rerender_for_width(None);
    }

    /// Re-render a width-sensitive selection for the pane, or for the `corrected` width. A file that is
    /// to get all of the columns keeps what it has until it is known to fit in them, unless its
    /// renderer fails there: then one more correction brings the narrower layout back.
    fn rerender_for_width(&mut self, corrected: Option<u16>) {
        let Some(node) = self.tree.selected() else {
            return;
        };
        let mode = match node.kind {
            NodeKind::File => self.effective_mode(&node.path),
            // A folder's diff on its way is shown first: for many new files it takes seconds.
            NodeKind::Dir if self.laid_out_width.is_some() && self.settled() => ViewMode::Diff,
            NodeKind::Dir => return,
        };
        if self.depends_on_width(mode) {
            self.dispatch_reflow_at(node.path, mode, corrected);
        }
    }

    /// Take the next render's sequence number, telling the worker that any earlier job is no longer
    /// wanted. The number is published before the job is sent, so the worker can never see a newer
    /// one without a newer dispatch behind it.
    fn next_render_seq(&mut self) -> u64 {
        self.latest_seq += 1;
        self.render_latest.store(self.latest_seq, Ordering::Release);
        self.latest_seq
    }

    /// Re-render `path` at `mode` **without** the view-state reset [`dispatch_render`] performs
    /// — shared core for [`rerender_after_wrap_toggle`](Self::rerender_after_wrap_toggle) and
    /// [`rerender_after_resize`](Self::rerender_after_resize), neither of which is a selection
    /// change, so scroll position and any active search must survive. The current content stays
    /// on screen until the new render lands (no `Rendering…` placeholder), so a live split-drag
    /// doesn't flash; the worker collapses the backlog so only the final state renders. [`poll`]
    /// applies the result by `seq` and, seeing it flagged in `reflow_seq`, keeps the scroll and
    /// recomputes an active search.
    ///
    /// A held document ([`preview_held`](Self::preview_held)) is reflowed when the hold ends. A
    /// selection that is gone from disk is replaced, so its fallback gets a fresh render.
    fn dispatch_reflow(&mut self, path: PathBuf, mode: ViewMode) {
        self.dispatch_reflow_at(path, mode, None);
    }

    fn dispatch_reflow_at(&mut self, path: PathBuf, mode: ViewMode, corrected: Option<u16>) {
        if self.preview_held() {
            return self.defer_reflow(&path, mode);
        }
        if self.tree.drop_vanished_selection() {
            return self.dispatch_render();
        }
        let width = corrected.or_else(|| self.reflow_width(mode));
        if corrected.is_none() {
            self.rows_for_all_columns = None; // the text or the pane is another one now
        }
        let seq = self.next_render_seq();
        self.reflow_seq = Some(seq);
        let directory_diff = matches!(self.active_display, ActiveDisplay::Directory { .. });
        if !directory_diff {
            self.stamp_preview(&path, mode);
        }
        let rel = self.rel(&path);
        // Status mode always diffs the working tree, so a reflow must use the SAME forced
        // `Baseline::Head` `dispatch_render` does — otherwise a resize/wrap re-render on a
        // feature branch (where `self.baseline` is `Base`) would silently flip a status-mode diff
        // from the working tree to the merge-base.
        let baseline = if self.status_mode && self.is_git_repo {
            Baseline::Head
        } else {
            self.baseline
        };
        // On a send error the worker is gone: the current content simply stays (nothing was cleared),
        // and no reflow is recorded as due.
        let sent = self.job_tx.send(RenderJob {
            seq,
            root: self.root.clone(),
            branch: self.captured_branch(),
            presentation: self.preview_presentation(mode),
            path,
            rel,
            mode,
            baseline,
            is_git: self.is_git_repo,
            directory_diff,
            width,
            fit: self
                .pane_fit(mode)
                .filter(|pane| corrected.is_none_or(|width| width == pane.full)),
            diff_render_mode: self.diff_render_mode,
        });
        if sent.is_err() {
            self.reflow_seq = None;
        }
    }

    /// Dispatch a render of the current selection to the worker thread (AC-23) — never
    /// blocking and doing **no git or rendering work on the input thread**: the worker reads
    /// the diff and delegates to the external renderer. A directory or empty selection clears
    /// the pane synchronously (no job). Every call bumps `latest_seq`, so any still-in-flight
    /// render for the previous selection is superseded and dropped by [`poll`].
    fn dispatch_render(&mut self) {
        let seq = self.next_render_seq();
        // A fresh render means new content — start it at the top-left, never inheriting the
        // previous file's scroll offsets.
        self.active_interaction.vertical_scroll = 0;
        self.active_interaction.horizontal_scroll = 0;
        // A new render supersedes any queued go-to-line jump from an OLDER render (e.g. the user
        // navigated away before an auto-switch render landed). The auto-switch path sets its own
        // `pending_goto` AFTER calling this, so its jump survives; only stale ones are cleared.
        self.pending_goto = None;
        // Same for a queued line-select entry (AC-15): a newer render supersedes an OLDER auto-switch
        // entry. The auto-switch path re-sets `pending_line_select` AFTER calling this (capturing the
        // fresh `latest_seq`), so its own entry survives; a re-root clears it too, since `re_root` ends
        // in `dispatch_render` — the same mechanism that clears `pending_goto`.
        self.pending_line_select = None;
        // AC-20: any displayed-content change (file-select, view-cycle, baseline-toggle, refresh,
        // go-to-line auto-switch, re-root, etc.) clears a committed search and its highlighting.
        // `refresh_search` (the incremental-typing path) only calls `scroll_to_line` and sets the
        // target interaction's `search` directly. It does NOT call `dispatch_render`, so live
        // typing is NOT wiped by this clear.
        self.active_interaction.search = None;
        // Drop an ambient selection on any content change: its line/char coordinates only mean
        // something against the body it was dragged over, so a stale highlight (and copy) must not
        // carry onto new content. Scrolling keeps it — it doesn't dispatch, and the coords stay valid.
        self.active_interaction.selection = None;
        // Launch open-range flash is also content-bound: a new file/view must not keep the old
        // range painted. (apply_open_target re-arms it after its own dispatch.)
        self.open_range_flash = None;
        self.preview_stamp = None;
        self.deferred_preview = DeferredPreview::None;
        self.rows_for_all_columns = None;

        let mut selected = self.tree.selected();
        // A cached row can outlive its file, or lead outside the root once a folder above it became
        // a symlink (AC-N5). Never render one.
        if self.tree.drop_vanished_selection() {
            selected = self.tree.selected();
        }
        let Some(node) = selected else {
            // No visible node: an empty tree or a filter (changed-only, gitignore, etc.)
            // that matched nothing. Show guidance instead of a blank pane.
            return self.clear_content(EmptyReason::NoFiles);
        };
        // Git-status mode (`d`): directories render a pathspec-scoped working-tree diff instead of
        // empty-state guidance. Files still go through the normal job path with forced Diff.
        let (mode, directory_diff, baseline) = if self.status_mode && self.is_git_repo {
            match node.kind {
                NodeKind::Dir => (ViewMode::Diff, true, Baseline::Head),
                NodeKind::File => (
                    ViewMode::Diff,
                    false,
                    Baseline::Head, // status mode always diffs the working tree, not merge-base
                ),
            }
        } else if node.kind != NodeKind::File {
            // A directory is selected outside status mode — no content; show guidance.
            return self.clear_content(EmptyReason::Directory);
        } else {
            (self.effective_mode(&node.path), false, self.baseline)
        };
        if node.kind == NodeKind::File {
            self.stamp_preview(&node.path, mode);
        }
        let rel = self.rel(&node.path);
        let fit = self.pane_fit(mode);
        // A queued job installs `ActiveDisplay::Loading { previous_title, .. }`. The title during
        // load is `previous_title`; `poll` replaces `active_display` when the matching result
        // lands. Only show the placeholder if the send succeeded. A failed send leaves the
        // previous display in place, so the pane is not stuck on `Rendering…` with nothing
        // coming to replace it. The send never panics.
        if self
            .job_tx
            .send(RenderJob {
                seq,
                root: self.root.clone(),
                branch: self.captured_branch(),
                presentation: self.preview_presentation(mode),
                path: node.path,
                rel,
                mode,
                baseline,
                is_git: self.is_git_repo,
                directory_diff,
                width: self.pane_width(mode).filter(|_| fit.is_none()),
                fit,
                diff_render_mode: self.diff_render_mode,
            })
            .is_ok()
        {
            let previous_title = self.active_display.title();
            let previous_presentation = self.active_display.presentation().copied();
            let previous_origin = self.active_display.displayed_origin().cloned();
            self.active_display = ActiveDisplay::Loading {
                content: PreviewText::new(Text::raw("Rendering\u{2026}")),
                previous_title,
                previous_presentation,
                previous_origin,
            };
        }
    }

    /// Clear the content pane, showing empty-state guidance instead of a blank pane
    ///. The reason selects the copy: a directory selection vs. an empty/zero-match
    /// tree. The strings are static and first-party, so they need no AC-27 sanitization (they
    /// carry no control bytes); they flow through the same content path the renderer uses.
    fn clear_content(&mut self, reason: EmptyReason) {
        self.active_display = match reason {
            EmptyReason::Directory => ActiveDisplay::Directory {
                content: PreviewText::new(Text::raw(reason.label())),
                notices: Vec::new(),
                presentation: PreviewPresentation::new(ViewMode::SyntaxContent, false, false),
            },
            EmptyReason::NoFiles => {
                ActiveDisplay::EmptyTree(PreviewText::new(Text::raw(reason.label())))
            }
        };
    }

    /// Drain finished renders from the worker, applying only the one matching the latest
    /// dispatched selection (stale results are discarded). Returns `Some` redraw effect when
    /// fresh content was applied, so the run loop repaints; `None` when nothing arrived.
    pub fn poll(&mut self) -> Option<Effects> {
        let mut applied = self.modal.finder_mut().is_some_and(FinderState::poll);
        if self
            .modal
            .finder_mut()
            .is_some_and(FinderState::take_ready_confirm)
        {
            applied |= self.confirm_finder().redraw;
        }
        while let Ok(completion) = self.result_rx.try_recv() {
            let RenderCompletion { job, laid_out } = completion;
            let LaidOut {
                result,
                width,
                rows_for_all_columns,
            } = laid_out;
            let seq = job.seq;
            if seq == self.latest_seq {
                // A width-reflow re-render (a resize, not a selection change): its content replaces
                // the current body, but scroll and search must survive — the user did not navigate.
                // Cleared unconditionally so a later selection-change render is never mistaken for a
                // reflow (its seq won't match a stale value anyway, but keep the flag tight).
                let is_reflow = self.reflow_seq == Some(seq);
                self.reflow_seq = None;
                // Re-apply the live session wrap override if the user pressed `w` while this
                // render (e.g. a code/diff load or diff resize reflow) was still in flight.
                let presentation = PreviewPresentation::new(
                    job.presentation.view_mode(),
                    self.wrap_override.unwrap_or(job.presentation.wrap()),
                    job.presentation.pad_left(),
                );
                let same_wrap = presentation.wrap() == job.presentation.wrap();
                let display = if job.directory_diff {
                    ActiveDisplay::Directory {
                        content: PreviewText::new(result.content),
                        notices: result.notices,
                        presentation,
                    }
                } else {
                    let root_relative_path = job.rel.clone().unwrap_or_else(|| {
                        job.path
                            .strip_prefix(&job.root)
                            .unwrap_or(&job.path)
                            .to_path_buf()
                    });
                    ActiveDisplay::Document(PreviewDocument::new(
                        result.content,
                        result.notices,
                        result.source,
                        presentation,
                        PreviewOrigin::new(job.root, job.branch, job.path, root_relative_path),
                    ))
                };
                self.active_display = display;
                self.displayed_stamp = self.preview_stamp.clone();
                self.name_document(); // git may have answered since the dispatch
                // Covers the placeholder→land window: a selection dragged over "Rendering…" after
                // dispatch_render's clear must not carry its stale coordinates onto the new body.
                // (Also dropped on a reflow: an ambient selection's line/col coords are against the
                // pre-reflow rendered lines, so they no longer point at the same text.)
                self.active_interaction.selection = None;
                self.laid_out_width = width;
                // A correction says nothing new about it.
                if same_wrap && rows_for_all_columns.is_some() {
                    self.rows_for_all_columns = rows_for_all_columns;
                }
                self.applied_seq = seq; // the displayed content is now this render (go-to-line guard)
                // A reflow keeps the user's scroll position, but the reflowed body may have a
                // different rendered-row count (a table re-lays-out at the new width), so re-clamp
                // the offset to the new content. A selection-change render already reset scroll to 0
                // in dispatch_render, so this is gated to the reflow path.
                if is_reflow {
                    self.clamp_active_interaction();
                }
                applied = true;
                // A queued go-to-line jump (auto-switch from a transformed view, AC-7) applies once
                // ITS render lands: now that the source-mapped content is in, scroll to the line.
                if let Some((pseq, line)) = self.pending_goto
                    && pseq == seq
                {
                    self.scroll_to_line(line);
                    self.pending_goto = None;
                }
                // A queued line-select entry (auto-switch from a transformed view, AC-15) opens once
                // ITS render lands — the same seq-guard `pending_goto` uses. The source-mapped content
                // is now applied and the scroll was reset to the top by `dispatch_render`, so the marker
                // lands on the top visible source line, mapped through `line_at_content_row` so it is
                // correct even if the `w` wrap override is on. A render that landed EMPTY (a zero-line
                // body) opens nothing: the marker would otherwise fabricate a `path:1` reference to a
                // line that does not exist — the same guard the synchronous `L` entry has (its
                // `active_lines().is_empty()` inert branch). Neither does one that finds a modal open:
                // the user opened it after `L`, and replacing it would lose what they typed into it.
                // The pending entry is cleared either way.
                if let Some(pseq) = self.pending_line_select
                    && pseq == seq
                {
                    if matches!(self.modal, Modal::None) && !self.active_lines().is_empty() {
                        let last = self.active_lines().len();
                        let top = self
                            .line_at_content_row(self.active_interaction.vertical_scroll as usize)
                            .clamp(1, last);
                        self.modal = Modal::LineSelect(PreviewSelection::new(top));
                    }
                    self.pending_line_select = None;
                }
                // A render that was in flight when a search was opened/committed lands here and
                // swaps `active_display`; matches computed against the OLD content are now stale.
                // Mirror dispatch_render's AC-20 clear: recompute an open Search prompt against
                // the new content, else drop a committed search — UNLESS this was a width reflow,
                // where a committed search must be recomputed (not dropped), so a resize does not
                // silently clear the user's active highlighting.
                //
                // An open Search prompt only speaks for the ACTIVE side when it targets the active
                // side: `refresh_search` routes by `prompt_target`, so a prompt opened on the
                // pinned preview would recompute the (frozen, unchanged) pinned matches and leave
                // the active side's committed matches pointing at pre-render rendered lines — wrong
                // highlights, and `n`/`N` from Content focus jumping to stale rows. When the prompt
                // belongs to the pinned side, the active side takes the promptless rule instead:
                // recompute on a reflow, drop on a selection-change render.
                if self.modal.prompt().map(|p| p.mode) == Some(crate::infile::PromptMode::Search)
                    && self.prompt_target() == PreviewTarget::Active
                {
                    self.refresh_search();
                } else if is_reflow {
                    self.recompute_committed_search();
                } else {
                    self.active_interaction.search = None;
                }
                self.reread_unnamed();
            }
            // else: a superseded selection's render — drop it.
        }
        // A queued go-to-line or line-select that just landed no longer holds the preview.
        let seq = self.latest_seq;
        self.reconcile_deferred_preview();
        applied |= self.latest_seq != seq;
        // Apply only the newest project-search completion while that exact modal instance remains
        // open. Query edits and close/reopen both bump the sequence synchronously, so an older scan
        // can never overwrite newer rows or resurrect a closed search.
        let mut confirm_project_search = false;
        while let Ok(completion) = self.project_search_rx.try_recv() {
            if completion.seq == self.project_search_seq
                && let Some(state) = self.modal.project_search_mut()
            {
                match completion.output {
                    Some(output) => state.apply(output, completion.done),
                    None => state.fail(),
                }
                confirm_project_search |= state.take_pending_confirm() == Some(true);
                applied = true;
            }
        }
        if confirm_project_search {
            self.confirm_project_search();
        }
        // Git state asked for off this thread: a worktree switch's (AC-17), or a background refresh.
        applied |= self.poll_git_state();
        // A finished background probe replaces the whole notice state and drops the receiver.
        // A disconnected channel sent no replacement, so retain the last applied snapshot and stop
        // polling the dead receiver.
        if let Some(rx) = &self.notice_rx {
            match rx.try_recv() {
                Ok(snapshot) => {
                    self.notice_snapshot = snapshot;
                    self.notice_rx = None;
                    applied = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.notice_rx = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        applied.then(Effects::redraw)
    }

    /// The effective view mode for a file: the user's override, else the policy default.
    /// Git-status mode (`d`) forces Diff regardless of override — the mode is the product.
    fn effective_mode(&self, path: &Path) -> ViewMode {
        if self.status_mode && self.is_git_repo {
            return ViewMode::Diff;
        }
        self.overrides
            .get(path)
            .copied()
            .unwrap_or_else(|| default_mode(&self.descriptor(path), self.changed_file_view))
    }

    /// The View Policy facts about a file: markdown by extension, changed by the cached
    /// changed-set (so it tracks the active baseline). In status mode, "changed" means present
    /// in the working-tree status set so Diff is always the default for filtered files.
    fn descriptor(&self, path: &Path) -> FileDescriptor {
        let status = self.change_status(path);
        FileDescriptor {
            is_markdown: is_markdown(path),
            is_changed: status.is_some(),
            is_deleted: status == Some(Status::Deleted) && !path.exists(),
        }
    }

    /// The selected baseline/status mode's cached status for `path`.
    fn change_status(&self, path: &Path) -> Option<Status> {
        self.rel(path).and_then(|rel| {
            if self.status_mode {
                self.git_status.get(&rel).copied()
            } else {
                self.changed.get(&rel).copied()
            }
        })
    }

    /// `path` made relative to the tree root (how git keys its maps); `None` if outside it.
    fn rel(&self, path: &Path) -> Option<PathBuf> {
        path.strip_prefix(&self.root).ok().map(Path::to_path_buf)
    }
}

/// Which form of the selected node's path the copy keys put on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    /// Relative to the tree/repo root (`y`), e.g. `src/app.rs`.
    Repo,
    /// The full absolute path (`Y`).
    Absolute,
}

/// Which interactive surface produced a pending left-click, for double-click pairing.
/// Stored with [`Controller::last_click`] so same-row matching cannot cross contexts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClickOrigin {
    /// A tree row (expand/collapse or open-in-zoom).
    Tree,
    /// The content column title bar (toggle zoom, GH #106).
    ContentTitle,
    /// A finder result row (confirm).
    Finder,
}

/// Where a mouse cell falls in the drawn layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseRegion {
    TreeRow(usize),
    Content,
    /// The frozen reference preview's text interior. Input here must never mutate the active
    /// preview's interaction state.
    Pinned,
    /// The content column's top-border title (filename). Double-click toggles zoom (#106).
    ContentTitle,
    /// The pinned preview identity title. Unlike `ContentTitle`, it only focuses the reference
    /// preview; active-only double-click behavior is unavailable from a pin.
    PinnedTitle,
    Divider,
    /// The divider between pinned and active previews (separate from the existing tree divider).
    PreviewDivider,
    /// The content pane's vertical scrollbar — drag up/down to scroll.
    ContentVBar,
    /// The content pane's horizontal scrollbar — drag left/right to scroll.
    ContentHBar,
    PinnedVBar,
    PinnedHBar,
    /// The tree's vertical scrollbar — drag up/down to scrub the selection through the list.
    TreeVBar,
    /// The tree's horizontal scrollbar — drag left/right to scroll the tree sideways.
    TreeHBar,
    Outside,
}

/// What a held left-button drag is currently manipulating. Set on press, cleared on release.
/// The scrollbars now live *inside* the panes (not on the borders), so all four are draggable —
/// the tree's vertical bar no longer collides with the divider.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    Divider,
    PreviewDivider,
    ContentV,
    ContentH,
    PinnedV,
    PinnedH,
    TreeV,
    TreeH,
    /// Dragging the finder overlay's vertical scrollbar (handled in `handle_finder_mouse`).
    FinderV,
    /// Dragging out a character-granular text selection in the content pane. L mode
    /// (`handle_line_select_mouse`) updates the modal's selection; ambient
    /// (`handle_column_mouse`) mutates `active_interaction.selection`, and the release auto-copies.
    ContentSelect,
}

/// Whether a path names a markdown file (by extension, case-insensitive).
fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    // ---- Bindings Wiring (AC-16, AC-23) --------------------------------------------
    //
    // These exercise the wiring end-to-end: a `[keys]` remap resolved via `input::resolve_bindings`
    // and stored through `set_keybindings` must reach the run loop's decode source
    // (`controller.bindings()`), and the resolver's `KeyLoadOutcome` must be forwarded/stored so the
    // Keybindings overlay can surface rejected entries. AC-23 (read-only) is reviewer-checked:
    // the whole binding path here only *reads* the already-loaded config and builds in-memory state
    // (`resolve_bindings` is pure; `set_keybindings` just stores). No filesystem or git write is
    // reached, so there is nothing for a test to assert beyond that (the empanel gate confirms it).

    // `super::*` re-exports everything mod.rs has in scope, incl. the injected-component traits, the
    // `Controller` internals, `Resolved`/`Baseline`/`Status`, and the crossterm key types + `Intent`
    // + `BTreeMap`/`Arc` its own `use`s pulled in — so only the names mod.rs does NOT already import
    // are added below (`KeySpec` and the `input` module path).
    use super::*;
    use crate::config::KeySpec;
    use crate::input;

    thread_local! {
        /// How often this thread has counted the rows of a render.
        pub(super) static ROW_COUNTS: Cell<usize> = const { Cell::new(0) };
    }

    /// A no-op Git Service stub (`is_git_repo = false` below means it is never actually queried).
    struct StubGit;
    impl GitService for StubGit {
        fn status(&self) -> BTreeMap<PathBuf, Status> {
            BTreeMap::new()
        }
        fn changed_set(&self, _baseline: Baseline) -> BTreeMap<PathBuf, Status> {
            BTreeMap::new()
        }
        fn diff(&self, _rel: &Path, _baseline: Baseline, _full: bool) -> String {
            String::new()
        }
        fn diff_directory(&self, _rel_dir: &Path, _baseline: Baseline) -> String {
            String::new()
        }
    }

    /// A Content Renderer stub returning empty text — the wiring tests never inspect the pane.
    struct StubContent;
    impl ContentProvider for StubContent {
        fn render(&self, _path: &Path, _mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
            RenderResult {
                content: Text::raw(""),
                notices: Vec::new(),
                source: None,
            }
        }
    }

    /// Content stub with many source-mapped lines so go-to-line / open-target scroll is observable.
    struct MultilineContent;
    impl ContentProvider for MultilineContent {
        fn render(&self, _path: &Path, _mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
            let body: String = (1..=40).map(|i| format!("body line {i}\n")).collect();
            RenderResult {
                content: Text::raw(body),
                notices: Vec::new(),
                source: Some((1..=40).map(|i| format!("body line {i}")).collect()),
            }
        }
    }

    struct StubEditor;
    impl EditorHandoff for StubEditor {
        fn open(&mut self, _file: &Path) -> EditorOutcome {
            EditorOutcome::NoTakeover
        }
    }

    struct StubClipboard;
    impl Clipboard for StubClipboard {
        fn copy(&mut self, _text: &str) -> io::Result<()> {
            Ok(())
        }
    }

    /// Build a minimal controller over an empty (non-repo) temp dir with fully stubbed components,
    /// so the wiring tests can call `set_keybindings` / `bindings()` without a real git/renderer.
    fn wiring_controller() -> Controller {
        let root = std::env::temp_dir().join(format!(
            "hfv-kbwire-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&root);
        let resolved = Resolved {
            repo_root: None,
            root,
            is_git_repo: false,
            is_worktree: false,
            base_branch: None,
        };
        let git: Arc<dyn GitService> = Arc::new(StubGit);
        let components = Components {
            providers: Box::new(move |_r: &Resolved| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(StubContent),
            }),
            editor: Box::new(StubEditor),
            clipboard: Box::new(StubClipboard),
            renderers: None,
        };
        Controller::new(resolved, Baseline::Head, components)
    }

    #[test]
    fn page_step_is_the_focused_pane_viewport_and_never_zero() {
        // A page is the drawn height of the pane the key will actually move, so paging follows a
        // resize instead of using a fixed stride — and the tree keeps paging by tree rows even in
        // the narrow layout, where the undrawn content column reports a (0, 0) viewport. The floor
        // of 1 covers a key pressed before the first layout pass, when neither pane is measured.
        let mut ctrl = wiring_controller();
        assert_eq!(
            ctrl.page_step(),
            1,
            "nothing measured yet → still move a row"
        );

        ctrl.set_content_viewport(80, 20);
        assert_eq!(
            ctrl.page_step(),
            1,
            "tree focused, no tree drawn yet → a row"
        );
        ctrl.set_pane_geometry(PaneGeometry {
            tree_inner: Some(ratatui::layout::Rect {
                x: 1,
                y: 1,
                width: 30,
                height: 12,
            }),
            ..PaneGeometry::default()
        });
        assert_eq!(ctrl.page_step(), 12, "a page is the tree's own height");

        ctrl.focus = Focus::Content;
        assert_eq!(
            ctrl.page_step(),
            20,
            "content focus pages by the content pane"
        );
        ctrl.set_content_viewport(80, 7);
        assert_eq!(ctrl.page_step(), 7, "and it tracks a resize");
    }

    #[test]
    fn scroll_pinned_to_line_uses_the_pinned_viewport_width_for_wrapped_rows() {
        let mut ctrl = wiring_controller();
        ctrl.pinned_snapshot = Some(PinnedSnapshot {
            document: PreviewDocument::new(
                Text::raw(
                    [
                        "x".repeat(25),  // 3 rows at the pinned width of 10
                        "y".repeat(11),  // 2 more rows
                        "target".into(), // source line 3 starts at display row 5
                        "tail".into(),
                        "tail".into(),
                        "tail".into(),
                    ]
                    .join("\n"),
                ),
                Vec::new(),
                None,
                PreviewPresentation::new(ViewMode::SyntaxContent, true, false),
                PreviewOrigin::new(
                    PathBuf::from("/worktrees/pinned"),
                    BranchState::Named("pinned".into()),
                    PathBuf::from("/worktrees/pinned/file.rs"),
                    PathBuf::from("file.rs"),
                ),
            ),
            interaction: PreviewInteractionState {
                viewport_width: 10,
                viewport_height: 2,
                ..PreviewInteractionState::default()
            },
            wrap_index: RefCell::new(None),
        });

        ctrl.scroll_pinned_to_line(3);

        assert_eq!(
            ctrl.pinned_interaction().map(|state| state.vertical_scroll),
            Some(5),
            "source line 3 follows the 3 + 2 wrapped rows before it"
        );
        assert_ne!(
            ctrl.pinned_interaction().map(|state| state.vertical_scroll),
            Some(2),
            "the pinned source line must not use a naive line-minus-one offset"
        );
    }

    struct ChangedGit {
        path: PathBuf,
    }

    impl GitService for ChangedGit {
        fn status(&self) -> BTreeMap<PathBuf, Status> {
            BTreeMap::from([(self.path.clone(), Status::Modified)])
        }

        fn changed_set(&self, _baseline: Baseline) -> BTreeMap<PathBuf, Status> {
            self.status()
        }

        fn diff(&self, _rel: &Path, _baseline: Baseline, _full: bool) -> String {
            "- old\n+ new\n".into()
        }

        fn diff_directory(&self, _rel_dir: &Path, _baseline: Baseline) -> String {
            "- old\n+ new\n".into()
        }
    }

    fn diff_cycle_controller(is_git_repo: bool) -> Controller {
        let root = std::env::temp_dir().join(format!(
            "hfv-diff-cycle-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&root);
        let path = PathBuf::from("sample.rs");
        std::fs::write(root.join(&path), "fn sample() {}\n").unwrap();
        let git: Arc<dyn GitService> = if is_git_repo {
            Arc::new(ChangedGit { path })
        } else {
            Arc::new(StubGit)
        };
        let resolved = Resolved {
            repo_root: is_git_repo.then(|| root.clone()),
            root,
            is_git_repo,
            is_worktree: false,
            base_branch: None,
        };
        let components = Components {
            providers: Box::new(move |_r: &Resolved| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(StubContent),
            }),
            editor: Box::new(StubEditor),
            clipboard: Box::new(StubClipboard),
            renderers: None,
        };
        Controller::new(resolved, Baseline::Head, components)
    }

    /// Controller over a temp tree with `src/deep/file.rs` for open-target apply tests.
    fn open_target_controller() -> (Controller, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "hfv-open-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(root.join("src/deep"));
        std::fs::write(root.join("src/deep/file.rs"), "line1\nline2\nline3\n").unwrap();
        std::fs::write(root.join("other.rs"), "x\n").unwrap();
        let resolved = Resolved {
            repo_root: None,
            root: root.clone(),
            is_git_repo: false,
            is_worktree: false,
            base_branch: None,
        };
        let git: Arc<dyn GitService> = Arc::new(StubGit);
        let components = Components {
            providers: Box::new(move |_r: &Resolved| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(StubContent),
            }),
            editor: Box::new(StubEditor),
            clipboard: Box::new(StubClipboard),
            renderers: None,
        };
        (Controller::new(resolved, Baseline::Head, components), root)
    }

    /// Enter pressed while the finder is still indexing must be deferred, then honoured by
    /// `Controller::poll` once that query's result lands. The worker is held at a gate, so the
    /// finder is provably busy at Enter rather than racing to finish inside the keystroke.
    #[test]
    fn enter_before_the_finders_results_arrive_confirms_once_they_land() {
        let (mut ctrl, _root) = open_target_controller();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        ctrl.modal = Modal::Finder(FinderState::start_with(move |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Some(vec!["other.rs".into(), "src/deep/file.rs".into()])
        }));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        ctrl.handle_finder_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        let fx = ctrl.handle_finder_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(fx.redraw);
        assert!(
            ctrl.finder_busy(),
            "precondition: Enter arrived before any result"
        );
        assert!(
            ctrl.finder_open(),
            "Enter while busy is deferred, not applied or dropped"
        );

        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ctrl.finder_open() {
            ctrl.poll();
            assert!(
                std::time::Instant::now() < deadline,
                "the deferred Enter never fired"
            );
            std::thread::yield_now();
        }
        let selected = ctrl
            .tree
            .selected()
            .expect("the confirmed file is selected");
        assert_eq!(selected.path.file_name().unwrap(), "other.rs");
    }

    #[test]
    fn apply_open_target_reveals_file() {
        let (mut ctrl, root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: None,
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        let selected = ctrl.tree.selected().expect("selected after open");
        assert_eq!(selected.path, root.join("src/deep/file.rs"));
        assert_eq!(ctrl.action_notice(), Some("Opened src/deep/file.rs"));
        assert!(ctrl.pending_goto_line().is_none());
    }

    #[test]
    fn apply_open_target_queues_goto_line() {
        let (mut ctrl, root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: Some(3),
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        let selected = ctrl.tree.selected().expect("selected after open");
        assert_eq!(selected.path, root.join("src/deep/file.rs"));
        assert_eq!(ctrl.pending_goto_line(), Some(3));
        assert_eq!(ctrl.action_notice(), Some("Opened src/deep/file.rs:3"));
    }

    #[test]
    fn apply_open_target_range_notice_and_jumps_to_start() {
        let (mut ctrl, root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: Some(1),
            end_line: Some(3),
        };
        ctrl.apply_open_target(&target);
        let selected = ctrl.tree.selected().expect("selected after open");
        assert_eq!(selected.path, root.join("src/deep/file.rs"));
        assert_eq!(ctrl.pending_goto_line(), Some(1));
        assert_eq!(ctrl.action_notice(), Some("Opened src/deep/file.rs:1-3"));
        assert_eq!(ctrl.open_range_flash_lines(), Some((1, 3)));
        // Passive highlight appears in view_state (not a modal).
        let vs = ctrl.view_state();
        let ls = vs.active.line_select.expect("passive range flash in view");
        assert!(ls.passive);
        assert_eq!((ls.start, ls.end), (1, 3));
        assert!(
            ctrl.modal.line_select().is_none(),
            "must not enter line-select modal"
        );
    }

    #[test]
    fn apply_open_target_range_flash_expires() {
        let (mut ctrl, _root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: Some(1),
            end_line: Some(2),
        };
        ctrl.apply_open_target(&target);
        assert!(ctrl.open_range_flash_lines().is_some());
        let now = Instant::now();
        assert!(!ctrl.tick_open_range_flash(now));
        assert!(ctrl.tick_open_range_flash(now + OPEN_RANGE_FLASH + Duration::from_millis(1)));
        assert!(ctrl.open_range_flash_lines().is_none());
    }

    #[test]
    fn apply_open_target_single_line_has_no_range_flash() {
        let (mut ctrl, _root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: Some(2),
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        assert!(ctrl.open_range_flash_lines().is_none());
    }

    /// The wrap state and scroll extent follow the settled document, not the tree's selection: the
    /// wrapped-document half of `external_file_replacement_keeps_wrap_and_scroll_extent_consistent`
    /// (`tests/controller.rs`). No key gets the tree off a wrapped document while it stays up (`L`,
    /// which holds one, shows source, and source does not wrap), so this drops the tree's cache
    /// directly. Verified to fail with `active_wrap` reading `effective_wrap()` for a document.
    #[test]
    fn a_wrapped_document_keeps_its_extent_when_the_tree_moves_to_code() {
        struct LongLines;
        impl ContentProvider for LongLines {
            fn render(&self, _p: &Path, _m: ViewMode, _d: Option<&str>) -> RenderResult {
                RenderResult {
                    content: Text::raw(format!("{}\n", "w".repeat(180)).repeat(50)),
                    notices: Vec::new(),
                    source: None,
                }
            }
        }
        let (initial, replacement) = ("a.md", "b.rs");
        let root = std::env::temp_dir().join(format!(
            "hfv-wrap-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(initial), "x").unwrap();
        let resolved = Resolved {
            repo_root: None,
            root: root.clone(),
            is_git_repo: false,
            is_worktree: false,
            base_branch: None,
        };
        let components = Components {
            providers: Box::new(|_r: &Resolved| RootProviders {
                git: Arc::new(StubGit),
                content: Box::new(LongLines),
            }),
            editor: Box::new(StubEditor),
            clipboard: Box::new(StubClipboard),
            renderers: None,
        };
        let mut ctrl = Controller::new(resolved, Baseline::Head, components);
        let deadline = Instant::now() + Duration::from_secs(10);
        while ctrl.active_document().is_none() {
            ctrl.poll();
            assert!(Instant::now() < deadline, "{initial} never rendered");
            std::thread::sleep(Duration::from_millis(5));
        }
        ctrl.active_interaction.viewport_width = 30;
        ctrl.active_interaction.viewport_height = 12;
        let extent = ctrl.max_content_scroll();
        assert!(ctrl.view_state().active.wrap);

        std::fs::remove_file(root.join(initial)).unwrap();
        std::fs::write(root.join(replacement), "x").unwrap();
        ctrl.tree.invalidate_disk_cache();
        assert_eq!(
            ctrl.tree.selected().unwrap().path,
            root.join(replacement),
            "precondition: the tree is on the replacement"
        );

        assert!(ctrl.view_state().active.wrap, "drawn wrap");
        assert!(ctrl.active_wrap(), "scroll wrap");
        assert_eq!(ctrl.max_content_scroll(), extent, "scroll extent");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Open-target with `:line` must queue goto and, after the render lands, scroll past the top.
    #[test]
    fn apply_open_target_line_scrolls_after_poll() {
        let root = std::env::temp_dir().join(format!(
            "hfv-open-scroll-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&root);
        std::fs::write(root.join("long.rs"), "x\n".repeat(40)).unwrap();
        let resolved = Resolved {
            repo_root: None,
            root: root.clone(),
            is_git_repo: false,
            is_worktree: false,
            base_branch: None,
        };
        let git: Arc<dyn GitService> = Arc::new(StubGit);
        let components = Components {
            providers: Box::new(move |_r: &Resolved| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(MultilineContent),
            }),
            editor: Box::new(StubEditor),
            clipboard: Box::new(StubClipboard),
            renderers: None,
        };
        let mut ctrl = Controller::new(resolved, Baseline::Head, components);
        // Viewport shorter than the file so a mid-file jump produces non-zero scroll.
        let _ = ctrl.set_content_viewport(80, 10);
        let target = crate::open_target::OpenTarget {
            path: "long.rs".into(),
            line: Some(20),
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        assert_eq!(ctrl.pending_goto_line(), Some(20));
        // Drain the worker until the queued jump applies.
        let mut saw = false;
        for _ in 0..50 {
            if ctrl.poll().is_some() && ctrl.pending_goto_line().is_none() {
                saw = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw, "render+goto should land");
        assert!(
            ctrl.content_scroll() > 0,
            "line 20 must scroll past the top; scroll={}",
            ctrl.content_scroll()
        );
    }

    #[test]
    fn apply_open_target_resyncs_show_ignored_mirror() {
        let root = std::env::temp_dir().join(format!(
            "hfv-open-ign-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&root);
        let _ = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status();
        std::fs::write(root.join(".gitignore"), "secret.log\n").unwrap();
        std::fs::write(root.join("secret.log"), "s\n").unwrap();
        std::fs::write(root.join("ok.rs"), "ok\n").unwrap();
        let resolved = Resolved {
            repo_root: None,
            root: root.clone(),
            is_git_repo: false,
            is_worktree: false,
            base_branch: None,
        };
        let git: Arc<dyn GitService> = Arc::new(StubGit);
        let components = Components {
            providers: Box::new(move |_r: &Resolved| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(StubContent),
            }),
            editor: Box::new(StubEditor),
            clipboard: Box::new(StubClipboard),
            renderers: None,
        };
        let mut ctrl = Controller::new(resolved, Baseline::Head, components);
        assert!(!ctrl.show_ignored());
        ctrl.apply_open_target(&crate::open_target::OpenTarget {
            path: "secret.log".into(),
            line: None,
            end_line: None,
        });
        assert!(ctrl.show_ignored(), "mirror must match tree after reveal");
        assert_eq!(
            ctrl.tree.selected().map(|n| n
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()),
            Some("secret.log".into())
        );
    }

    #[test]
    fn apply_open_target_missing_file_is_soft_notice() {
        let (mut ctrl, _root) = open_target_controller();
        let before = ctrl.tree.selected().map(|n| n.path.clone());
        let target = crate::open_target::OpenTarget {
            path: "no/such.rs".into(),
            line: Some(1),
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        assert_eq!(ctrl.tree.selected().map(|n| n.path.clone()), before);
        assert!(
            ctrl.action_notice()
                .is_some_and(|n| n.contains("Could not open")),
            "expected soft notice, got {:?}",
            ctrl.action_notice()
        );
        assert!(ctrl.pending_goto_line().is_none());
    }

    #[test]
    fn apply_open_target_outside_root_is_soft_notice() {
        let (mut ctrl, _root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "/tmp/escape.rs".into(),
            line: None,
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        assert!(
            ctrl.action_notice()
                .is_some_and(|n| n.contains("outside tree root")),
            "expected outside-root notice, got {:?}",
            ctrl.action_notice()
        );
    }

    #[test]
    fn apply_open_target_zooms_when_first_layout_hides_content() {
        let (mut ctrl, _root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: Some(2),
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        assert!(!ctrl.zoomed(), "must not zoom before first layout measure");
        // Narrow / tree-only first frame: content column width 0 → zoom so the file is visible.
        assert!(ctrl.set_content_viewport(0, 24));
        assert!(ctrl.zoomed());
        assert_eq!(ctrl.focus(), Focus::Content);
    }

    #[test]
    fn apply_open_target_does_not_zoom_when_content_column_visible() {
        let (mut ctrl, _root) = open_target_controller();
        let target = crate::open_target::OpenTarget {
            path: "src/deep/file.rs".into(),
            line: None,
            end_line: None,
        };
        ctrl.apply_open_target(&target);
        // Wide two-column first frame: leave layout alone.
        assert!(!ctrl.set_content_viewport(60, 24));
        assert!(!ctrl.zoomed());
    }

    #[test]
    fn diff_render_mode_cycles_three_states() {
        let mut ctrl = diff_cycle_controller(true);
        assert_eq!(
            ctrl.effective_mode(&ctrl.tree.selected().unwrap().path),
            ViewMode::Diff
        );
        assert_eq!(ctrl.diff_render_mode, DiffRenderMode::Delta);

        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.diff_render_mode, DiffRenderMode::DeltaSideBySide);
        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.diff_render_mode, DiffRenderMode::Raw);
        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.diff_render_mode, DiffRenderMode::Delta);
    }

    #[test]
    fn diff_render_cycle_is_inert_outside_diff_views() {
        let mut ctrl = diff_cycle_controller(false);
        assert_eq!(
            ctrl.effective_mode(&ctrl.tree.selected().unwrap().path),
            ViewMode::SyntaxContent
        );
        let seq = ctrl.latest_seq;
        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.diff_render_mode, DiffRenderMode::Delta);
        assert_eq!(ctrl.latest_seq, seq);
    }

    /// Which widths a job tries, in order, and the one it settles on.
    #[test]
    fn a_job_tries_the_other_width_only_when_it_can_change_the_answer() {
        const FULL: u16 = 80;
        const NARROW: u16 = 78;
        /// How a file comes out at the full width and beside a scrollbar.
        struct Outcome {
            rows: (usize, usize),
            columns: usize,
            failed: (bool, bool),
        }
        struct Recorded<'a>(&'a Outcome, RefCell<Vec<u16>>);
        impl ContentProvider for Recorded<'_> {
            fn render(&self, _: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
                unreachable!("a job has a width")
            }
            fn render_at_width(
                &self,
                _: &Path,
                _: ViewMode,
                _: Option<&str>,
                _: Option<u16>,
                width: Option<u16>,
                _: DiffRenderMode,
            ) -> RenderResult {
                let width = width.unwrap();
                self.1.borrow_mut().push(width);
                let full = width == FULL;
                let (rows, failed) = if full {
                    (self.0.rows.0, self.0.failed.0)
                } else {
                    (self.0.rows.1, self.0.failed.1)
                };
                let row = "x".repeat(self.0.columns);
                RenderResult {
                    content: Text::raw(vec![row; rows].join("\n")),
                    notices: failed.then(|| "it failed".into()).into_iter().collect(),
                    source: None,
                }
            }
        }
        let fits = Outcome {
            rows: (20, 30),
            columns: 10,
            failed: (false, false),
        };
        let long = Outcome {
            rows: (21, 30),
            ..fits
        };
        let endless = Outcome {
            rows: (41, 41),
            ..fits
        };
        // A sideways scrollbar takes two rows.
        let wide = Outcome {
            rows: (19, 19),
            columns: 200,
            ..fits
        };
        let failing = |full, narrow| Outcome {
            failed: (full, narrow),
            ..long
        };
        let md = (ViewMode::RenderedMarkdown, DiffRenderMode::Delta, true);
        let side = (ViewMode::Diff, DiffRenderMode::DeltaSideBySide, true);
        let unified = (ViewMode::Diff, DiffRenderMode::Delta, false);
        let job = |view, first| {
            let (mode, diff_render_mode, wrap) = view;
            RenderJob {
                seq: 1,
                path: PathBuf::from("/none/a.md"),
                root: PathBuf::from("/none"),
                branch: BranchState::Detached,
                rel: None,
                mode,
                baseline: Baseline::Head,
                is_git: false,
                directory_diff: false,
                width: first,
                fit: Some(PaneFit {
                    full: FULL,
                    beside_bar: NARROW,
                    height: 20,
                }),
                diff_render_mode,
                presentation: PreviewPresentation::new(mode, wrap, true),
            }
        };
        // The widths tried in order, the one it settles on, and what it learnt.
        let find = |outcome: &Outcome, view, first, raw_diff: Option<&String>, superseded: bool| {
            let job = job(view, first);
            let content = Recorded(outcome, RefCell::default());
            let raw_diff = raw_diff.map(String::as_str);
            let laid_out = job.render(&content, raw_diff, &|| superseded);
            let mut found = format!(
                "{:?} -> {}",
                content.1.into_inner(),
                laid_out.width.unwrap()
            );
            if let Some(rows) = laid_out.rows_for_all_columns {
                found += &format!(", needs {rows}");
            }
            if !laid_out.result.notices.is_empty() {
                found += ", failed";
            }
            found
        };
        let (full, narrow) = (Some(FULL), Some(NARROW));

        assert_eq!(find(&fits, md, full, None, false), "[80] -> 80");
        assert_eq!(
            find(&long, md, full, None, false),
            "[80, 78] -> 78, needs 21"
        );
        assert_eq!(find(&fits, md, narrow, None, false), "[78, 80] -> 80");
        assert_eq!(
            find(&long, md, narrow, None, false),
            "[78, 80] -> 78, needs 21"
        );
        // At least half of the 41 rows it takes in fewer columns.
        assert_eq!(
            find(&endless, md, narrow, None, false),
            "[78] -> 78, needs 21"
        );

        // Nobody waits for the second run any more.
        assert_eq!(find(&long, md, full, None, true), "[80] -> 80");
        assert_eq!(find(&fits, md, narrow, None, true), "[78] -> 78");

        // Nor for the rows of a file to be counted. From which question on it is no longer wanted, the
        // runs made and how many of them were counted.
        let abandoned = |outcome: &Outcome, first, from: usize| {
            let (content, asked) = (Recorded(outcome, RefCell::default()), Cell::new(0));
            let before = ROW_COUNTS.get();
            job(md, first).render(&content, None, &|| {
                asked.set(asked.get() + 1);
                asked.get() >= from
            });
            (content.1.into_inner(), ROW_COUNTS.get() - before)
        };
        assert_eq!(abandoned(&fits, narrow, 1), (vec![78], 0));
        assert_eq!(abandoned(&fits, narrow, 2), (vec![78], 1));
        assert_eq!(abandoned(&fits, narrow, 3), (vec![78, 80], 1));
        assert_eq!(abandoned(&fits, narrow, 4), (vec![78, 80], 2));
        assert_eq!(abandoned(&long, full, 1), (vec![80], 0));
        assert_eq!(abandoned(&long, full, 2), (vec![80], 1));
        assert_eq!(abandoned(&long, full, 3), (vec![80, 78], 1));

        // A first run that failed is not repeated. One that failed second never takes the place of a
        // good one that fits, and its notice takes a row too.
        assert_eq!(
            find(&failing(true, true), md, full, None, false),
            "[80] -> 80, failed"
        );
        assert_eq!(
            find(&failing(true, true), md, narrow, None, false),
            "[78] -> 78, failed"
        );
        assert_eq!(
            find(&failing(false, true), md, full, None, false),
            "[80, 78] -> 78, needs 21, failed"
        );
        assert_eq!(
            find(&failing(true, false), md, narrow, None, false),
            "[78, 80] -> 78, needs 22"
        );
        let cut_short = Outcome {
            rows: (5, 20),
            failed: (true, false),
            ..fits
        };
        assert_eq!(
            find(&cut_short, md, narrow, None, false),
            "[78, 80] -> 78, needs 21"
        );

        // With no width to start from, by the length of the raw diff. A unified diff is as long at
        // both widths.
        let (short_diff, long_diff) = (Some("line\n".repeat(20)), Some("line\n".repeat(21)));
        let (short_diff, long_diff) = (short_diff.as_ref(), long_diff.as_ref());
        assert_eq!(find(&fits, unified, None, short_diff, false), "[80] -> 80");
        assert_eq!(
            find(&long, unified, None, long_diff, false),
            "[78] -> 78, needs 30"
        );
        assert_eq!(
            find(&long, side, None, long_diff, false),
            "[78, 80] -> 78, needs 21"
        );
        assert_eq!(
            find(&wide, unified, None, short_diff, false),
            "[80, 78] -> 78, needs 21"
        );
    }

    #[test]
    fn diff_resize_dispatches_a_reflow_job() {
        let mut ctrl = diff_cycle_controller(true);
        let seq = ctrl.latest_seq;
        ctrl.set_content_viewport(80, 20);
        assert!(
            ctrl.latest_seq > seq,
            "a measured diff pane resize must re-render delta"
        );
    }

    #[test]
    fn cycling_diff_render_flashes_the_new_mode_label() {
        let mut ctrl = diff_cycle_controller(true);
        assert_eq!(ctrl.flash_text(), None, "no flash before any cycle");
        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.flash_text(), Some("Diff: side-by-side"));
        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.flash_text(), Some("Diff: raw (plain git diff)"));
    }

    #[test]
    fn inert_diff_cycle_shows_no_flash() {
        // Outside a diff view the key is a no-op, so it must not flash either.
        let mut ctrl = diff_cycle_controller(false);
        ctrl.handle(Intent::CycleDiffRender);
        assert_eq!(ctrl.flash_text(), None);
    }

    #[test]
    fn flash_dims_then_expires_over_time() {
        let mut ctrl = diff_cycle_controller(true);
        ctrl.handle(Intent::CycleDiffRender);
        let start = Instant::now();
        // Still fully shown right away: no phase change, no redraw requested.
        assert!(!ctrl.tick_flash(start));
        assert_eq!(ctrl.flash_text(), Some("Diff: side-by-side"));
        // Into the dim window: one redraw for the full→dim transition, none on a repeat tick.
        let dim = start + FLASH_FULL + Duration::from_millis(1);
        assert!(ctrl.tick_flash(dim), "full→dim transition redraws once");
        assert!(!ctrl.tick_flash(dim), "same phase does not redraw again");
        assert!(ctrl.flash_text().is_some(), "still visible while dimmed");
        // Past the deadline: one redraw as it disappears, then nothing left.
        let gone = start + FLASH_FULL + FLASH_DIM + Duration::from_millis(1);
        assert!(ctrl.tick_flash(gone), "expiry redraws once");
        assert_eq!(ctrl.flash_text(), None);
        assert!(!ctrl.tick_flash(gone), "nothing left to expire");
    }

    #[test]
    fn remap_takes_effect_through_the_controller_bindings() {
        // AC-16 end-to-end: a `[keys]` remap of `refresh` to `g`, resolved and stored on the
        // controller, makes `g` decode to Refresh through `controller.bindings()` (the run loop's
        // decode source) while the displaced default `r` no longer decodes — replace-semantics
        // reached the run loop, so the run loop now decodes against config-derived bindings.
        let mut ctrl = wiring_controller();
        let mut keys: BTreeMap<String, KeySpec> = BTreeMap::new();
        keys.insert("refresh".into(), KeySpec::One("g".into()));

        let (bindings, outcome) = input::resolve_bindings(input::registry(), Some(&keys));
        ctrl.set_keybindings(bindings, outcome);

        let g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE);
        let r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        assert_eq!(
            input::decode(g, ctrl.bindings()),
            Some(Intent::Refresh),
            "'g' decodes to Refresh through the controller's config-derived bindings"
        );
        assert_eq!(
            input::decode(r, ctrl.bindings()),
            None,
            "the displaced default 'r' no longer decodes to Refresh"
        );
    }

    #[test]
    fn rejected_entry_outcome_is_stored_on_the_controller() {
        // AC-16 surfacing: a rejected `[keys]` entry (an unknown intent name) is forwarded through
        // `set_keybindings` and stored, so the outcome the overlay reads is non-empty.
        let mut ctrl = wiring_controller();
        let mut keys: BTreeMap<String, KeySpec> = BTreeMap::new();
        keys.insert("bogus_intent".into(), KeySpec::One("g".into()));

        let (bindings, outcome) = input::resolve_bindings(input::registry(), Some(&keys));
        assert!(!outcome.is_empty(), "an unknown intent name is rejected");
        ctrl.set_keybindings(bindings, outcome);

        assert!(
            !ctrl.key_load_outcome().is_empty(),
            "the rejected-entry outcome is stored on the controller (AC-16 surfacing path)"
        );
    }

    #[test]
    fn status_projection_uses_the_controller_stored_custom_hint_labels() {
        let mut ctrl = wiring_controller();
        let keys = BTreeMap::from([
            (
                "show_help".to_string(),
                KeySpec::Many(vec!["F2".into(), "F3".into()]),
            ),
            ("dismiss_update".to_string(), KeySpec::One("d".into())),
        ]);
        let (bindings, outcome) = input::resolve_bindings(input::registry(), Some(&keys));
        ctrl.set_keybindings(bindings, outcome);
        ctrl.set_update(UpdateState {
            initial: NoticeSnapshot {
                detected_release: Some(update::Version {
                    major: 9,
                    minor: 9,
                    patch: 9,
                }),
                ..NoticeSnapshot::default()
            },
            rx: None,
        });

        let line = ctrl
            .view_state()
            .remote_notice_status
            .expect("the update status is visible");
        assert_eq!(
            line,
            "Update v9.9.9 available · F2 / F3 details · d dismiss"
        );
        assert!(
            !line.contains("herdr plugin install") && !line.contains("install"),
            "status does not advertise an install or automatic action: {line}"
        );
    }

    #[test]
    fn status_projection_marks_help_unbound_when_a_custom_binding_claims_its_key() {
        let mut ctrl = wiring_controller();
        let keys = BTreeMap::from([("refresh".to_string(), KeySpec::One("?".into()))]);
        let (bindings, outcome) = input::resolve_bindings(input::registry(), Some(&keys));
        ctrl.set_keybindings(bindings, outcome);
        ctrl.set_update(UpdateState {
            initial: NoticeSnapshot {
                detected_release: Some(update::Version {
                    major: 9,
                    minor: 9,
                    patch: 9,
                }),
                ..NoticeSnapshot::default()
            },
            rx: None,
        });

        let line = ctrl
            .view_state()
            .remote_notice_status
            .expect("the update status is visible");
        assert_eq!(
            line,
            "Update v9.9.9 available · (unbound) details · u dismiss"
        );
    }

    #[test]
    fn status_projection_marks_displaced_hint_bindings_unbound() {
        let mut ctrl = wiring_controller();
        let keys = BTreeMap::from([
            ("refresh".to_string(), KeySpec::One("?".into())),
            ("nav_up".to_string(), KeySpec::One("u".into())),
        ]);
        let (bindings, outcome) = input::resolve_bindings(input::registry(), Some(&keys));
        ctrl.set_keybindings(bindings, outcome);
        ctrl.set_update(UpdateState {
            initial: NoticeSnapshot {
                detected_release: Some(update::Version {
                    major: 9,
                    minor: 9,
                    patch: 9,
                }),
                ..NoticeSnapshot::default()
            },
            rx: None,
        });

        let line = ctrl
            .view_state()
            .remote_notice_status
            .expect("the update status is visible");
        assert_eq!(
            line,
            "Update v9.9.9 available · (unbound) details · (unbound) dismiss"
        );
        assert!(
            !line.contains("herdr plugin install") && !line.contains("install"),
            "status does not advertise an install or automatic action: {line}"
        );
    }

    // ---- Keybindings View-Model (AC-19) --------------------------------------------

    #[test]
    fn open_help_appends_keybindings_section_only_after_set_keybindings_display() {
        // AC-19: with the Keybindings display injected, the `?` overlay gains a "Keybindings"
        // section (appended last). Without it, the overlay has no such section, so existing
        // count/label-based overlay tests stay green for controllers that never wire it.
        let mut ctrl = wiring_controller();

        // Before injection: no Keybindings section.
        ctrl.open_help();
        assert!(
            !ctrl
                .help_state()
                .expect("help open")
                .section_labels()
                .contains(&"Keybindings"),
            "without set_keybindings_display the overlay must have no Keybindings section"
        );
        ctrl.close_help();

        // After injection: a "Keybindings" section is present.
        ctrl.set_keybindings_display();
        ctrl.open_help();
        let help = ctrl.help_state().expect("help open");
        assert!(
            help.section_labels().contains(&"Keybindings"),
            "set_keybindings_display must make open_help append a Keybindings section"
        );

        // ...and its BODY carries the real registry content, not just the label: assert the wiring
        // (set_keybindings_display -> stored field -> open_help -> section body) preserved a known
        // action description, so a swapped-argument or wrong-text regression in the glue is caught
        // here, not only in help.rs's isolated `keybindings_text` tests.
        let kb = help
            .sections
            .iter()
            .find(|s| s.label == "Keybindings")
            .expect("Keybindings section present");
        let body: String = kb
            .body
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|sp| sp.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains("Re-read git state"),
            "the appended Keybindings section body must carry the registry descriptions, got: {body}"
        );
    }

    // ---- AltGr closes an already-open help overlay on Windows (matches opening) ----------

    #[test]
    fn normalized_altgr_question_mark_closes_open_help_overlay() {
        let mut ctrl = wiring_controller();
        ctrl.open_help();
        let altgr = crate::input::normalize_altgr(
            KeyEvent::new(
                KeyCode::Char('?'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            true,
        );

        ctrl.handle_help_key(altgr);

        assert!(ctrl.help_state().is_none());
    }

    /// Ctrl+Alt(+Shift)+`?` while help is open: on Windows this must close the overlay, exactly
    /// mirroring how it opens one via `Intent::ShowHelp` (AC parity, no drift between open/close).
    #[test]
    #[cfg(windows)]
    fn altgr_question_mark_closes_open_help_overlay_on_windows() {
        let mut ctrl = wiring_controller();
        ctrl.open_help();
        assert!(
            ctrl.help_state().is_some(),
            "help must be open before the AltGr key"
        );

        let altgr_close = KeyEvent::new(
            KeyCode::Char('?'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        ctrl.handle_help_key(altgr_close);

        assert!(
            ctrl.help_state().is_none(),
            "AltGr+? must close the open help overlay on Windows"
        );
    }

    /// Off Windows the same chord is a genuine Ctrl+Alt chord, not AltGr typing, so it must stay
    /// inert and leave the overlay open (consumed no-op, nothing leaks past the modal).
    #[test]
    #[cfg(not(windows))]
    fn ctrl_alt_question_mark_leaves_help_overlay_open_off_windows() {
        let mut ctrl = wiring_controller();
        ctrl.open_help();
        assert!(
            ctrl.help_state().is_some(),
            "help must be open before the chord"
        );

        let ctrl_alt = KeyEvent::new(
            KeyCode::Char('?'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        ctrl.handle_help_key(ctrl_alt);

        assert!(
            ctrl.help_state().is_some(),
            "off Windows, Ctrl+Alt+? must not close the help overlay"
        );
    }

    /// Finding the widest line reads the whole file, so it happens once, when the text arrives. This
    /// document claims a width its text does not have: whatever measured it again would show.
    #[test]
    fn nothing_measures_a_preview_again_after_it_arrived() {
        let mut ctrl = diff_cycle_controller(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while ctrl.active_display.document().is_none() {
            ctrl.poll();
            assert!(Instant::now() < deadline, "the preview never arrived");
            std::thread::sleep(Duration::from_millis(2));
        }
        let document = ctrl.active_display.document().unwrap().clone();
        ctrl.active_display = ActiveDisplay::Document(document.claiming_width(500));
        ctrl.handle(Intent::PinPreview);
        let area = ratatui::layout::Rect::new(0, 0, 160, 20);
        ctrl.set_pane_geometry(crate::presenter::geometry(area, &ctrl.view_state()));
        let widths = |ctrl: &Controller| {
            let state = ctrl.view_state();
            let inner = |rect: Option<ratatui::layout::Rect>| rect.expect("drawn").width;
            (
                state.active.max_width,
                state.pinned.expect("pinned").max_width,
                inner(ctrl.geom.content_inner),
                inner(ctrl.geom.pinned_inner),
            )
        };
        let (active, pinned, active_columns, pinned_columns) = widths(&ctrl);
        assert_eq!((active, pinned), (Some(500), Some(500)));

        ctrl.set_content_viewport(active_columns, 10);
        ctrl.set_pinned_viewport(Some((pinned_columns, 10)));
        for (focus, columns) in [
            (Focus::Content, active_columns),
            (Focus::Pinned, pinned_columns),
        ] {
            ctrl.focus = focus;
            for _ in 0..500 {
                ctrl.handle(Intent::Expand); // does nothing once at the edge
            }
            let state = ctrl.view_state();
            let at = match focus {
                Focus::Content => state.active.hscroll,
                _ => state.pinned.expect("pinned").hscroll,
            };
            assert_eq!(at, 500 - columns, "{focus:?}");
        }
    }

    /// The longest a refresh may wait for a git that hangs. It is stopped then, and the run loop goes
    /// back to its idle interval, unless another refresh was asked for meanwhile.
    #[test]
    fn a_refresh_that_git_does_not_answer_ends() {
        assert_eq!(REFRESH_PATIENCE, Duration::from_secs(30));
        for ask_again in [false, true] {
            let mut ctrl = wiring_controller();
            let (_hangs, rx) = mpsc::channel();
            let mut pending = PendingGit::new(rx, GitRefresh::Late);
            pending.ask_again = ask_again;
            let unwanted = Arc::clone(&pending.unwanted.0);
            ctrl.pending_git = Some(pending);
            ctrl.poll();
            assert!(!unwanted.load(Ordering::Acquire), "it has only just begun");

            let pending = ctrl.pending_git.as_mut().expect("still waited for");
            pending.asked = Instant::now().checked_sub(REFRESH_PATIENCE).unwrap();
            ctrl.poll();
            assert!(unwanted.load(Ordering::Acquire), "git is stopped");
            assert_eq!(ctrl.awaiting_worker(), ask_again);
            let notice = (!ask_again).then_some("Git did not answer; refresh to ask again");
            assert_eq!(ctrl.action_notice(), notice);
        }
    }

    /// The states the loop test in `app` does not reach: a switched worktree's status, the file
    /// finder's index, and a render worker that takes no more jobs.
    #[test]
    fn a_pending_status_or_index_is_awaited_and_a_refused_reflow_is_not() {
        let mut ctrl = wiring_controller();
        assert!(!ctrl.awaiting_worker(), "an empty tree owes nothing");

        let (tx, rx) = mpsc::channel();
        ctrl.pending_git = Some(PendingGit::new(rx, GitRefresh::Late));
        assert!(ctrl.awaiting_worker(), "the status is on its way");
        drop(tx); // its worker ended without an answer
        ctrl.poll();
        assert!(!ctrl.awaiting_worker(), "nothing will come any more");

        ctrl.handle(Intent::OpenFinder);
        assert!(ctrl.awaiting_worker(), "the index is being built");
        ctrl.handle_finder_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!ctrl.awaiting_worker(), "the finder is closed");

        ctrl.job_tx = mpsc::channel().0;
        ctrl.dispatch_reflow(ctrl.root.join("doc.md"), ViewMode::RenderedMarkdown);
        assert!(!ctrl.awaiting_worker(), "no worker took the job");
    }
}
