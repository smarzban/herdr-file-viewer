//! Presenter — draw the two-column viewer UI (the terminal view layer).
//!
//! Left column: the file tree (recursive indentation, AC-3; per-file git-status markers,
//! AC-7). Right column: the content pane (rendered text) with a notices strip above it for
//! truncation (AC-13) and renderer-fallback (AC-25) messages. The focused column is
//! highlighted. All content is clipped to the frame region — defense-in-depth for AC-27.
//!
//! Pure view: takes a [`ViewState`] and draws it; holds no state and performs no I/O.

use crate::annotation::LineRange;
use crate::git::Status;
use crate::preview::PreviewOrigin;
use crate::preview_layout::{LayoutInput, PreviewLayout, layout};
use crate::text_layout::{MarkedLines, RowMap, WrapIndex, sanitize_control};
use crate::tree::{Node, NodeKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::ops::Range;
use std::sync::Arc;

/// Which column currently has keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tree,
    /// The frozen snapshot preview, when one is pinned.
    Pinned,
    Content,
}

/// Re-export the structural policy's tree-floor helper for existing controller callers.
pub use crate::preview_layout::min_tree_split_pct;

/// A self-expiring status hint. `dim` is set once the flash enters its fade-out phase, so the
/// Presenter can render it dimmed just before it disappears.
pub struct FlashLine {
    pub text: String,
    pub dim: bool,
}

/// Everything one preview region needs to project already-rendered content. Active and pinned
/// previews deliberately use the same value so their notices, scroll offsets, wrapping, search,
/// and scrollbars cannot drift into separate drawing implementations.
pub struct PreviewProjection {
    /// Shared handle to the applied document's styled lines — a per-frame pointer bump, never a
    /// deep copy of the content.
    pub content: Arc<Text<'static>>,
    /// The widest content line, when the caller has already measured it. `None` measures `content`
    /// on every draw.
    pub max_width: Option<usize>,
    pub notices: Vec<String>,
    pub flash: Option<FlashLine>,
    pub title: Option<String>,
    pub rendering: bool,
    pub scroll: u16,
    pub hscroll: u16,
    pub rows: u16,
    pub wrap: bool,
    /// The wrapped rows of `content`, when the caller has already laid them out. Used only when it
    /// is for the width being drawn; otherwise (the first frame after a resize) they are laid out
    /// again for that frame.
    pub wrap_index: Option<Arc<WrapIndex>>,
    pub pad_left: bool,
    pub search: Option<ContentSearch>,
    pub line_select: Option<LineSelectView>,
    pub selection: Option<CharSelView>,
    /// `Some` only for a pinned snapshot. It is rendered as its own sanitized identity title.
    pub origin: Option<PreviewOrigin>,
}

impl PreviewProjection {
    pub fn new(title: impl Into<String>, content: Text<'static>) -> Self {
        let rows = content.lines.len().min(u16::MAX as usize) as u16;
        Self {
            content: Arc::new(content),
            max_width: None,
            notices: Vec::new(),
            flash: None,
            title: Some(title.into()),
            rendering: false,
            scroll: 0,
            hscroll: 0,
            rows,
            wrap: false,
            wrap_index: None,
            pad_left: false,
            search: None,
            line_select: None,
            selection: None,
            origin: None,
        }
    }

    /// The widest raw content line, in display columns.
    fn max_line_width(&self) -> usize {
        self.max_width.unwrap_or_else(|| self.content.width())
    }

    /// The rows this preview is drawn on at `width` columns.
    fn rows_at(&self, width: u16) -> RowMap {
        if !self.wrap {
            return RowMap::PerLine(self.content.lines.len());
        }
        let marked = self
            .line_select
            .as_ref()
            .and_then(LineSelectView::marked_lines);
        let index = match &self.wrap_index {
            Some(index) if index.fits(width, marked) => Arc::clone(index),
            _ => Arc::new(WrapIndex::new(&self.content.lines, width, marked)),
        };
        RowMap::Wrapped(index)
    }
}

/// The measured drawable text interiors from one Presenter frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewViewports {
    pub active: (u16, u16),
    pub pinned: Option<(u16, u16)>,
}

/// Everything the Presenter needs to draw one frame. Built by the Session Controller from
/// the Tree Model (nodes + selection), Content Renderer (content + notices), and session
/// focus. Geometry is taken from the live frame area.
pub struct ViewState {
    /// Visible tree rows, in display order.
    pub nodes: Vec<Node>,
    /// Index into `nodes` of the selected row.
    pub selected: usize,
    /// The tree-selected preview. It remains the sole target for active-only interaction.
    pub active: PreviewProjection,
    /// A frozen preview when a pin exists. `None` keeps the no-pin layout byte-for-byte unchanged.
    pub pinned: Option<PreviewProjection>,
    /// Which column has focus.
    pub focus: Focus,
    /// The tree's vertical scroll offset from the LAST drawn frame (first visible node index),
    /// carried back via [`PaneGeometry::tree_scroll`]. The Presenter scrolls *minimally* from it
    /// so selecting a row already in view (e.g. a mouse click) never jumps the viewport (#45). `0`
    /// on the first frame and whenever every node fits.
    pub tree_scroll: u16,
    /// The tree's horizontal scroll offset, in columns — so a deeply-nested or long file name can
    /// be read sideways when it overflows the tree column. Driven by the `H`/`L` keys, the
    /// horizontal wheel, and by dragging the tree's horizontal scrollbar (the `←`/`→` keys are
    /// expand/collapse in the tree). The Presenter clamps it to the widest row at draw, so it can
    /// never over-scroll.
    pub tree_hscroll: u16,
    /// The pinned preview's share of the preview area (20–80). Ignored while no pin exists.
    pub preview_split_pct: u16,
    /// The tree column's share of the width, as a percentage (the content pane takes the
    /// rest). Adjustable from the keyboard; used only in the wide two-column layout.
    pub split_pct: u16,
    /// Which side of the content pane the tree is drawn on (the `tree_position` config key).
    /// Used only in the wide two-column layout; the narrow single-column layout ignores it.
    pub tree_position: crate::config::TreePosition,
    /// The maximum tree width in character columns (the `tree_max_cols` config key). The tree is
    /// drawn at `min(split_pct% of the pane, tree_max_cols)`, so on a very wide pane it stops
    /// growing instead of over-allocating. Used only in the wide two-column layout.
    pub tree_max_cols: u16,
    /// Whether the user has resized the split by hand this session (a divider drag or the
    /// grow/shrink keys). While `false`, `tree_max_cols` caps the tree; once `true` the cap is
    /// lifted so an explicit resize is honoured exactly (otherwise the resize would look frozen on a
    /// wide, capped pane).
    pub split_manual: bool,
    /// Hide the tree and let the content pane fill the whole frame (the `z` zoom toggle).
    /// Overrides the split — and the narrow-layout focus rule — to draw content only.
    pub zoomed: bool,
    /// When `Some`, one remote-notice status row is drawn across the bottom of the frame (the
    /// columns take the remaining rows). `None` reserves no row and leaves the layout unchanged.
    pub remote_notice_status: Option<String>,
    /// When `Some`, the worktree picker overlay is drawn on top of the two columns (AC-1, AC-5).
    /// `None` ⇒ no overlay.
    pub picker: Option<PickerView>,
    /// When `Some`, the go-to-file finder overlay is drawn on top of the columns (AC-1).
    /// `None` ⇒ no overlay.
    pub finder: Option<FinderView>,
    /// Number of session-only annotations for the current root. A nonzero count is shown as a
    /// content-border status chip when it fits opposite the persistent help hint.
    pub annotation_count: usize,
    /// Owned annotation-overview draw model, or `None` while that modal is closed.
    pub annotation_overview: Option<AnnotationOverviewView>,
    /// Owned add/edit annotation draw model, or `None` while that modal is closed.
    pub annotation_editor: Option<AnnotationEditorView>,
    /// Owned discard-confirm draw model, or `None` while that modal is closed.
    pub discard_confirm: Option<DiscardConfirmView>,
    /// Owned file/source-line indicator projection for the current root and applied content.
    pub annotation_indicators: AnnotationIndicatorsView,
    /// When `Some`, a one-row prompt is drawn across the very bottom of the viewer showing the active
    /// in-file-nav prompt (e.g. `Go to line: 42`). `None` ⇒ no prompt open. The Controller builds the
    /// display string (label + buffer) so the Presenter stays mode-agnostic. (AC-1)
    pub prompt: Option<String>,
    /// The tree root's directory basename (e.g. `"herdr-plugin"`), shown as the tree column's
    /// top-border title so the user can see *which* directory the tree is rooted at — mirroring
    /// how the content pane titles itself from the selected node. Truncated with an ellipsis if
    /// it would overflow the column; the Presenter falls back to "Files" when it is empty.
    pub root_name: String,
    /// The current git branch (e.g. `"main"`, `"feat/x"`), shown on the tree column's bottom
    /// border. `None` outside a git repo or on a detached HEAD — in which case the bottom title is
    /// omitted entirely rather than showing a blank/placeholder branch (degrade gracefully).
    pub branch: Option<String>,
    /// The worktree basename to disambiguate the pinned snapshot's origin, set only when the pin
    /// was captured in a DIFFERENT worktree than the one currently viewed (AC-12). `None` in the
    /// common same-worktree case, where the branch alone identifies the origin and a repeated
    /// basename would be noise. Decided in the controller because only it holds both full root
    /// paths: two worktrees can share a basename, so the comparison cannot be made from this label.
    pub pinned_foreign_root: Option<String>,
    /// When `Some`, the in-app help overlay is drawn on top of everything else (AC-1, AC-5).
    /// `None` ⇒ no overlay. Drawn last in [`draw`] so it sits above the picker and finder.
    pub help: Option<HelpView>,
}

/// The worktree picker's draw model (an owned snapshot of the controller's picker state, so
/// the Presenter stays borrow-free). Built by the Session Controller's `view_state()`.
pub struct PickerView {
    /// The worktree rows, in display order.
    pub rows: Vec<PickerRowView>,
    /// Index into `rows` of the highlighted row.
    pub cursor: usize,
    /// Raw horizontal scroll offset (columns) carried from the controller. The Presenter clamps
    /// it to the live inner width at draw, so it can never over-scroll past the widest row.
    pub hscroll: u16,
}

/// One worktree row in the picker overlay.
pub struct PickerRowView {
    /// The worktree's path (displayed, sanitized for control bytes — AC-27).
    pub path: String,
    /// The branch name, or `None` when HEAD is detached.
    pub branch: Option<String>,
    /// `true` when HEAD is detached (no branch) — shown as a detached marker, never an empty
    /// branch (AC-2).
    pub detached: bool,
    /// `true` when this is the worktree the viewer is currently rooted at — rendered as a leading
    /// "current" marker, distinct from the selection cursor (AC-18).
    pub is_current: bool,
    /// The hosting agent's status (e.g. `"working"`), or `None` when the worktree's workspace
    /// hosts no real agent. Rendered as a small trailing badge, colored by status (AC-19).
    pub agent: Option<String>,
}

/// Search-highlight overlay for the content pane: the matches in the displayed content and which
/// one is current. Carried in [`ViewState`] so the Presenter overlays them via
/// [`crate::highlight::apply`]. Built by the Session Controller's `view_state()` from
/// `self.search: Option<SearchState>`.
///
/// The Presenter uses this purely for rendering — it overlays the highlight onto `content` lines
/// at draw time and never mutates any state (AC-N1, constitution read-only).
#[derive(Clone)]
pub struct ContentSearch {
    /// The matches to highlight, in document order.
    pub matches: Vec<crate::search::Match>,
    /// Index into `matches` of the current (most recently navigated) match — rendered with
    /// [`crate::highlight::CURRENT_HIGHLIGHT`] rather than the regular [`crate::highlight::HIGHLIGHT`].
    pub current: usize,
}

/// Line-select overlay for the content pane: the marker line + the selection range to emphasize
/// while the copy-line-reference modal is active (AC-1, AC-7). Carried in [`ViewState`] so the
/// Presenter overlays a per-LINE style (mirroring [`ContentSearch`]), never mutating the content
/// text. Built by the Session Controller's `view_state()` from `self.modal.line_select()`.
///
/// All three fields are **1-based source-line indices**. The Presenter draws a marker caret +
/// [`crate::highlight::CURRENT_HIGHLIGHT`] on the `marker` line and a selection bar +
/// [`crate::highlight::HIGHLIGHT`] across `[start, end]`; lines scrolled off-screen are simply not
/// drawn (the `Paragraph` scroll offset clips them — the state stays whole).
#[derive(Clone)]
pub struct LineSelectView {
    /// The marker (cursor) line — where `Enter` will anchor the reference. Rendered with a distinct
    /// caret + the stronger current-match emphasis so the user sees exactly which line is active.
    /// Ignored when [`passive`](Self::passive) is true.
    pub marker: usize,
    /// The ascending selection start (inclusive), 1-based.
    pub start: usize,
    /// The ascending selection end (inclusive), 1-based.
    pub end: usize,
    /// The character-granular selection (a mouse drag), or `None` for a whole-line (keyboard)
    /// selection. When `Some`, the overlay highlights only the selected characters on the boundary
    /// lines (and the full code of any interior line) instead of the whole `[start, end]` rows.
    /// Ignored when [`passive`](Self::passive) is true.
    pub char_sel: Option<CharSelView>,
    /// When true, paint only a soft whole-line highlight on `[start, end]` (no ▶/│ gutter, no key
    /// modal). Used for a launch open-target range flash so the range is visible without looking
    /// like active line-select mode.
    pub passive: bool,
}

impl LineSelectView {
    /// The lines that get a glyph in the overlay's own column, or `None` when it draws no column.
    fn marked_lines(&self) -> Option<MarkedLines> {
        (!self.passive).then_some(MarkedLines {
            marker: self.marker,
            start: self.start,
            end: self.end,
        })
    }
}

/// A character-granular selection for the line-select overlay. `*_col` are char carets into the
/// displayed line (gutter included), ordered ascending by `(line, col)`; `gutter` is the leading
/// gutter width so continuation lines start their highlight at the code, not the line number.
#[derive(Clone)]
pub struct CharSelView {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub gutter: usize,
}

/// Which feature is drawing the shared finder-shaped popup. Only the title and the empty-query
/// placeholder differ; rows, scrolling, the status chip, and the footer are shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinderKind {
    /// The `f` go-to-file fuzzy path finder.
    File,
    /// The `s` project-content search, labelled with the `i` scope captured when it opened.
    ProjectContent { include_ignored: bool },
}

/// The finder overlay's draw model (an owned snapshot of the controller's finder state).
/// Built by the Session Controller's `view_state()`.
pub struct FinderView {
    /// Which popup this is (go-to-file or project-content search).
    pub kind: FinderKind,
    /// The current query text drawn on the input line.
    pub query: String,
    /// Matched root-relative paths, ranked best-first. Empty when the query is empty (AC-2).
    pub matches: crate::finder::FinderMatches,
    /// Index into `matches` of the highlighted row.
    pub cursor: usize,
    /// Raw horizontal scroll offset (columns) for the result rows. The Presenter clamps it to
    /// `max_row_width − inner_width` at draw so it can never over-scroll. The query line is
    /// NOT scrolled; this affects only the match rows.
    pub hscroll: u16,
    /// Background work feedback; absent when current results are ready.
    pub status: Option<String>,
}

/// Owned, typed persistent-indicator projection for the pure Presenter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnotationIndicatorsView {
    /// Absolute tree-file paths with one or more annotations (visible or currently collapsed).
    pub annotated_files: std::collections::BTreeSet<std::path::PathBuf>,
    /// Whether the applied display has one or more annotations.
    pub displayed_file_annotated: bool,
    /// Sorted, merged source-line ranges for the applied source-mapped file.
    pub displayed_line_ranges: Vec<LineRange>,
}

/// Owned, typed target projection shared by annotation rows and the editor overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationTargetView {
    pub path: std::path::PathBuf,
    pub lines: Option<LineRange>,
}

/// One annotation-overview row. The Presenter, not the Controller, formats the target and row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationRowView {
    pub target: AnnotationTargetView,
    pub note: String,
}

/// Owned annotation-overview draw model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationOverviewView {
    pub rows: Vec<AnnotationRowView>,
    pub cursor: usize,
}

/// Whether the annotation editor is adding or editing a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationEditorKind {
    Add,
    Edit,
}

/// Owned annotation-editor draw model. `cursor` is a UTF-8 byte offset in `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationEditorView {
    pub kind: AnnotationEditorKind,
    pub target: AnnotationTargetView,
    pub text: String,
    pub cursor: usize,
    pub error: Option<String>,
}

/// Owned discard-confirm draw model: the session-only annotations the pending action would discard,
/// in the same deterministic order (and the same row shape) the overview lists them in, plus the
/// verb and proceed key naming that action (`quit`/`q`, `switch`/`⏎`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardConfirmView {
    pub rows: Vec<AnnotationRowView>,
    pub verb: &'static str,
    pub proceed_key: &'static str,
}

/// The help overlay's draw model — an owned, borrow-free snapshot of the controller's
/// [`crate::help::HelpState`], so the Presenter holds no reference into the controller (exactly
/// like [`FinderView`]/[`PickerView`]). Built by the Session Controller's `view_state()`.
pub struct HelpView {
    /// The index of the active section in `labels` — rendered with the active-tab indicator (AC-5).
    pub active: usize,
    /// The section labels (the tab row), in controller-defined order.
    pub labels: Vec<String>,
    /// The active section's prerendered body (an owned clone, so the Presenter stays borrow-free).
    /// Drawn via [`Paragraph::scroll`] so a tall changelog can be read with the scrollbar.
    pub body: Text<'static>,
    /// The active section's vertical scroll offset, in **rendered (wrapped) rows** — the body draws
    /// with `Paragraph::wrap`, so `scroll_by` advances rendered rows and `clamp_scroll` bounds the
    /// offset against the wrapped `help_body_rows` (equalling raw lines only when the body doesn't
    /// wrap). The Presenter draws from it; the controller re-clamps the stored offset to the live
    /// measured body height each frame (AC-9).
    pub scroll: u16,
    /// The self-operating key-hints footer (AC-11) — at minimum how to switch sections and how to
    /// close (e.g. `"Tab/←→ switch · Esc/q close"`). Built by the controller so the Presenter stays
    /// mode-agnostic.
    pub hint: String,
    /// Center-align the active body? Set by the controller's `help_view()`: `true` only for the
    /// About section (its short identity lines read better centered), `false` for What's New (whose
    /// rendered changelog stays left-aligned). The Presenter applies it via `Paragraph::alignment`.
    pub center: bool,
}

/// The single-character git-status marker shown beside a tree row (AC-7).
///
/// Files carry their git status letter (`M`/`A`/`D`/`?`); a directory containing any change carries
/// `●` so the "dirty directory" state is distinguishable with color stripped — previously it was
/// color-only (LightRed) and lost to a colorblind user or a non-default theme. A clean directory
/// and a clean file both show a blank, so the column stays aligned across clean and dirty rows.
fn status_marker(node: &Node) -> char {
    match node.kind {
        NodeKind::Dir if node.dir_dirty => '●',
        NodeKind::File => match node.status {
            Some(Status::Modified) => 'M',
            Some(Status::Added) => 'A',
            Some(Status::Deleted) => 'D',
            Some(Status::Untracked) => '?',
            None => ' ',
        },
        _ => ' ',
    }
}

/// The display name of a node — its explicit label when it carries one (a compacted directory
/// chain, `src/main/java`), else its final path component, or the whole path for a root.
fn node_name(node: &Node) -> std::borrow::Cow<'_, str> {
    if let Some(label) = &node.label {
        return label.into();
    }
    node.path
        .file_name()
        .unwrap_or(node.path.as_os_str())
        .to_string_lossy()
}

/// Truncate a border title to fit a bordered block of outer width `area_width`, replacing the
/// tail with an ellipsis (`…`) when it would overflow. The interior is the outer width minus the
/// two border columns; we keep one further column of slack so the title never butts flush against
/// the corner glyph and risk pushing the border out. A title that already fits is returned
/// unchanged; a degenerate (tiny) width yields an empty string rather than a broken border.
fn truncate_title(s: &str, area_width: u16) -> String {
    // Interior width inside the two borders, minus a one-column slack so the title can't reach the
    // far corner. Saturating throughout so a 0/1/2-wide area can never underflow.
    let budget = area_width.saturating_sub(2).saturating_sub(1) as usize;
    if budget == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= budget {
        return s.to_string();
    }
    // Reserve one column for the ellipsis, so the visible result is `budget` columns total.
    let keep = budget.saturating_sub(1);
    let mut out: String = chars[..keep].iter().collect();
    out.push('…');
    out
}

/// Truncate a border title to fit a bordered block of outer width `area_width`, replacing the
/// MIDDLE with an ellipsis so BOTH ends stay visible (e.g. `fix/tree…r-hscroll`). Used for the
/// branch, where the distinctive parts are the `prefix/` and the trailing feature name — tail
/// truncation (`fix/tree-and-pi…`) would hide the latter. Same budget rule as [`truncate_title`]:
/// the interior width minus the two borders and a one-column slack. The tail gets the extra column
/// on an odd budget (the trailing feature name is usually the most distinctive part of a branch).
fn truncate_middle(s: &str, area_width: u16) -> String {
    let budget = area_width.saturating_sub(2).saturating_sub(1) as usize;
    if budget == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= budget {
        return s.to_string();
    }
    // Reserve one column for the ellipsis; split the remainder head/tail, tail favored on an odd budget.
    let keep = budget.saturating_sub(1);
    let head_len = keep / 2;
    let tail_len = keep - head_len;
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{head}…{tail}")
}

/// The status color for a tree row: changes (modified / deleted) are light red, new files
/// (added / untracked) light green, and a directory containing any change is light red.
/// Clean rows take the default foreground.
fn row_color(node: &Node) -> Option<Color> {
    match node.kind {
        NodeKind::Dir => node.dir_dirty.then_some(Color::LightRed),
        NodeKind::File => match node.status {
            Some(Status::Modified | Status::Deleted) => Some(Color::LightRed),
            Some(Status::Added | Status::Untracked) => Some(Color::LightGreen),
            None => None,
        },
    }
}

/// The widest visible tree row, in display columns — drives the tree's horizontal scrollbar and
/// the controller's horizontal-scroll clamp.
fn tree_rows_max_width(nodes: &[Node]) -> usize {
    nodes.iter().map(tree_row_width).max().unwrap_or(0)
}

/// The columns [`tree_row`] takes for `node`, without building the row: every row is measured each
/// frame but only those on screen are drawn. Selection and annotation change no widths.
fn tree_row_width(node: &Node) -> usize {
    let name = node_name(node);
    let name_width = if name.is_ascii() {
        name.bytes().filter(|b| !b.is_ascii_control()).count()
    } else {
        Line::raw(sanitize_control(&name)).width()
    };
    // Git marker, annotation marker, indent, glyph, name.
    2 + 2 * node.depth + 2 + name_width
}

/// Persistent annotation styling is background-only so delegated syntax/git foregrounds survive.
const ANNOTATION_STYLE: Style = Style::new().bg(Color::DarkGray);

/// Render one tree row: `<git><annotation><indent><glyph><name>`. The annotation marker replaces
/// the reserved blank prefix cell, so git coexistence and row geometry stay unchanged.
///
/// A file's glyph is two BLANKS, not an empty string. The expand arrow is two columns wide, so
/// without that placeholder a file's name starts two columns left of where a directory's name
/// starts at the same depth — which puts a file at depth `d+1` in exactly the column of its parent
/// directory at depth `d`, and puts a top-level file two columns left of the directory it sits
/// beside. Reserving the width makes the column a node's name starts in a true function of its
/// depth, so siblings line up and a child is always one level in from its parent.
fn tree_row(node: &Node, selected: bool, annotated: bool) -> Line<'static> {
    let glyph = match node.kind {
        NodeKind::Dir if node.expanded => "▾ ",
        NodeKind::Dir => "▸ ",
        NodeKind::File => "  ",
    };
    let annotated = annotated && node.kind == NodeKind::File;
    let mut row_style = Style::new();
    if let Some(color) = row_color(node) {
        row_style = row_style.fg(color);
    }
    if selected {
        row_style = row_style.add_modifier(Modifier::REVERSED);
    }
    let prefix = format!(
        "{}{}{}{}",
        status_marker(node),
        if annotated { '@' } else { ' ' },
        "  ".repeat(node.depth),
        glyph,
    );
    let name_style = if annotated && !selected {
        row_style.patch(ANNOTATION_STYLE)
    } else {
        row_style
    };
    let mut spans = vec![Span::styled(prefix, row_style)];
    let name = sanitize_control(&node_name(node));
    // A compacted chain row (`src/main/java`) folds away the indentation that used to signal depth,
    // so the row needs its own anchor: draw the leading segments DIM and the last one at full
    // weight. The eye then lands on the directory the row actually leads into, with the path it
    // came through as context. Only a labelled row splits — an ordinary name has no separator to
    // split on, and its `label` is `None`, so every other row keeps exactly one span.
    match node.label.is_some().then(|| name.rfind('/')).flatten() {
        Some(cut) => {
            let (head, tail) = name.split_at(cut + 1);
            spans.push(Span::styled(
                head.to_string(),
                name_style.add_modifier(Modifier::DIM),
            ));
            spans.push(Span::styled(tail.to_string(), name_style));
        }
        None => spans.push(Span::styled(name, name_style)),
    }
    Line::from(spans)
}

/// Build a [`ScrollbarState`] that places the thumb correctly for a **scroll offset** (not a list
/// selection). ratatui's thumb reaches the track end only at `position == content_length - 1`,
/// while a scroll offset maxes at `total - viewport` — so model the scroll range as its
/// `(max_scroll + 1)` distinct offsets (`content_length = total - viewport + 1`, positions
/// `0..=max_scroll`) and set `viewport_content_length` so the thumb is sized to the visible
/// fraction (`viewport / total`). The thumb then sits at the top at offset 0 and reaches the
/// bottom at the last offset (fixes the "thumb never reaches the end" misreport). Caller guarantees
/// `total > viewport`.
fn scrollbar_state(total: usize, pos: usize, viewport: usize) -> ScrollbarState {
    let content_length = total - viewport + 1;
    ScrollbarState::new(content_length)
        .position(pos.min(content_length - 1))
        .viewport_content_length(viewport)
}

// The scrollbars sit INSIDE the pane (a reserved gutter column / row, one cell off the text — see
// `bar_layout`). They are THUMB-ONLY (no track line): a half-block thumb (`▐` vertical, `▄`
// horizontal) floats in an otherwise-blank gutter, so there's no extra line running beside the
// border / above the row.
const VSCROLL_THUMB: &str = "▐";
const HSCROLL_THUMB: &str = "▄";

/// Lay out a pane interior `inner` with the scrollbars drawn *inside* it (not on the border):
/// reserve the rightmost column for a vertical bar with a one-column gap before it, and/or the
/// bottom row for a horizontal bar with a one-row gap above it. Returns the (shrunk) text rect and
/// each bar's 1-cell track. The gap keeps the bar off the text; the two bars never overlap (the
/// vbar spans only the text rows, the hbar only the text columns), leaving the inner corner blank.
fn bar_layout(inner: Rect, vbar: bool, hbar: bool) -> (Rect, Option<Rect>, Option<Rect>) {
    let text = Rect {
        x: inner.x,
        y: inner.y,
        width: inner
            .width
            .saturating_sub(if vbar { SCROLLBAR_COLUMNS } else { 0 }),
        height: inner
            .height
            .saturating_sub(if hbar { SIDEWAYS_BAR_ROWS } else { 0 }),
    };
    let vbar_rect = (vbar && inner.width > 0).then(|| Rect {
        x: inner.x + inner.width - 1,
        y: inner.y,
        width: 1,
        height: text.height.max(1),
    });
    let hbar_rect = (hbar && inner.height > 0).then(|| Rect {
        x: inner.x,
        y: inner.y + inner.height - 1,
        width: text.width.max(1),
        height: 1,
    });
    (text, vbar_rect, hbar_rect)
}

/// Draw a vertical scrollbar into `track` (a 1-column rect inside the pane), only when the content
/// overflows (`total > viewport`). Thumb-only: no track line or arrow glyphs, just the thumb in an
/// otherwise-blank gutter. No-op when everything fits — "a scrollbar only where there is something
/// to be moved".
fn draw_vscrollbar(frame: &mut Frame, track: Rect, total: usize, pos: usize, viewport: usize) {
    if viewport == 0 || total <= viewport {
        return;
    }
    let mut sb = scrollbar_state(total, pos, viewport);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(None)
            .thumb_symbol(VSCROLL_THUMB),
        track,
        &mut sb,
    );
}

/// Draw a horizontal scrollbar into `track` (a 1-row rect inside the pane), only when the content
/// is wider than it (`total > viewport`). Thumb-only: no track line or arrow glyphs.
fn draw_hscrollbar(frame: &mut Frame, track: Rect, total: usize, pos: usize, viewport: usize) {
    if viewport == 0 || total <= viewport {
        return;
    }
    let mut sb = scrollbar_state(total, pos, viewport);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::HorizontalBottom)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(None)
            .thumb_symbol(HSCROLL_THUMB),
        track,
        &mut sb,
    );
}

/// The tree interior split into the text rect + optional in-pane scrollbar tracks. Overflow is
/// decided against the *reserved* space — a vbar steals width that can then require an hbar, and an
/// hbar steals height that can require a vbar — so a two-pass check settles which bars are needed.
/// Shared by [`draw_tree`] and [`geometry`] so the drawn layout and the hit-test geometry agree.
fn tree_bars(
    inner: Rect,
    nodes_len: usize,
    max_row_width: usize,
) -> (Rect, Option<Rect>, Option<Rect>) {
    let v0 = nodes_len > inner.height as usize;
    let h0 = max_row_width > inner.width as usize;
    let needs_v = nodes_len > inner.height.saturating_sub(if h0 { 2 } else { 0 }) as usize;
    let needs_h = max_row_width > inner.width.saturating_sub(if v0 { 2 } else { 0 }) as usize;
    bar_layout(inner, needs_v, needs_h)
}

/// Total rows the notice strip occupies: the persistent notices plus the optional flash line.
/// Used by both [`draw_content`] and [`geometry`] so the drawn strip and the hit-test geometry
/// reserve the same rows.
fn notice_strip_len(preview: &PreviewProjection) -> usize {
    preview.notices.len() + usize::from(preview.flash.is_some())
}

/// Split the content block interior into the notices strip (top) and the content area (below it,
/// where the file + its scrollbars are drawn). Shared by [`draw_content`] and [`geometry`].
fn content_notice_split(inner: Rect, notices_len: usize) -> (Rect, Rect) {
    let max_notices = inner.height.saturating_sub(1).min(notices_len as u16);
    let parts =
        Layout::vertical([Constraint::Length(max_notices), Constraint::Min(0)]).split(inner);
    (parts[0], parts[1])
}

/// The content area split into the text rect + optional in-pane scrollbar tracks. `total_rows` is
/// the RENDERED row count (wrapped rows under `wrap`, raw lines otherwise) — so the vertical bar
/// appears whenever the file truly overflows, including a few long lines that wrap past the
/// viewport. `max_line_width` is the widest raw line; under `wrap` there is no horizontal overflow.
/// Two-pass like [`tree_bars`]. Shared by [`draw_content`] and [`geometry`].
fn content_bars(
    content_area: Rect,
    total_rows: usize,
    max_line_width: usize,
    wrap: bool,
) -> (Rect, Option<Rect>, Option<Rect>) {
    let max_w = if wrap { 0 } else { max_line_width };
    let v0 = total_rows > content_area.height as usize;
    let h0 = max_w > content_area.width as usize;
    let needs_v = total_rows > content_area.height.saturating_sub(if h0 { 2 } else { 0 }) as usize;
    let needs_h = max_w > content_area.width.saturating_sub(if v0 { 2 } else { 0 }) as usize;
    bar_layout(content_area, needs_v, needs_h)
}

/// The columns a vertical scrollbar takes from the text beside it, gap included.
pub(crate) const SCROLLBAR_COLUMNS: u16 = 2;
/// The columns [`PreviewProjection::pad_left`] takes from the content pane's text.
pub(crate) const LEFT_GAP_COLUMNS: u16 = 1;

/// The rows a horizontal scrollbar takes from the text above it, gap included.
const SIDEWAYS_BAR_ROWS: u16 = 2;

/// The rows the horizontal scrollbar of such text takes in a content area `width` columns wide.
pub(crate) fn sideways_bar_rows(max_line_width: usize, width: u16, wrap: bool) -> usize {
    let overflows = !wrap && max_line_width > usize::from(width);
    if overflows {
        SIDEWAYS_BAR_ROWS.into()
    } else {
        0
    }
}

/// The width text of `total_rows` rows is drawn at in a content area of `width` by `height`: all of
/// it, or what a vertical scrollbar leaves.
pub(crate) fn content_text_width(
    (width, height): (u16, u16),
    total_rows: usize,
    max_line_width: usize,
    wrap: bool,
) -> u16 {
    let area = Rect::new(0, 0, width, height);
    content_bars(area, total_rows, max_line_width, wrap).0.width
}

/// The gutter glyph on the marker (cursor) line — a caret so the active line is visible even with
/// color stripped (the row also carries [`crate::highlight::CURRENT_HIGHLIGHT`]).
const LINE_SELECT_MARKER: char = '▶';
/// The gutter glyph on the selection rows other than the marker — a bar so the extent of the
/// selection is visible in text (the rows also carry [`crate::highlight::HIGHLIGHT`]).
const LINE_SELECT_BAR: char = '│';

/// Test whether a source line is covered while advancing once through sorted, merged ranges.
fn range_covers(ranges: &[LineRange], range_index: &mut usize, source_line: usize) -> bool {
    while ranges
        .get(*range_index)
        .is_some_and(|range| range.end() < source_line)
    {
        *range_index += 1;
    }
    ranges
        .get(*range_index)
        .is_some_and(|range| range.start() <= source_line && source_line <= range.end())
}

/// Patch the persistent annotation background onto covered source-line spans without changing
/// text, geometry, alignment, or delegated foreground styling. `first` is the 0-based source line
/// `lines` starts at, as for every overlay here.
fn apply_annotation_lines(
    lines: &[Line<'static>],
    first: usize,
    ranges: &[LineRange],
) -> Vec<Line<'static>> {
    let mut range_index = 0;
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if !range_covers(ranges, &mut range_index, first + index + 1) {
                return line.clone();
            }
            Line {
                spans: line
                    .spans
                    .iter()
                    .map(|span| Span {
                        content: span.content.clone(),
                        style: span.style.patch(ANNOTATION_STYLE),
                    })
                    .collect(),
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect()
}

/// Overlay the line-select marker + selection styling onto the content lines (read-only, AC-1/AC-7).
///
/// Mirrors [`crate::highlight::apply`]: for each line of `lines` (which starts at source line
/// `first`, 0-based), prepend a one-column gutter glyph and patch a per-LINE highlight style onto the row so the marker and the
/// selection extent read both with color (the [`crate::highlight`] theme styles) and with color
/// stripped (the caret/bar glyph). The marker line gets the caret + the stronger
/// [`crate::highlight::CURRENT_HIGHLIGHT`]; the other selection rows get the bar +
/// [`crate::highlight::HIGHLIGHT`]; every other row gets a blank gutter and no style so the columns
/// stay aligned. The content text itself is never mutated — spans are cloned, only their style is
/// patched, and lines scrolled off-screen are clipped by the `Paragraph` offset (clamp-to-visible).
fn apply_line_select(
    lines: &[Line<'static>],
    first: usize,
    ls: &LineSelectView,
) -> Vec<Line<'static>> {
    // Passive range flash: highlight only, no ▶/│ gutter and no content column shift — keys stay
    // normal; this is display-only (launch open-target ranges).
    if ls.passive {
        return lines
            .iter()
            .enumerate()
            .map(|(i, line)| {
                let src = first + i + 1;
                if src < ls.start || src > ls.end {
                    return line.clone();
                }
                let style = crate::highlight::HIGHLIGHT;
                let spans = line
                    .spans
                    .iter()
                    .map(|s| Span {
                        content: s.content.clone(),
                        style: s.style.patch(style),
                    })
                    .collect();
                Line {
                    spans,
                    style: line.style,
                    alignment: line.alignment,
                }
            })
            .collect();
    }
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let src = first + i + 1; // 1-based source line
            let is_marker = src == ls.marker;
            let in_range = src >= ls.start && src <= ls.end;
            let (glyph, style) = if is_marker {
                (LINE_SELECT_MARKER, crate::highlight::CURRENT_HIGHLIGHT)
            } else if in_range {
                (LINE_SELECT_BAR, crate::highlight::HIGHLIGHT)
            } else {
                (' ', Style::new())
            };
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::styled(glyph.to_string(), style));
            match &ls.char_sel {
                // Character selection: highlight only the selected chars on this row (the boundary
                // lines get a partial range; interior lines get all of their code). The gutter is
                // never highlighted — continuation lines start at `cs.gutter`.
                Some(cs) if in_range => {
                    let lo = if src == cs.start_line {
                        cs.start_col.max(cs.gutter)
                    } else {
                        cs.gutter
                    };
                    let hi = if src == cs.end_line {
                        cs.end_col
                    } else {
                        usize::MAX // to end of line for an interior row
                    };
                    spans.extend(patch_char_range(
                        &line.spans,
                        lo,
                        hi,
                        crate::highlight::HIGHLIGHT,
                    ));
                }
                // Whole-line (keyboard) selection, or a row outside the selection: the original
                // per-line style patch.
                _ => {
                    for s in &line.spans {
                        let patched = if is_marker || in_range {
                            s.style.patch(style)
                        } else {
                            s.style
                        };
                        spans.push(Span {
                            content: s.content.clone(),
                            style: patched,
                        });
                    }
                }
            }
            Line {
                spans,
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect()
}

/// Overlay an ambient character selection — the gutter-less counterpart of [`apply_line_select`]'s
/// character branch: it re-styles the selected chars with [`crate::highlight::HIGHLIGHT`] but
/// prepends NO ▶/│ glyph and no whole-row style, so the content does not shift. Boundary rows are
/// partial (`start_col`..`end_col`, clamped past the gutter); interior rows run to end-of-line.
/// Preserves the line count so the row layout stays valid.
fn apply_char_selection(
    lines: &[Line<'static>],
    first: usize,
    cs: &CharSelView,
) -> Vec<Line<'static>> {
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let src = first + i + 1; // 1-based source line
            if src < cs.start_line || src > cs.end_line {
                return line.clone();
            }
            let lo = if src == cs.start_line {
                cs.start_col.max(cs.gutter)
            } else {
                cs.gutter
            };
            let hi = if src == cs.end_line {
                cs.end_col
            } else {
                usize::MAX // to end of line for an interior row
            };
            Line {
                spans: patch_char_range(&line.spans, lo, hi, crate::highlight::HIGHLIGHT),
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect()
}

/// Rebuild `spans` so the chars at 0-based char indices `[lo, hi)` carry `style` (patched onto
/// their existing style) and every other char keeps its own, splitting spans at the range
/// boundaries. A range that begins or ends inside a grapheme is widened to all of it, so the line
/// takes the columns it takes without the style. Char-indexed (not byte- or column-indexed) to match
/// the caret coordinates the controller produces.
fn patch_char_range(
    spans: &[Span<'static>],
    lo: usize,
    hi: usize,
    style: Style,
) -> Vec<Span<'static>> {
    let line_chars = || spans.iter().flat_map(|span| span.content.chars());
    let start: usize = line_chars().take(lo).map(char::len_utf8).sum();
    let len: usize = line_chars()
        .skip(lo)
        .take(hi.saturating_sub(lo))
        .map(char::len_utf8)
        .sum();
    let mut range = start..start + len;
    crate::text_layout::widen_to_graphemes(spans, std::slice::from_mut(&mut range));
    if range.start >= range.end {
        return spans.to_vec(); // cut nowhere, as a cut inside an emoji would draw it in parts
    }

    let mut out: Vec<Span<'static>> = Vec::with_capacity(spans.len() + 2);
    let mut offset = 0usize;
    for s in spans {
        let text = s.content.as_ref();
        let start = range.start.saturating_sub(offset).min(text.len());
        let end = range.end.saturating_sub(offset).min(text.len());
        for (part, selected) in [
            (&text[..start], false),
            (&text[start..end], true),
            (&text[end..], false),
        ] {
            if !part.is_empty() {
                out.push(styled_run(part, s.style, selected, style));
            }
        }
        offset += text.len();
    }
    out
}

/// A span for one run of chars: the base style, patched with `style` when the run is `selected`.
fn styled_run(text: &str, base: Style, selected: bool, style: Style) -> Span<'static> {
    let s = if selected { base.patch(style) } else { base };
    Span::styled(text.to_string(), s)
}

fn blank_annotation_style(source_line: usize, preview: &PreviewProjection) -> Style {
    if let Some(line_select) = &preview.line_select {
        if source_line == line_select.marker {
            return ANNOTATION_STYLE.patch(crate::highlight::CURRENT_HIGHLIGHT);
        }
        if source_line >= line_select.start && source_line <= line_select.end {
            return ANNOTATION_STYLE.patch(crate::highlight::HIGHLIGHT);
        }
    } else if preview.selection.as_ref().is_some_and(|selection| {
        source_line >= selection.start_line && source_line <= selection.end_line
    }) {
        return ANNOTATION_STYLE.patch(crate::highlight::HIGHLIGHT);
    }
    ANNOTATION_STYLE
}

/// Overlay the search matches that fall on `lines`, which start at 0-based source line `first`.
/// Matches are in document order, so the ones on screen are one run of them.
fn apply_search(
    lines: &[Line<'static>],
    first: usize,
    search: &ContentSearch,
) -> Vec<Line<'static>> {
    let from = search.matches.partition_point(|m| m.line < first);
    let to = search
        .matches
        .partition_point(|m| m.line < first + lines.len());
    let visible: Vec<_> = search.matches[from..to]
        .iter()
        .map(|m| crate::search::Match {
            line: m.line - first,
            ..*m
        })
        .collect();
    // A current match above the window has no place in it: no match has the index `usize::MAX`.
    let current = search.current.checked_sub(from).unwrap_or(usize::MAX);
    crate::highlight::apply(lines, &visible, current)
}

/// The source lines that show between `scroll` and `scroll + height`, and how many wrapped rows of
/// the first one are scrolled off above it.
fn visible_lines(rows: &RowMap, lines: usize, scroll: u16, height: u16) -> (Range<usize>, u16) {
    let (first, skipped) = rows.locate(scroll as usize);
    let (last, _) = rows.locate(scroll as usize + usize::from(height).max(1) - 1);
    let first = first.min(lines);
    let end = (last + 1).clamp(first, lines);
    // `skipped` is at most `scroll`, so it fits.
    (first..end, skipped as u16)
}

/// Patch one bounded visible cell for each annotated source line whose rendered width is zero.
/// Paragraph deliberately leaves those rows textually empty; this post-render pass supplies the
/// persistent background without padding content or changing wrap/search/mouse geometry.
fn draw_blank_annotation_cells(
    frame: &mut Frame,
    text: Rect,
    preview: &PreviewProjection,
    ranges: &[LineRange],
    rows: &RowMap,
    visible: Range<usize>,
) {
    let mut range_index = 0usize;
    for index in visible {
        if !range_covers(ranges, &mut range_index, index + 1)
            || preview.content.lines[index].width() != 0
        {
            continue;
        }
        let Some(y_offset) = rows.row_of(index).checked_sub(preview.scroll as usize) else {
            continue;
        };
        if y_offset >= text.height as usize {
            continue;
        }
        let position = Position::new(text.x, text.y + y_offset as u16);
        if let Some(cell) = frame.buffer_mut().cell_mut(position) {
            cell.set_style(blank_annotation_style(index + 1, preview));
        }
    }
}

/// Border style for a column — highlighted when it holds focus.
fn border_style(focused: bool) -> Style {
    if focused {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::DarkGray)
    }
}

/// Draw the left column: the bordered file tree.
fn draw_tree(frame: &mut Frame, area: Rect, state: &ViewState) {
    // Top title = the root directory basename (mirroring how the content pane titles itself from
    // the selected node), sanitized (a repo dir name is untrusted, AC-27) and truncated to the
    // column so a long name can't break the border. Fall back to "Files" only when it is empty.
    let name = sanitize_control(&state.root_name);
    let title = if name.is_empty() {
        "Files".to_string()
    } else {
        truncate_title(&name, area.width)
    };
    let mut block = Block::bordered()
        .title(title)
        .border_style(border_style(state.focus == Focus::Tree));
    // Bottom title = the current git branch, when in a repo on a real branch. Omitted entirely
    // (no `title_bottom`) outside a repo or on a detached HEAD, so the border degrades cleanly
    // rather than showing a blank/placeholder branch. Sanitized + truncated like the top title.
    if let Some(branch) = &state.branch {
        // Middle-ellipsis (not tail) so a long branch keeps both its `prefix/` and trailing feature
        // name visible when the tree column is narrow.
        block = block.title_bottom(truncate_middle(&sanitize_control(branch), area.width));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Reserve an in-pane gutter for whichever scrollbars are needed, then render the rows into the
    // (possibly shrunk) text rect. The vertical offset scrolls minimally from last frame's offset
    // (#45) so selecting a row already in view doesn't jump the viewport; the horizontal offset
    // lets long / deeply-nested rows be read sideways (`H`/`L` scroll the tree; ←/→ are
    // expand/collapse in the tree).
    // `geometry` recomputes the SAME layout + offset, so hit-testing agrees with what is drawn.
    let max_width = tree_rows_max_width(&state.nodes);
    let (text, vbar, hbar) = tree_bars(inner, state.nodes.len(), max_width);
    let offset = sticky_scroll_offset(
        state.selected,
        state.nodes.len(),
        text.height as usize,
        state.tree_scroll as usize,
    );
    let hoff = (state.tree_hscroll as usize).min(max_width.saturating_sub(text.width as usize));
    // Only the rows on screen are built. The offset saturates as `geometry` reports it, so a click
    // still maps to the row drawn there.
    let rows: Vec<Line> = state
        .nodes
        .iter()
        .enumerate()
        .skip(offset.min(u16::MAX as usize))
        .take(text.height as usize)
        .map(|(i, node)| {
            tree_row(
                node,
                i == state.selected,
                state
                    .annotation_indicators
                    .annotated_files
                    .contains(&node.path),
            )
        })
        .collect();
    frame.render_widget(
        Paragraph::new(rows).scroll((0, hoff.min(u16::MAX as usize) as u16)),
        text,
    );
    if let Some(track) = vbar {
        // The tree's vertical thumb tracks the CURSOR (selected index), not the viewport offset —
        // the tree has no independent vertical scroll (its position follows the selection, #45), so
        // dragging the bar scrubs the selection and the thumb must follow it. (The content vbar,
        // which has a real offset, uses that — see `draw_content`.)
        draw_vscrollbar(
            frame,
            track,
            state.nodes.len(),
            state.selected,
            text.height as usize,
        );
    }
    if let Some(track) = hbar {
        draw_hscrollbar(frame, track, max_width, hoff, text.width as usize);
    }
}

/// The content pane's outer block (border + optional left gap), WITHOUT its titles/styles.
/// Shared by [`draw_content`] and [`geometry`] so the drawn text rect and the hit-test geometry
/// inset the border identically. A mismatch would map a content-pane click one column off under
/// the [`PreviewProjection::pad_left`] gap.
fn content_block(preview: &PreviewProjection) -> Block<'static> {
    let block = Block::bordered();
    if preview.pad_left {
        block.padding(Padding::left(LEFT_GAP_COLUMNS))
    } else {
        block
    }
}

/// Draw the right column: a notices strip (if any) above the content pane. Returns the
/// content viewport `(width, height)` so the controller can clamp scrolling to it.
fn draw_content(
    frame: &mut Frame,
    area: Rect,
    state: &ViewState,
    preview: &PreviewProjection,
    active: bool,
    pinned_space_notice: Option<&str>,
) -> (u16, u16) {
    // The title is derived from the DISPLAYED content's file (`PreviewProjection::title`), not the
    // live tree cursor, so it switches in lockstep with the body. The pane never shows a newly
    // selected file's name over the previous file's body while the new render is in flight.
    // `title` is `None` before any file's content has landed (launch, re-root, or a
    // directory/empty selection); in that case fall back to the selected node's name (a directory)
    // or "Content", but only when NO render is in flight, otherwise the fallback would pick up
    // the still-loading selection's name and re-introduce the title-ahead-of-body bug.
    let applied_title = preview.title.is_some();
    let mut title = if let Some(origin) = &preview.origin {
        pinned_origin_title(origin, state.pinned_foreign_root.as_deref())
    } else if let Some(name) = &preview.title {
        sanitize_control(name)
    } else if active && !preview.rendering {
        state
            .nodes
            .get(state.selected)
            .map(|n| sanitize_control(&node_name(n)))
            .unwrap_or_else(|| "Content".to_string())
    } else {
        "Content".to_string()
    };
    if active && applied_title && state.annotation_indicators.displayed_file_annotated {
        title.insert(0, '@');
    }
    // Persistent bottom-border chips: annotation count on the left (only when nonzero and it
    // fits), help on the right. Both ride the border rather than consuming a content row. The
    // annotation chip deliberately names no key because ShowAnnotations is configurable.
    let hint_text = sanitize_control(HELP_HINT);
    let hint = Line::styled(hint_text.clone(), Style::new().fg(Color::Reset)).right_aligned();
    let annotation_chip = (active && state.annotation_count > 0)
        .then(|| sanitize_control(&format!("annotations: {}", state.annotation_count)));
    let chip_fits = annotation_chip.as_ref().is_some_and(|chip| {
        Line::from(chip.as_str()).width() + 1 + Line::from(hint_text.as_str()).width()
            <= area.width.saturating_sub(2) as usize
    });
    let mut block = content_block(preview).title(title);
    if active {
        block = block.title_bottom(hint);
    }
    if chip_fits {
        block = block.title_bottom(Line::styled(
            annotation_chip.expect("checked as present"),
            Style::new().fg(Color::Reset),
        ));
    }
    let focused =
        (active && state.focus == Focus::Content) || (!active && state.focus == Focus::Pinned);
    let block = block.border_style(border_style(focused));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // A notice strip (truncation AC-13, fallback AC-25) sits above the content, bounded so
    // it can never crowd out the file itself; the file + its scrollbars fill the area below it.
    // The self-expiring flash (if any) leads the strip, styled distinctly from a yellow warning
    // (cyan, dimming to gray as it fades) so a status hint never reads as an error.
    let (notices_rect, content_area) = content_notice_split(
        inner,
        notice_strip_len(preview) + usize::from(pinned_space_notice.is_some()),
    );
    if notices_rect.height > 0 {
        let mut notice_lines: Vec<Line> = Vec::new();
        if let Some(flash) = &preview.flash {
            let color = if flash.dim {
                Color::DarkGray
            } else {
                Color::Cyan
            };
            notice_lines.push(Line::styled(
                sanitize_control(&flash.text),
                Style::new().fg(color),
            ));
        }
        notice_lines.extend(
            preview
                .notices
                .iter()
                .map(|n| Line::styled(sanitize_control(n), Style::new().fg(Color::Yellow))),
        );
        if let Some(notice) = pinned_space_notice {
            notice_lines.push(Line::styled(
                sanitize_control(notice),
                Style::new().fg(Color::Yellow),
            ));
        }
        frame.render_widget(Paragraph::new(notice_lines), notices_rect);
    }

    // Reserve an in-pane gutter for whichever scrollbars overflow, then render the file into the
    // (possibly shrunk) text rect. The VERTICAL extent is the controller's rendered row count
    // (`content_rows`) — wrapped rows under wrap, raw lines otherwise — so the bar is correct even
    // for a few long lines that wrap past the viewport. The horizontal bar uses the widest raw line
    // and is suppressed under wrap, where there is nothing to scroll sideways.
    let max_width = preview.max_line_width();
    let (text, vbar, hbar) =
        content_bars(content_area, preview.rows.into(), max_width, preview.wrap);
    // `preview.rows` only decides on the scrollbar. The text and the thumb go by the rows beside it.
    let rows = preview.rows_at(text.width);

    if !text.is_empty() {
        let ranges: &[LineRange] = if active {
            &state.annotation_indicators.displayed_line_ranges
        } else {
            &[]
        };
        draw_content_text(frame, text, preview, &rows, active, ranges);
    }

    if let Some(track) = vbar {
        draw_vscrollbar(
            frame,
            track,
            rows.total().min(u16::MAX.into()),
            preview.scroll as usize,
            text.height as usize,
        );
    }
    if let Some(track) = hbar {
        draw_hscrollbar(
            frame,
            track,
            max_width,
            preview.hscroll as usize,
            text.width as usize,
        );
    }
    (text.width, text.height)
}

/// Draw the preview's text into `text`, building only the source lines that show there.
fn draw_content_text(
    frame: &mut Frame,
    text: Rect,
    preview: &PreviewProjection,
    rows: &RowMap,
    active: bool,
    ranges: &[LineRange],
) {
    let (visible, skipped) = visible_lines(
        rows,
        preview.content.lines.len(),
        preview.scroll,
        text.height,
    );
    let first = visible.start;
    let lines = &preview.content.lines[visible.clone()];

    // Persistent annotation styling is the base. The existing mutually-exclusive active overlay
    // then patches over it: line-select first, ambient selection second, committed search third.
    // Cyan active highlights replace DarkGray; modifier-only current markers retain DarkGray.
    let annotated = (!ranges.is_empty()).then(|| apply_annotation_lines(lines, first, ranges));
    let base = annotated.as_deref().unwrap_or(lines);
    let content_text = if active && let Some(ls) = &preview.line_select {
        Text::from(apply_line_select(base, first, ls))
    } else if active && let Some(cs) = &preview.selection {
        Text::from(apply_char_selection(base, first, cs))
    } else if let Some(search) = &preview.search {
        Text::from(apply_search(base, first, search))
    } else if let Some(annotated) = annotated {
        Text::from(annotated)
    } else {
        Text {
            lines: lines.iter().map(borrow_line).collect(),
            style: preview.content.style,
            alignment: preview.content.alignment,
        }
    };
    let mut content = Paragraph::new(content_text).scroll((skipped, preview.hscroll));
    if preview.wrap {
        content = content.wrap(Wrap { trim: false });
    }
    frame.render_widget(content, text);
    if !ranges.is_empty() {
        draw_blank_annotation_cells(frame, text, preview, ranges, rows, visible);
    }
}

/// The same line without copying its text, which for a minified file can be the whole file.
fn borrow_line<'a>(line: &'a Line<'static>) -> Line<'a> {
    Line {
        spans: line
            .spans
            .iter()
            .map(|span| Span::styled(span.content.as_ref(), span.style))
            .collect(),
        style: line.style,
        alignment: line.alignment,
    }
}

/// The frozen pin's origin identity, kept on its own title so a worktree switch cannot make the
/// reference surface look like it belongs to the active tree. The captured path is deliberately
/// omitted: it led the title and clipped the origin away on a narrow pane, defeating the very
/// distinction AC-12 exists to draw. It remains available through the widen notice and the pinned
/// copy actions.
///
/// The worktree is named only when `foreign_root` says the pin came from another one. A pin from
/// the viewed worktree reads `[branch]`, because repeating the current worktree's own name each
/// time buys no distinction and costs the width that clipped the title in the first place.
fn pinned_origin_title(origin: &PreviewOrigin, foreign_root: Option<&str>) -> String {
    let branch = match origin.branch() {
        crate::preview::BranchState::Named(branch) => sanitize_control(branch),
        crate::preview::BranchState::Detached => "detached".to_string(),
    };
    match foreign_root {
        Some(root) => format!("Pinned: [{} @ {}]", branch, sanitize_control(root)),
        None => format!("Pinned: [{branch}]"),
    }
}

/// Draw the supplied one-row remote-notice status. Reversed (theme-relative) so it reads as a
/// status bar on any terminal palette, sanitized (defense-in-depth, AC-27) and clipped to its row
/// by ratatui.
fn draw_remote_notice_status(frame: &mut Frame, area: Rect, status: &str) {
    let line = Line::styled(
        sanitize_control(status),
        Style::new()
            .add_modifier(Modifier::REVERSED)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_widget(Paragraph::new(line), area);
}

/// Draw the one-row bottom prompt (`Go to line: 42` / later search). Reversed (theme-relative)
/// so it reads as a prompt bar on any palette — previously `Black`-on-`Gray`, which
/// ignored the terminal theme. Sanitized (AC-27), clipped to its row.
fn draw_prompt_line(frame: &mut Frame, area: Rect, prompt: &str) {
    let line = Line::styled(
        sanitize_control(prompt),
        Style::new().add_modifier(Modifier::REVERSED),
    );
    frame.render_widget(Paragraph::new(line), area);
}

fn pinned_space_notice(layout: &PreviewLayout, state: &ViewState) -> Option<String> {
    layout.pinned_hidden_for_space.then(|| {
        let path = state
            .pinned
            .as_ref()
            .and_then(|preview| preview.origin.as_ref())
            .map(|origin| origin.root_relative_path().to_string_lossy().into_owned())
            .unwrap_or_else(|| "preview".to_string());
        format!("Pinned: {path} — widen to view")
    })
}

fn structural_layout(area: Rect, state: &ViewState) -> PreviewLayout {
    layout(LayoutInput {
        area,
        has_prompt: state.prompt.is_some(),
        has_remote_status: state.remote_notice_status.is_some(),
        has_pin: state.pinned.is_some(),
        narrow_shows_tree: state.focus == Focus::Tree,
        tree_hidden: state.zoomed,
        preview_split_pct: state.preview_split_pct,
        tree_split_pct: state.split_pct,
        tree_position: state.tree_position,
        tree_max_cols: state.tree_max_cols,
        tree_split_manual: state.split_manual,
    })
}

/// Hit-test geometry for mouse input, derived from the same split [`draw`] renders.
/// `tree_inner` is the interior where tree rows are drawn — the visible node at screen row
/// `tree_inner.y + r` is index `r + tree_scroll` (the tree scrolls to keep the selection in
/// view, #45). `content_inner` is the content column interior. `divider_x` is the draggable
/// boundary column (wide layout only).
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct PaneGeometry {
    pub area_x: u16,
    pub area_width: u16,
    pub tree_inner: Option<Rect>,
    /// The tree's vertical scroll offset (first visible node index) on the last drawn frame —
    /// the same value [`draw_tree`] scrolled by. Hit-testing adds it to map a screen row to the
    /// node actually drawn there. `0` when every node fits.
    pub tree_scroll: u16,
    /// The widest visible tree row, in columns — so the controller can clamp the tree's horizontal
    /// scroll and map a drag on the tree's horizontal scrollbar to an offset. `0` when no tree.
    pub tree_content_width: u16,
    /// The tree's in-pane vertical / horizontal scrollbar tracks (1-cell rects), present only when
    /// that bar is drawn. Hit-testing maps a press/drag on them to a scroll.
    pub tree_vbar: Option<Rect>,
    pub tree_hbar: Option<Rect>,
    /// The content text interior (below the notices strip, minus any reserved scrollbar gutter).
    pub content_inner: Option<Rect>,
    /// Hit rect for the content column's top border (filename title bar), full border width inset
    /// by the left/right border glyphs. Used for double-click → toggle zoom (hide/show tree).
    /// Named `*_rect` to distinguish it from [`PreviewProjection::title`] (the filename string).
    /// `None` when the content column is not drawn.
    pub content_title_rect: Option<Rect>,
    /// The content pane's in-pane scrollbar tracks (1-cell rects), present only when drawn.
    pub content_vbar: Option<Rect>,
    pub content_hbar: Option<Rect>,
    /// The frozen pinned preview's text interior. Kept distinct from `content_inner`, which is
    /// the active preview's established compatibility field.
    pub pinned_inner: Option<Rect>,
    /// Hit rect for the pinned preview's top-border identity title.
    pub pinned_title_rect: Option<Rect>,
    /// The pinned preview's in-pane scrollbar tracks, present only when that preview is drawn
    /// and its displayed text overflows.
    pub pinned_vbar: Option<Rect>,
    pub pinned_hbar: Option<Rect>,
    pub divider_x: Option<u16>,
    /// The entire adjacent pinned/active preview area. These measured bounds let the controller
    /// map a preview-divider drag to a ratio without moving the tree/content divider.
    pub preview_area_x: u16,
    pub preview_area_width: u16,
    /// The divider between the pinned (left) and active (right) preview rectangles. This is
    /// distinct from `divider_x`, which remains the existing tree/content divider.
    pub preview_divider_x: Option<u16>,
    /// The screen rect where finder result rows are drawn, `None` when the finder is closed or
    /// has no rows (empty query or zero matches). Used by the controller to map a mouse click to
    /// a result row index: `row - finder_rows.y + finder_scroll` gives the match list index.
    pub finder_rows: Option<Rect>,
    /// The finder's scroll offset into the match list — the index of the first visible result row.
    /// `0` when the finder is closed or when all rows fit. Added to a click's screen-row delta to
    /// produce the absolute match-list index.
    pub finder_scroll: usize,
    /// The maximum useful HORIZONTAL scroll for the finder result rows, in columns (widest match
    /// row minus the rows-area width; `0` when rows fit or the finder is closed). Fed back so the
    /// controller clamps the *stored* `hscroll` in state each frame — without it, over-scrolling
    /// right parks the offset past the real maximum and the first few left presses appear to do
    /// nothing while it burns back down.
    pub finder_max_hscroll: u16,
    /// The finder's vertical scrollbar track rect (1-cell gutter right of the rows), present only
    /// when the match rows overflow. `None` when the finder is closed or every row fits. Lets the
    /// controller map a press/drag on the bar to a selection position (click-drag scroll).
    pub finder_vbar: Option<Rect>,
    /// The maximum useful HORIZONTAL scroll for the worktree picker rows, in columns (widest row
    /// minus the inner width; `0` when rows fit or the picker is closed). Fed back so the controller
    /// clamps the *stored* `hscroll` in state each frame — without it, over-scrolling right (Expand)
    /// parks the offset past the real maximum and the first few Collapse presses appear to do
    /// nothing while it burns back down (the same fix as `finder_max_hscroll`).
    pub picker_max_hscroll: u16,
    /// The screen rect where the help overlay's active body is drawn, `None` when the overlay is
    /// closed. Exposed for next-frame hit-testing (the tab regions are layered on top).
    pub help_body: Option<Rect>,
    /// The help body's visible viewport HEIGHT, in rows (`0` when the overlay is closed). Fed back
    /// so the controller re-clamps the stored scroll to `[0, help_body_rows − this]` each frame —
    /// the bottom bound enforced against the live measured height (AC-9).
    pub help_body_height: u16,
    /// The help body's total height in **wrapped (rendered) rows** at the body draw width (`0` when
    /// the overlay is closed). The body is drawn with `Paragraph::wrap`, so its scroll offset is in
    /// wrapped rows — fed back as the scroll's upper extent so the controller clamps against the
    /// wrapped total (not raw `lines.len()`, which would leave a long changelog's tail unreachable —
    /// AC-8/AC-9). Mirrors how the content pane clamps against its wrapped rows.
    pub help_body_rows: u16,
    /// The help body's vertical scrollbar track rect (1-cell gutter right of the body), present only
    /// when the body overflows. `None` when the overlay is closed or the body fits.
    pub help_vbar: Option<Rect>,
    /// The screen rect of each section tab in the help overlay's top-border tab row, paired with its
    /// section index — `(index, cell_rect)`. Computed inside [`help_overlay_layout`] from the SAME
    /// widths [`draw_help_overlay`] uses (the `"Help: "` prefix + cumulative `sanitize_control(label)`
    /// widths + `HELP_TAB_SEP`), so a click maps to the tab actually drawn. Empty when the overlay is
    /// closed. The controller hit-tests a left-click against these to switch sections (AC-10).
    pub help_tabs: Vec<(usize, Rect)>,
}

impl PaneGeometry {
    /// `(width, height)` inside the content pane's border: text, left gap, notices and scrollbars
    /// together. `None` when the pane is not drawn.
    pub(crate) fn content_interior(&self) -> Option<(u16, u16)> {
        let (text, title) = (self.content_inner?, self.content_title_rect?);
        let bottom = self.content_hbar.map_or(text.bottom(), Rect::bottom);
        Some((title.width, bottom.saturating_sub(title.bottom())))
    }

    /// The rows the content pane has under its notices, a horizontal scrollbar's included.
    pub(crate) fn content_rows(&self) -> u16 {
        let bottom = self.content_hbar.or(self.content_inner).map(Rect::bottom);
        let top = self.content_inner.map(|text| text.y);
        bottom.unwrap_or(0).saturating_sub(top.unwrap_or(0))
    }
}

/// Compute the [`PaneGeometry`] for hit-testing the current frame — the same layout [`draw`]
/// renders, so a click is never mapped against stale geometry. The interior of a bordered
/// block is its area inset by one cell on each side (the title does not change it).
pub fn geometry(area: Rect, state: &ViewState) -> PaneGeometry {
    let layout = structural_layout(area, state);
    let active = &state.active;
    let body = layout.body;
    let tree = layout.tree;
    let content = layout.active;
    let pinned_space_notice = pinned_space_notice(&layout, state);
    let divider_x = layout.tree_divider.map(|divider| divider.x);
    let inner = |r: Rect| Block::bordered().inner(r);

    // Tree: the SAME layout `draw_tree` computes (text rect + in-pane bar tracks), so a click maps
    // to the row actually drawn and a press lands on the bar actually shown. The scroll offset is
    // derived identically (over the reduced text height + last frame's offset). Saturating casts:
    // an absurd >65535 value clamps instead of wrapping.
    let max_width = tree_rows_max_width(&state.nodes);
    let (tree_inner, tree_vbar, tree_hbar) = match tree.map(inner) {
        Some(ti) => {
            let (text, v, h) = tree_bars(ti, state.nodes.len(), max_width);
            (Some(text), v, h)
        }
        None => (None, None, None),
    };
    let tree_scroll = tree_inner.map_or(0, |t| {
        sticky_scroll_offset(
            state.selected,
            state.nodes.len(),
            t.height as usize,
            state.tree_scroll as usize,
        )
        .min(u16::MAX as usize) as u16
    });
    let tree_content_width = if tree_inner.is_some() {
        max_width.min(u16::MAX as usize) as u16
    } else {
        0
    };

    // Content: the SAME block `draw_content` builds (border + optional left gap), then the notices
    // split and bar layout it computes — so a click maps against the padded interior actually drawn.
    // The title lives on the top border of the *column* rect (before `inner`), not the text rect.
    let content_title_rect = content.map(|r| Rect {
        x: r.x.saturating_add(1),
        y: r.y,
        width: r.width.saturating_sub(2),
        height: 1,
    });
    let (content_inner, content_vbar, content_hbar) =
        match content.map(|r| content_block(active).inner(r)) {
            Some(ci) => {
                let (_notices, content_area) = content_notice_split(
                    ci,
                    notice_strip_len(active) + usize::from(pinned_space_notice.is_some()),
                );
                let (text, v, h) = content_bars(
                    content_area,
                    active.rows as usize,
                    active.max_line_width(),
                    active.wrap,
                );
                (Some(text), v, h)
            }
            None => (None, None, None),
        };

    // A pinned preview uses the exact same block, notices, and scrollbar policy as the active
    // preview, but its geometry must stay separate so mouse input cannot mutate active state.
    let pinned_title_rect = layout.pinned.map(|rect| Rect {
        x: rect.x.saturating_add(1),
        y: rect.y,
        width: rect.width.saturating_sub(2),
        height: 1,
    });
    let (pinned_inner, pinned_vbar, pinned_hbar) = match (layout.pinned, state.pinned.as_ref()) {
        (Some(rect), Some(pinned)) => {
            let inner = content_block(pinned).inner(rect);
            let (_notices, content_area) = content_notice_split(inner, notice_strip_len(pinned));
            let (text, v, h) = content_bars(
                content_area,
                pinned.rows as usize,
                pinned.max_line_width(),
                pinned.wrap,
            );
            (Some(text), v, h)
        }
        _ => (None, None, None),
    };
    let (preview_area_x, preview_area_width) = match (layout.pinned, layout.active) {
        (Some(pinned), Some(active)) => {
            let left = active.x.min(pinned.x);
            let right = active
                .x
                .saturating_add(active.width)
                .max(pinned.x.saturating_add(pinned.width));
            (left, right.saturating_sub(left))
        }
        _ => (0, 0),
    };

    // Finder: if the finder overlay is open, compute its layout with the same helper
    // `draw_finder_overlay` uses (same `area` = `frame.area()` = the full terminal rect),
    // so the hit-test geometry agrees with what is drawn.
    let (finder_rows, finder_scroll, finder_max_hscroll, finder_vbar) = match &state.finder {
        Some(finder) => {
            let fl = finder_overlay_layout(area, finder);
            (fl.rows_area, fl.offset, fl.max_hscroll, fl.vbar)
        }
        None => (None, 0, 0, None),
    };

    // Picker: the SAME helper `draw_picker_overlay` uses, so the fed-back `max_hscroll` matches what
    // is drawn — the controller clamps the stored picker hscroll to it each frame. `0`
    // when the picker is closed.
    let picker_max_hscroll = match &state.picker {
        Some(picker) => picker_overlay_layout(area, picker).max_hscroll,
        None => 0,
    };

    // Help: the SAME helper `draw_help_overlay` uses, so the fed-back body HEIGHT matches what is
    // drawn — the controller clamps the stored scroll to `[0, body_lines − height]` each frame, the
    // bottom bound enforced against the live measured height (AC-9). All `None`/`0` when the overlay is closed.
    let (help_body, help_body_height, help_body_rows, help_vbar, help_tabs) = match &state.help {
        Some(help) => {
            let hl = help_overlay_layout(area, help);
            let height = hl.body.map_or(0, |b| b.height);
            (hl.body, height, hl.body_rows, hl.vbar, hl.tabs)
        }
        None => (None, 0, 0, None, Vec::new()),
    };

    PaneGeometry {
        area_x: body.x,
        area_width: body.width,
        tree_inner,
        tree_scroll,
        tree_content_width,
        tree_vbar,
        tree_hbar,
        content_inner,
        content_title_rect,
        content_vbar,
        content_hbar,
        pinned_inner,
        pinned_title_rect,
        pinned_vbar,
        pinned_hbar,
        divider_x,
        preview_area_x,
        preview_area_width,
        preview_divider_x: layout.preview_divider.map(|divider| divider.x),
        finder_rows,
        finder_scroll,
        finder_max_hscroll,
        finder_vbar,
        picker_max_hscroll,
        help_body,
        help_body_height,
        help_body_rows,
        help_vbar,
        help_tabs,
    }
}

/// Draw the viewer for the given state, returning named active/pinned content viewports. The
/// active viewport is `(0, 0)` when the active region is hidden; the optional pinned viewport is
/// present only when that frozen region was drawn. The controller uses only the active feedback
/// for live reflow, while the aggregate keeps the two regions unambiguous.
///
/// At ≥ 80 columns both columns are shown side by side.
pub fn draw(frame: &mut Frame, state: &ViewState) -> PreviewViewports {
    let layout = structural_layout(frame.area(), state);
    let active = &state.active;
    let remote_notice_area = layout.remote_status;
    let prompt_area = layout.prompt;
    if let (Some(area), Some(status)) = (remote_notice_area, state.remote_notice_status.as_deref())
    {
        draw_remote_notice_status(frame, area, status);
    }
    if let (Some(area), Some(prompt)) = (prompt_area, state.prompt.as_deref()) {
        draw_prompt_line(frame, area, prompt);
    }
    if let Some(area) = layout.tree {
        draw_tree(frame, area, state);
    }
    let pinned_space_notice = pinned_space_notice(&layout, state);
    let pinned = match (layout.pinned, state.pinned.as_ref()) {
        (Some(area), Some(preview)) => Some(draw_content(frame, area, state, preview, false, None)),
        _ => None,
    };
    let active = match layout.active {
        Some(area) => draw_content(
            frame,
            area,
            state,
            active,
            true,
            pinned_space_notice.as_deref(),
        ),
        None => (0, 0),
    };
    // The worktree picker is a modal overlay: drawn last, on TOP of whatever columns are
    // visible (AC-1, AC-5), so it is never obscured by the layout beneath it.
    if let Some(picker) = &state.picker {
        draw_picker_overlay(frame, frame.area(), picker);
    }
    // The go-to-file finder is also a modal overlay (AC-1). Only one modal is ever open, but
    // an independent check is correct — if both are somehow set, both draw (last wins).
    if let Some(finder) = &state.finder {
        draw_finder_overlay(frame, frame.area(), finder);
    }
    // Annotation modals are keyboard-only overlays. They add no hit-test geometry; their owned,
    // typed draw models contain raw fields and the Presenter formats/sanitizes them here.
    if let Some(overview) = &state.annotation_overview {
        draw_annotation_overview(frame, frame.area(), overview);
    }
    if let Some(editor) = &state.annotation_editor {
        draw_annotation_editor(frame, frame.area(), editor);
    }
    if let Some(confirm) = &state.discard_confirm {
        draw_discard_confirm(frame, frame.area(), confirm);
    }
    // The in-app help overlay draws LAST — on top of the picker/finder (AC-1, AC-5).
    if let Some(help) = &state.help {
        draw_help_overlay(frame, frame.area(), help);
    }
    PreviewViewports { active, pinned }
}

/// A `Rect` of outer size `w` × `h`, centered in `area` and clamped so it never exceeds `area`.
/// Used to size the picker overlay to its content (caller passes content + borders), capped at
/// the pane. All math is saturating, so a frame smaller than the requested box never panics —
/// the box simply shrinks to fit (down to a zero-area rect at a degenerate frame). Centering
/// rounds the leftover margin down, biasing the box toward the top-left by at most one cell.
fn centered_rect_sized(w: u16, h: u16, area: Rect) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// The base frame every modal overlay (picker, finder, help) is drawn in: a bordered block with
/// uniform [`PICKER_PADDING`]. The `*_overlay_layout` fns measure `inner` from it; the draw fns
/// start from it and add the titles + [`modal_border_style`] on top. Titles render on the
/// already-reserved border rows and the accent is style-only, so neither changes the interior
/// geometry — the measured interior and the drawn interior therefore always agree.
fn modal_frame() -> Block<'static> {
    Block::bordered().padding(Padding::uniform(PICKER_PADDING))
}

/// The shared modal border accent — blue + bold — so the picker, finder, and help overlays read
/// as the same kind of surface and the accent is defined once.
fn modal_border_style() -> Style {
    Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD)
}

/// Uniform inner padding (cells on every side) between the picker rows and the box border, so the
/// content reads with a little breathing room — matching herdr's indented popup content. Applied
/// both horizontally (a column gutter each side) and vertically (a blank row above the first row
/// and below the last), so the rows never sit flush against the border or the title/footer chrome.
const PICKER_PADDING: u16 = 1;
/// The picker's top-left title (the box label).
const PICKER_TITLE: &str = "Switch worktree";
/// The herdr-style `esc close` chip on the top border (right-aligned, dim chrome).
const PICKER_ESC_CLOSE: &str = "esc close";
/// The herdr-style key-hint footer on the bottom border — the picker's real bindings, with
/// herdr's ` · ` separator. Up/Down move the cursor, Left/Right horizontal-scroll, Enter
/// confirms the switch, Esc cancels. Static (not repo-derived), so no sanitization is needed.
const PICKER_FOOTER_HINT: &str = "↑↓ move · ←→ scroll · ⏎ switch · esc cancel";

/// The computed layout geometry of the worktree picker overlay, shared between
/// [`draw_picker_overlay`] and [`geometry`] so neither can drift from the other — mirroring
/// [`FinderLayout`]. Both functions call [`picker_overlay_layout`] and operate on these rects.
struct PickerLayout {
    /// The full popup outer rect (after centering + clamping to `area`). Used by `draw` to
    /// `Clear` the region and render the bordered block.
    popup: Rect,
    /// The padded interior the rows are drawn into (the popup minus borders + uniform padding).
    inner: Rect,
    /// The scroll offset: the index of the first visible row (keeps the cursor in view). `0` when
    /// every row fits.
    offset: usize,
    /// The maximum useful HORIZONTAL scroll for the rows, in columns: the widest row minus the
    /// inner width (`0` when every row fits). The single source of truth for the clamp —
    /// [`draw_picker_overlay`] clamps the displayed offset to it AND [`geometry`] feeds it back so
    /// the controller clamps the *stored* `hscroll` to the same value, so the two can never
    /// disagree (which is what made an over-scroll-right need several left presses to undo).
    max_hscroll: u16,
}

/// Compute the worktree picker overlay's layout geometry for the given frame `area` and `picker`
/// draw model. This is the **single authoritative place** for the picker's sizing + centering +
/// scroll math — both [`draw_picker_overlay`] and [`geometry`] call it, so the drawn rects and
/// the hit-test / clamp geometry are guaranteed to agree (mirrors [`finder_overlay_layout`]).
fn picker_overlay_layout(area: Rect, picker: &PickerView) -> PickerLayout {
    // Build every row once to measure widths (size-to-content), exactly as draw does.
    let rows: Vec<Line> = picker
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| picker_row(row, i == picker.cursor))
        .collect();

    // Chrome widths (same as draw): the title + `esc close` chip on top, the key-hint footer below.
    let hint_style = Style::new().fg(Color::Reset);
    let top_left = Line::from(PICKER_TITLE);
    let top_right = Line::styled(PICKER_ESC_CLOSE, hint_style).right_aligned();
    let footer = Line::styled(PICKER_FOOTER_HINT, hint_style).centered();

    let max_row_width = rows.iter().map(Line::width).max().unwrap_or(0);
    let min_top = top_left.width() + 1 + top_right.width();
    let min_bottom = footer.width();
    let desired_inner_w = max_row_width
        .max(min_top)
        .max(min_bottom)
        .min(u16::MAX as usize) as u16;
    let desired_inner_h = (rows.len().min(u16::MAX as usize) as u16).max(1);
    let want_w = desired_inner_w
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let want_h = desired_inner_h
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let cap_w = area.width.saturating_sub(2);
    let cap_h = area.height.saturating_sub(2);
    let popup = centered_rect_sized(want_w.min(cap_w), want_h.min(cap_h), area);

    let block = modal_frame();
    let inner = block.inner(popup);

    let visible = inner.height as usize;
    let offset = scroll_offset(picker.cursor, picker.rows.len(), visible);

    // Max useful horizontal scroll = widest ROW minus the inner width. NOT against `desired_inner_w`,
    // which is inflated by the title/footer chrome — clamping there would let scroll-right push the
    // rows off-screen on a narrow pane even when every row fits. Saturating, so a narrow box never
    // underflows.
    let max_hscroll = (max_row_width.min(u16::MAX as usize) as u16).saturating_sub(inner.width);

    PickerLayout {
        popup,
        inner,
        offset,
        max_hscroll,
    }
}

/// Draw the worktree picker as a centered, bordered list overlay on top of the columns (AC-1,
/// AC-5). Each row is `<path> [branch]`, or `<path> (detached)` when HEAD is detached — never
/// an empty branch (AC-2). The `cursor` row is highlighted (`REVERSED`, the same
/// idiom `tree_row` uses for the tree selection). The path and branch are both run through
/// `sanitize_control` first, so a worktree path or branch name carrying control bytes cannot
/// move the cursor or spoof the UI (AC-27, defense-in-depth — exactly as the tree does).
///
/// The box is **sized to its content** (the widest rendered row × the row count, plus the
/// border, title, and uniform inner padding), then **clamped to the frame** with a small margin
/// and **centered** — so a
/// few short worktrees draw a tidy box and many long paths grow up to the pane, then cap. It is
/// recomputed every draw, so it is fully responsive to a pane resize.
///
/// When there are more rows than the popup interior is tall (herdr's multi-agent repos have
/// many worktrees), the row window scrolls so the `cursor` row is always visible (AC-5). When a
/// row is wider than the (capped) interior, `picker.hscroll` shifts the rows horizontally so a
/// long path can be read sideways; it is clamped here to `[0, max_row_width - inner_width]`, so
/// it is a no-op while everything fits and can never over-scroll past the widest row.
///
/// herdr-style chrome surrounds the box: a dim `esc close` chip on the top border (right) and a
/// dim `·`-separated footer of the picker's real keys on the bottom border (AC discoverability).
/// Both are Block titles, never inner rows, so the rows area / scroll are untouched; the
/// size-to-content calc widens the box to fit them so short rows don't clip the chrome.
fn draw_picker_overlay(frame: &mut Frame, area: Rect, picker: &PickerView) {
    // Delegate all sizing + centering + scroll math to the shared layout helper, so this function
    // and `geometry()` can never drift from each other (mirrors `draw_finder_overlay`).
    let layout = picker_overlay_layout(area, picker);

    // Re-build every row for rendering (the layout helper built them only for measurement;
    // `Line` is not `Copy`, so it can't return them).
    let rows: Vec<Line> = picker
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| picker_row(row, i == picker.cursor))
        .collect();

    // herdr-style chrome: an `esc close` chip on the top border (right) and a key-hint footer on
    // the bottom border. These are static affordances (not repo-derived), rendered as Block titles
    // — never inner rows — so the rows area / scroll above are untouched. The two hint strings are
    // drawn in the default/terminal foreground — the SAME color as the worktree path text in the
    // rows. We set `Color::Reset` explicitly: title spans inherit the Block's (blue) border style,
    // so without an override they would tint blue rather than match the un-styled path text. (The
    // current-marker cyan and the agent badges keep their own colors — only the hints change.)
    let hint_style = Style::new().fg(Color::Reset);
    let top_left = Line::from(PICKER_TITLE);
    let top_right = Line::styled(PICKER_ESC_CLOSE, hint_style).right_aligned();
    let footer = Line::styled(PICKER_FOOTER_HINT, hint_style).centered();

    // Clear whatever the columns drew beneath the popup so it reads as a true modal.
    frame.render_widget(Clear, layout.popup);

    // The shared modal frame already carries the 1-cell uniform gutter (so the rows aren't flush
    // against the border or the title/footer chrome on the border rows); `inner()` subtracts it
    // all round, so the rows, cursor highlight, current marker, agent badge, and scrollbars all
    // flow from the padded interior below.
    let block = modal_frame()
        .title_top(top_left)
        .title_top(top_right)
        .title_bottom(footer)
        .border_style(modal_border_style());
    frame.render_widget(block, layout.popup);

    let visible = layout.inner.height as usize;
    // Clamp the displayed hscroll to `layout.max_hscroll` — the SAME value the controller clamps the
    // stored offset to (via geometry feedback), so display and state never disagree. A no-op when
    // every row fits, and never scrolls past the widest row.
    let hscroll = picker.hscroll.min(layout.max_hscroll);

    let window: Vec<Line> = rows.into_iter().skip(layout.offset).take(visible).collect();
    // `Paragraph::scroll((y, x))` clips the leading `x` columns off each line — the horizontal
    // read for long paths. The vertical window is already applied by skip/take, so y stays 0.
    frame.render_widget(Paragraph::new(window).scroll((0, hscroll)), layout.inner);
}

/// The first row index to render so the `cursor` row stays within a window of `visible` rows,
/// **anchoring** the window to the cursor (cursor in the first page ⇒ offset 0). Returns 0 when
/// every row fits (or the window is degenerate), and never scrolls past the end. Used by the
/// worktree picker, whose cursor only ever moves by keyboard (no jump to worry about).
fn scroll_offset(cursor: usize, len: usize, visible: usize) -> usize {
    if visible == 0 || len <= visible {
        return 0;
    }
    // Keep the cursor in view: if it sits below the window, scroll down just enough; if above,
    // scroll up to it. Clamp so the last window ends at the final row.
    let max_offset = len - visible;
    if cursor < visible {
        0
    } else {
        (cursor + 1 - visible).min(max_offset)
    }
}

/// Like [`scroll_offset`] but scrolls **minimally** from the `current` offset: if the cursor is
/// already inside `[current, current + visible)` the offset does not move. The file tree uses this
/// so selecting a row that is already on screen — e.g. a mouse click — never jumps the viewport
/// (a jump would also make a double-click land on the wrong row). Off-screen, it scrolls just
/// enough to bring the cursor to the nearest edge. Clamped to `[0, len - visible]`.
fn sticky_scroll_offset(cursor: usize, len: usize, visible: usize, current: usize) -> usize {
    if visible == 0 || len <= visible {
        return 0;
    }
    let max_offset = len - visible;
    let current = current.min(max_offset);
    let offset = if cursor < current {
        cursor // above the window → bring the cursor to the top edge
    } else if cursor >= current + visible {
        cursor + 1 - visible // below the window → bring it to the bottom edge
    } else {
        current // already visible → don't move (no jump on a click)
    };
    offset.min(max_offset)
}

/// The color for an agent-status badge: `working`/`done` green, `idle` blue, `blocked` red,
/// anything else (incl. `unknown`) gray. Keeps the badge legible at a glance without overloading
/// the row's meaning.
fn agent_badge_color(status: &str) -> Color {
    match status {
        "working" | "done" => Color::Green,
        "idle" => Color::Blue,
        "blocked" => Color::Red,
        _ => Color::Gray,
    }
}

/// Render one picker row as `<current-marker> <path> [branch]|(detached) <(current)> <agent-badge>`:
///
/// - a leading **current marker** (`●` in cyan) when the row is the worktree the viewer is rooted
///   at, else a blank — visually distinct from the selection cursor, which stays `REVERSED` on the
///   highlighted row (AC-18). A row can be current without being selected and vice versa.
/// - the path + branch (or `(detached)` when HEAD is detached, AC-2), both sanitized (AC-27).
/// - a trailing **`(current)` text label** on the current row, so the "current worktree"
///   state is distinguishable with color stripped — previously the `●` was color-only (cyan) and a
///   colorblind user or a non-default theme could miss it. The label rides after the path/branch.
/// - a trailing **agent badge** (`● <status>`, colored by status) when the worktree's workspace
///   hosts a real agent, else nothing (AC-19). The status is sanitized too (defense-in-depth).
///
/// The whole row is `REVERSED` when it is the cursor row (the same idiom `tree_row` uses).
fn picker_row(row: &PickerRowView, selected: bool) -> Line<'static> {
    let path = sanitize_control(&row.path);
    let suffix = match &row.branch {
        Some(branch) => format!(" [{}]", sanitize_control(branch)),
        None if row.detached => " (detached)".to_string(),
        // No branch and not detached: show nothing rather than an empty `[]` (defensive).
        None => String::new(),
    };

    // Row-wide style: the REVERSED cursor highlight applies to every span on the selected row.
    let base = if selected {
        Style::new().add_modifier(Modifier::REVERSED)
    } else {
        Style::new()
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    // Leading current marker (AC-18): a cyan ● when current, two spaces otherwise so the path
    // column stays aligned across current and non-current rows. The ● is a glyph cue; the
    // trailing `(current)` label (below) is the color-stripped cue.
    if row.is_current {
        spans.push(Span::styled("● ", base.fg(Color::Cyan)));
    } else {
        spans.push(Span::styled("  ", base));
    }
    spans.push(Span::styled(format!("{path}{suffix}"), base));
    // Trailing `(current)` text label: a non-color cue on the current row so the
    // "current worktree" state survives a colorblind palette or a non-default theme. Rendered in
    // the row's base style (so it picks up the REVERSED cursor highlight when selected).
    if row.is_current {
        spans.push(Span::styled(" (current)", base));
    }
    // Trailing agent badge (AC-19): colored by status, sanitized (AC-27).
    if let Some(status) = &row.agent {
        let status = sanitize_control(status);
        spans.push(Span::styled(
            format!("  ● {status}"),
            base.fg(agent_badge_color(&status)),
        ));
    }
    Line::from(spans)
}

/// The finder overlay's top-left title (the box label).
const FINDER_TITLE: &str = "Go to file";
/// The herdr-style key-hint footer on the bottom border — the finder's real bindings, including
/// the horizontal scroll keys (←→) added alongside the result-row hscroll feature.
const FINDER_FOOTER_HINT: &str = "↑↓ move · ←→ scroll · ⏎ open · esc cancel";
/// The prompt prefix shown on the query-input line.
const FINDER_PROMPT: &str = "> ";
/// The placeholder shown on the query-input line when the query is empty (AC-2).
const FINDER_PLACEHOLDER: &str = "> type to find a file…";
/// The project-content search's empty-query placeholder.
const PROJECT_SEARCH_PLACEHOLDER: &str = "> type to search file contents…";

/// The popup's top-left title for its [`FinderKind`].
fn finder_title(kind: FinderKind) -> &'static str {
    match kind {
        FinderKind::File => FINDER_TITLE,
        FinderKind::ProjectContent {
            include_ignored: false,
        } => "Search contents · project",
        FinderKind::ProjectContent {
            include_ignored: true,
        } => "Search contents · all files",
    }
}

/// The query-input line: `> query`, or the kind's dim placeholder when the query is empty.
fn finder_query_line(finder: &FinderView) -> Line<'static> {
    if finder.query.is_empty() {
        let placeholder = match finder.kind {
            FinderKind::File => FINDER_PLACEHOLDER,
            FinderKind::ProjectContent { .. } => PROJECT_SEARCH_PLACEHOLDER,
        };
        Line::styled(
            placeholder.to_string(),
            Style::new().add_modifier(Modifier::DIM),
        )
    } else {
        let display_query = sanitize_control(&finder.query);
        Line::from(format!("{FINDER_PROMPT}{display_query}"))
    }
}

/// The help overlay's top-left title (the box label).
const HELP_TITLE: &str = "Help";
/// The persistent discoverability hint shown on the content pane's bottom border — a
/// right-aligned one-segment affordance that `?` opens help, visible on the default screen
/// without opening any modal. Static (first-party), so no sanitization is needed
/// beyond the defense-in-depth `sanitize_control` applied at the call site (AC-27).
const HELP_HINT: &str = "? help";
/// The help overlay's desired interior WIDTH (columns) before clamping to the frame. A generous
/// fixed size (the changelog/about bodies are unbounded — the box does NOT size to content like the
/// finder; it clamps to the frame and the body scrolls).
const HELP_WANT_INNER_W: u16 = 72;
/// The help overlay's desired interior HEIGHT (rows) before clamping to the frame.
const HELP_WANT_INNER_H: u16 = 20;
/// The separator between section tabs in the help overlay's top border.
const HELP_TAB_SEP: &str = "  ";
/// The leading marker prepended to the ACTIVE help tab so the active section is distinguishable
/// with color stripped — previously it was REVERSED+BOLD only, which a colorblind user
/// or a non-default theme could lose. Inactive tabs carry no marker, so the active one stands out
/// by glyph alone. Drawn in the SAME `Color::Reset` style as the tab label, and counted in
/// [`help_tab_rects`] so the hit-test rect tracks the drawn width.
const HELP_ACTIVE_MARKER: &str = "▶ ";

/// The columns [`bar_layout`] reserves for a vertical scrollbar when the body overflows: a 1-cell
/// gap before the bar + the 1-cell bar itself (see `bar_layout`'s `saturating_sub(2)`).
const VSCROLL_GUTTER_W: u16 = 2;

/// The help overlay's body **text width** (columns) on a standard terminal — the unclamped interior
/// ([`HELP_WANT_INNER_W`]) minus the vertical-scrollbar gutter that [`bar_layout`] reserves. The
/// changelog body always overflows the fixed-height box, so the vbar is always present and the body
/// is always drawn this narrow. This is the SINGLE source the help layout AND the What's New glow
/// `-w` both derive from, so glow wraps its markdown to exactly the width the body is drawn at — the
/// Presenter's `Paragraph::wrap` then becomes a no-op and glow's hanging indents survive (the box is
/// fixed-width, so this never changes on resize for a terminal ≥ ~76 cols; `Paragraph::wrap` is the
/// graceful fallback for narrower frames where the box clamps below this width).
pub(crate) const fn help_body_text_width() -> u16 {
    HELP_WANT_INNER_W.saturating_sub(VSCROLL_GUTTER_W)
}

/// The computed layout geometry of the finder overlay, shared between [`draw_finder_overlay`]
/// and [`geometry`] so neither can drift from the other. Both functions call
/// [`finder_overlay_layout`] and operate on the returned rects.
struct FinderLayout {
    /// The full popup outer rect (after centering + clamping to `area`). Used by `draw` to
    /// `Clear` the region and render the bordered block.
    popup: Rect,
    /// The single-row rect for the query-input line (first row of the block interior).
    query_area: Rect,
    /// The rect where result rows are rendered (the interior below the query line), or `None`
    /// when the interior has no room for rows or when there are no match rows.
    rows_area: Option<Rect>,
    /// The scroll offset: the index of the first visible match row. `0` when all rows fit.
    offset: usize,
    /// The maximum useful HORIZONTAL scroll for the result rows, in columns: the widest match row
    /// minus the rows-area width (`0` when every row fits or there are none). The single source of
    /// truth for the clamp — `draw_finder_overlay` clamps the displayed offset to it AND `geometry`
    /// feeds it back so the controller clamps the *stored* offset to the same value, so the two can
    /// never disagree (which is what made an over-scroll-right need several left presses to undo).
    max_hscroll: u16,
    /// The vertical scrollbar track rect (the 1-cell gutter column right of the rows), present only
    /// when the match rows overflow the visible height. The SAME rect `draw_finder_overlay` renders
    /// the scrollbar into and `geometry` feeds back, so a press/drag on it hit-tests where it's drawn.
    vbar: Option<Rect>,
}

/// Compute the finder overlay's layout geometry for the given frame `area` and `finder` draw
/// model. This is the **single authoritative place** for all the sizing + centering + scroll
/// math — both [`draw_finder_overlay`] and [`geometry`] call it, so the drawn rects and the
/// hit-test geometry are guaranteed to agree.
fn finder_overlay_layout(area: Rect, finder: &FinderView) -> FinderLayout {
    // Build the query line for width measurement (same helper as draw).
    let query_line = finder_query_line(finder);

    // Chrome widths (same as draw_finder_overlay). No top-right chip — the footer is the single
    // home for all key hints.
    let hint_style = Style::new().fg(Color::Reset);
    let top_left = Line::from(finder_title(finder.kind));
    let footer = Line::styled(FINDER_FOOTER_HINT, hint_style).centered();

    let query_w = query_line.width();
    let max_row_w = finder.matches.max_width();
    let min_top = top_left.width()
        + finder
            .status
            .as_ref()
            .map_or(0, |s| Line::raw(s).width() + 2);
    let min_bottom = footer.width();
    let desired_inner_w = query_w
        .max(max_row_w)
        .max(min_top)
        .max(min_bottom)
        .min(u16::MAX as usize) as u16;
    let desired_inner_h = 1u16.saturating_add(finder.matches.len().min(u16::MAX as usize) as u16);
    let want_w = desired_inner_w
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let want_h = desired_inner_h
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let cap_w = area.width.saturating_sub(2);
    let cap_h = area.height.saturating_sub(2);
    let popup = centered_rect_sized(want_w.min(cap_w), want_h.min(cap_h), area);

    let block = modal_frame();
    let inner = block.inner(popup);

    // The query line always occupies the first row of the interior (when it fits).
    let (rows_area, offset) = if inner.height == 0 {
        (None, 0)
    } else {
        let query_area_height = 1u16;
        let remaining = inner.height.saturating_sub(query_area_height);
        if remaining == 0 || finder.matches.is_empty() {
            (None, 0)
        } else {
            let ra = Rect {
                x: inner.x,
                y: inner.y + query_area_height,
                width: inner.width,
                height: remaining,
            };
            let visible = ra.height as usize;
            let off = scroll_offset(finder.cursor, finder.matches.len(), visible);
            (Some(ra), off)
        }
    };

    let query_area = Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: if inner.height > 0 { 1 } else { 0 },
    };

    // Max useful horizontal scroll = widest match row (over ALL matches, `max_row_w`) minus the
    // rows-area width. `0` when there are no rows or everything fits.
    let max_hscroll = match rows_area {
        Some(ra) => (max_row_w.min(u16::MAX as usize) as u16).saturating_sub(ra.width),
        None => 0,
    };

    // Vertical scrollbar track (the gutter column right of the rows), present only when the match
    // rows overflow the visible height — the SAME rect draw renders into and geometry feeds back.
    let vbar = match rows_area {
        Some(ra) if finder.matches.len() > ra.height as usize => Some(Rect {
            x: ra.x + ra.width,
            y: ra.y,
            width: 1,
            height: ra.height,
        }),
        _ => None,
    };

    FinderLayout {
        popup,
        query_area,
        rows_area,
        offset,
        max_hscroll,
        vbar,
    }
}

/// Draw the go-to-file finder as a centered, bordered overlay on top of the columns (AC-1).
///
/// The interior (top to bottom) is:
///   1. A **query-input line**: `"> "` + the current query text (both through `sanitize_control`
///      for AC-27 parity). When the query is empty a dim placeholder replaces the prompt.
///   2. **Match rows**: each matched root-relative path run through `sanitize_control` (AC-5, AC-27);
///      the `cursor` row is highlighted with REVERSED — the same idiom the picker uses. When
///      `matches` is empty (empty query or no hit) no rows are drawn (AC-2).
///
/// Reuses [`centered_rect_sized`], [`scroll_offset`], `PICKER_PADDING`, and the Scrollbar/
/// Block primitives from the picker overlay — no duplication of their internals.
fn draw_finder_overlay(frame: &mut Frame, area: Rect, finder: &FinderView) {
    // Delegate all sizing + centering + scroll math to the shared layout helper, so this
    // function and `geometry()` can never drift from each other.
    let layout = finder_overlay_layout(area, finder);

    // Build the query line for rendering (same helper as the layout, which built it only for
    // measurement). Re-built here because `Line` is not `Copy`.
    let query_line = finder_query_line(finder);

    // Chrome: static strings, no sanitization needed. Only the kind title on the top border —
    // the `esc cancel` chip has been removed so it does not duplicate the footer hint.
    let hint_style = Style::new().fg(Color::Reset);
    let top_left = Line::from(finder_title(finder.kind));
    let footer = Line::styled(FINDER_FOOTER_HINT, hint_style).centered();

    // Clear whatever the columns drew beneath the popup so it reads as a true modal.
    frame.render_widget(Clear, layout.popup);

    let mut block = modal_frame()
        .title_top(top_left)
        .title_bottom(footer)
        .border_style(modal_border_style());
    if let Some(status) = &finder.status {
        block = block.title_top(Line::raw(sanitize_control(status)).right_aligned());
    }
    frame.render_widget(block, layout.popup);

    // Render the query line if the interior is tall enough.
    if layout.query_area.height > 0 {
        frame.render_widget(Paragraph::new(query_line), layout.query_area);
    }

    // Render match rows if the layout allocated space for them.
    if let Some(rows_area) = layout.rows_area {
        let visible = rows_area.height as usize;
        let offset = layout.offset;
        let window: Vec<Line<'static>> = finder
            .matches
            .window(offset, visible)
            .enumerate()
            .map(|(row, path)| {
                let style = if offset + row == finder.cursor {
                    Style::new().add_modifier(Modifier::REVERSED)
                } else {
                    Style::new()
                };
                Line::styled(sanitize_control(path), style)
            })
            .collect();

        // Clamp the displayed hscroll to `layout.max_hscroll` — the SAME value the controller
        // clamps the stored offset to (via geometry feedback), so display and state never disagree.
        // A no-op when every row fits, and never scrolls past the widest match row.
        // `Paragraph::scroll((0, x))` clips the leading `x` columns off each line so long paths
        // can be read sideways.
        let hscroll = finder.hscroll.min(layout.max_hscroll);
        frame.render_widget(Paragraph::new(window).scroll((0, hscroll)), rows_area);

        // Vertical scrollbar when match rows overflow. The track rect is `layout.vbar` — the same
        // rect `geometry` feeds back so a press/drag on it hit-tests where it is drawn. It tracks the
        // cursor position (not the viewport offset) so it follows the selection, like the tree bar.
        if let Some(sb_area) = layout.vbar {
            let sb_state = scrollbar_state(finder.matches.len(), finder.cursor, visible);
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .thumb_symbol("▐")
                    .track_symbol(None)
                    .begin_symbol(None)
                    .end_symbol(None),
                sb_area,
                &mut sb_state.clone(),
            );
        }
    }
}

const ANNOTATION_OVERVIEW_FOOTER: &str =
    "↑↓/j/k move · Enter/e edit · d delete · D clear · y copy · Esc/q close";
const ANNOTATION_EDITOR_FOOTER: &str = "←→/Home/End move · Enter save · Esc cancel";
const ANNOTATION_EMPTY: &str = "No annotations";
const ANNOTATION_MODAL_MAX_INNER_W: u16 = 72;

/// Render a typed annotation target as `file[:line[-line]]`. Paths use lossy UTF-8, forward
/// separators, and the shared control sanitizer at this final untrusted-value sink.
fn annotation_target_text(target: &AnnotationTargetView) -> String {
    let path = target
        .path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    let mut text = sanitize_control(&path);
    if let Some(lines) = target.lines {
        text.push(':');
        text.push_str(&lines.start().to_string());
        if lines.start() != lines.end() {
            text.push('-');
            text.push_str(&lines.end().to_string());
        }
    }
    text
}

/// Truncate sanitized display text to `width` columns, reserving the final column for an ellipsis.
fn truncate_display(text: &str, width: u16) -> String {
    let width = width as usize;
    if width == 0 {
        return String::new();
    }
    if Line::from(text).width() <= width {
        return text.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }
    let budget = width - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let char_width = Line::from(ch.to_string()).width();
        if used.saturating_add(char_width) > budget {
            break;
        }
        out.push(ch);
        used = used.saturating_add(char_width);
    }
    out.push('…');
    out
}

fn annotation_row_text(row: &AnnotationRowView) -> String {
    format!(
        "{} — {}",
        annotation_target_text(&row.target),
        sanitize_control(&row.note)
    )
}

struct AnnotationOverviewLayout {
    popup: Rect,
    inner: Rect,
    offset: usize,
}

fn annotation_overview_layout(
    area: Rect,
    overview: &AnnotationOverviewView,
) -> AnnotationOverviewLayout {
    let desired_inner_h = (overview.rows.len().max(1).min(u16::MAX as usize)) as u16;
    let want_w = ANNOTATION_MODAL_MAX_INNER_W
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let want_h = desired_inner_h
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let popup = centered_rect_sized(
        want_w.min(area.width.saturating_sub(2)),
        want_h.min(area.height.saturating_sub(2)),
        area,
    );
    let inner = modal_frame().inner(popup);
    let offset = scroll_offset(overview.cursor, overview.rows.len(), inner.height as usize);
    AnnotationOverviewLayout {
        popup,
        inner,
        offset,
    }
}

fn draw_annotation_overview(frame: &mut Frame, area: Rect, overview: &AnnotationOverviewView) {
    let layout = annotation_overview_layout(area, overview);
    let title = format!("Annotations ({})", overview.rows.len());
    let footer = Line::styled(ANNOTATION_OVERVIEW_FOOTER, Style::new().fg(Color::Reset)).centered();

    frame.render_widget(Clear, layout.popup);
    frame.render_widget(
        modal_frame()
            .title_top(title)
            .title_bottom(footer)
            .border_style(modal_border_style()),
        layout.popup,
    );

    if layout.inner.width == 0 || layout.inner.height == 0 {
        return;
    }
    if overview.rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled(
                ANNOTATION_EMPTY,
                Style::new().add_modifier(Modifier::DIM),
            )),
            layout.inner,
        );
        return;
    }

    let visible = layout.inner.height as usize;
    let rows: Vec<Line<'static>> = overview
        .rows
        .iter()
        .enumerate()
        .skip(layout.offset)
        .take(visible)
        .map(|(index, row)| {
            let text = truncate_display(&annotation_row_text(row), layout.inner.width);
            let style = if index == overview.cursor {
                Style::new().add_modifier(Modifier::REVERSED)
            } else {
                Style::new()
            };
            Line::styled(text, style)
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), layout.inner);
}

struct AnnotationEditorLayout {
    popup: Rect,
    inner: Rect,
}

fn annotation_editor_layout(area: Rect, editor: &AnnotationEditorView) -> AnnotationEditorLayout {
    let title = match editor.kind {
        AnnotationEditorKind::Add => "Add annotation",
        AnnotationEditorKind::Edit => "Edit annotation",
    };
    let target = format!("Target: {}", annotation_target_text(&editor.target));
    let content_w = Line::from(target)
        .width()
        .max(Line::from(title).width())
        .max(Line::from(ANNOTATION_EDITOR_FOOTER).width())
        .min(ANNOTATION_MODAL_MAX_INNER_W as usize) as u16;
    let body_h = 2u16.saturating_add(u16::from(editor.error.is_some()));
    let want_w = content_w
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let want_h = body_h.saturating_add(2).saturating_add(PICKER_PADDING * 2);
    let popup = centered_rect_sized(
        want_w.min(area.width.saturating_sub(2)),
        want_h.min(area.height.saturating_sub(2)),
        area,
    );
    let inner = modal_frame().inner(popup);
    AnnotationEditorLayout { popup, inner }
}

/// Build the one-line editor display and the horizontal offset that keeps its Unicode-safe cursor
/// visible. Untrusted text is sanitized before it reaches spans; the cursor is clamped defensively
/// to a UTF-8 boundary even though the controller's PromptInput already guarantees that invariant.
fn annotation_input_line(editor: &AnnotationEditorView, width: u16) -> (Line<'static>, u16) {
    let mut cursor = editor.cursor.min(editor.text.len());
    while !editor.text.is_char_boundary(cursor) {
        cursor = cursor.saturating_sub(1);
    }
    let left = sanitize_control(&editor.text[..cursor]);
    let right = sanitize_control(&editor.text[cursor..]);
    let (cursor_glyph, rest) = right.chars().next().map_or_else(
        || (" ".to_string(), String::new()),
        |first| {
            let start = first.len_utf8();
            (first.to_string(), right[start..].to_string())
        },
    );
    let cursor_col = Line::from(format!("> {left}")).width();
    let cursor_width = Line::from(cursor_glyph.as_str()).width().max(1);
    let visible_right = width as usize;
    let hscroll = if visible_right == 0 {
        0
    } else {
        cursor_col
            .saturating_add(cursor_width)
            .saturating_sub(visible_right)
            .min(u16::MAX as usize) as u16
    };
    (
        Line::from(vec![
            Span::raw(format!("> {left}")),
            Span::styled(cursor_glyph, Style::new().add_modifier(Modifier::REVERSED)),
            Span::raw(rest),
        ]),
        hscroll,
    )
}

fn draw_annotation_editor(frame: &mut Frame, area: Rect, editor: &AnnotationEditorView) {
    let layout = annotation_editor_layout(area, editor);
    let title = match editor.kind {
        AnnotationEditorKind::Add => "Add annotation",
        AnnotationEditorKind::Edit => "Edit annotation",
    };
    let footer = Line::styled(ANNOTATION_EDITOR_FOOTER, Style::new().fg(Color::Reset)).centered();

    frame.render_widget(Clear, layout.popup);
    frame.render_widget(
        modal_frame()
            .title_top(title)
            .title_bottom(footer)
            .border_style(modal_border_style()),
        layout.popup,
    );
    if layout.inner.width == 0 || layout.inner.height == 0 {
        return;
    }

    let target = truncate_display(
        &format!("Target: {}", annotation_target_text(&editor.target)),
        layout.inner.width,
    );
    let target_area = Rect {
        x: layout.inner.x,
        y: layout.inner.y,
        width: layout.inner.width,
        height: 1,
    };
    frame.render_widget(Paragraph::new(target), target_area);

    if layout.inner.height > 1 {
        let input_area = Rect {
            x: layout.inner.x,
            y: layout.inner.y + 1,
            width: layout.inner.width,
            height: 1,
        };
        let (input, hscroll) = annotation_input_line(editor, input_area.width);
        frame.render_widget(Paragraph::new(input).scroll((0, hscroll)), input_area);
    }
    if layout.inner.height > 2
        && let Some(error) = &editor.error
    {
        let error = truncate_display(&sanitize_control(error), layout.inner.width);
        let error_area = Rect {
            x: layout.inner.x,
            y: layout.inner.y + 2,
            width: layout.inner.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::styled(error, Style::new().fg(Color::Yellow))),
            error_area,
        );
    }
}

/// The discard confirm's title. The footer is built per action (the verb and proceed key differ
/// between quitting and switching worktree). Static/derived, so no sanitization is needed.
const QUIT_CONFIRM_TITLE: &str = "Discard annotations?";

/// The most annotation rows the confirm lists before collapsing the tail into a `+N more` line.
/// The dialog is a last look, not the overview: it stays a glanceable box on a short terminal
/// rather than growing with the store (`A` is where you read all of them).
const QUIT_CONFIRM_MAX_ROWS: usize = 8;

/// Draw the discard confirm as a centered, bordered overlay: what the pending action would discard,
/// listed, and the ways out. Width is bounded by [`ANNOTATION_MODAL_MAX_INNER_W`] (matching the overview, so a
/// long note cannot stretch the box) and the rows are capped by [`QUIT_CONFIRM_MAX_ROWS`].
fn draw_discard_confirm(frame: &mut Frame, area: Rect, confirm: &DiscardConfirmView) {
    let count = confirm.rows.len();
    let heading = format!(
        "{count} annotation{} will be lost:",
        if count == 1 { "" } else { "s" }
    );
    let footer_text = format!(
        "y copy & {verb} · {key} {verb} · esc cancel",
        verb = confirm.verb,
        key = confirm.proceed_key
    );
    let footer = Line::styled(footer_text, Style::new().fg(Color::Reset)).centered();

    let shown = confirm.rows.len().min(QUIT_CONFIRM_MAX_ROWS);
    let hidden = confirm.rows.len() - shown;
    // heading + one row each + the `+N more` line when the tail is collapsed.
    let body_rows = 1 + shown + usize::from(hidden > 0);

    let want_w = ANNOTATION_MODAL_MAX_INNER_W
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let want_h = (body_rows.min(u16::MAX as usize) as u16)
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let popup = centered_rect_sized(
        want_w.min(area.width.saturating_sub(2)),
        want_h.min(area.height.saturating_sub(2)),
        area,
    );

    let block = modal_frame()
        .title_top(QUIT_CONFIRM_TITLE)
        .title_bottom(footer)
        .border_style(modal_border_style());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::with_capacity(body_rows);
    lines.push(Line::from(truncate_display(&heading, inner.width)));
    for row in confirm.rows.iter().take(shown) {
        // Same row text as the overview, so the two dialogs name an annotation identically.
        let text = truncate_display(&format!("  {}", annotation_row_text(row)), inner.width);
        lines.push(Line::styled(text, Style::new().fg(Color::Reset)));
    }
    if hidden > 0 {
        lines.push(Line::styled(
            truncate_display(&format!("  +{hidden} more"), inner.width),
            Style::new().fg(Color::Reset),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The computed layout geometry of the help overlay, shared between [`draw_help_overlay`] and
/// [`geometry`] so neither can drift from the other — mirroring [`FinderLayout`]/[`PickerLayout`].
/// Both functions call [`help_overlay_layout`] and operate on the returned rects.
struct HelpLayout {
    /// The full popup outer rect (after centering + clamping to `area`). `draw` clears it + draws
    /// the bordered block.
    popup: Rect,
    /// The padded interior where the body is drawn (the popup minus borders + uniform padding,
    /// minus any reserved scrollbar gutter). `None` when the interior is degenerate (too small).
    body: Option<Rect>,
    /// The vertical scrollbar track rect (1-cell gutter right of the body), present only when the
    /// body overflows the visible height. The SAME rect `draw` renders into and `geometry` feeds back.
    vbar: Option<Rect>,
    /// The body's total height in **wrapped (rendered) rows** at the ACTUAL drawn body width (i.e.
    /// post scrollbar-gutter — `text.width`, not the full `inner.width`) — the extent the scroll
    /// offset and scrollbar must be measured against, since the body is drawn with `Paragraph::wrap`
    /// (raw `lines.len()` undercounts and leaves a long changelog's tail unreachable). `0` when the
    /// interior is degenerate. Fed back via `PaneGeometry::help_body_rows`.
    body_rows: u16,
    /// Each section tab's screen rect in the top-border tab row, paired with its section index —
    /// `(index, cell_rect)`. Derived from the SAME widths `draw_help_overlay` renders the tab Line
    /// with (the `"Help: "` prefix + cumulative `sanitize_control(label)` widths + `HELP_TAB_SEP`), so
    /// the drawn tabs and the hit-test rects can never drift. Each rect is the tab label's own cells
    /// (1 row tall, at `popup.y`); a tab clipped past the popup's right edge is dropped.
    tabs: Vec<(usize, Rect)>,
}

/// Compute the help overlay's layout geometry for the given frame `area` and `help` draw model.
/// This is the **single authoritative place** for the help overlay's sizing + centering — both
/// [`draw_help_overlay`] and [`geometry`] call it, so the drawn rects and the hit-test / clamp
/// geometry are guaranteed to agree (mirrors [`finder_overlay_layout`]).
///
/// Unlike the finder/picker (size-to-content), the help overlay is a **fixed centered box** clamped
/// to the frame — the changelog body is unbounded, so the box does not grow with it; the body
/// scrolls instead.
fn help_overlay_layout(area: Rect, help: &HelpView) -> HelpLayout {
    // Fixed desired size (+ border + uniform padding), then clamp to the frame with a 1-cell margin.
    let want_w = HELP_WANT_INNER_W
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let want_h = HELP_WANT_INNER_H
        .saturating_add(2)
        .saturating_add(PICKER_PADDING * 2);
    let cap_w = area.width.saturating_sub(2);
    let cap_h = area.height.saturating_sub(2);
    let popup = centered_rect_sized(want_w.min(cap_w), want_h.min(cap_h), area);

    let block = modal_frame();
    let inner = block.inner(popup);

    // Section-tab rects in the top-border tab row, derived from the SAME span widths the draw path
    // lays out: a left-aligned `title_top` Line begins at the first interior border column
    // (`popup.x + 1`), starting with the `"Help: "` prefix; each tab is `sanitize_control(label)`
    // wide, separated by `HELP_TAB_SEP`. We walk those widths to place each tab's cell rect, so a
    // click maps to the tab actually drawn (the whole point of the shared helper). Rects fully past
    // the popup's right border are dropped (clipped off-screen, not clickable).
    let tabs = help_tab_rects(popup, &help.labels, help.active);

    // The body fills the whole interior (tabs + footer ride the border, not inner rows). Reserve a
    // 1-cell vertical scrollbar gutter (with a 1-cell gap) only when the body overflows — there is
    // no horizontal overflow because the body wraps. A degenerate (zero-size) interior yields no body.
    if inner.width == 0 || inner.height == 0 {
        return HelpLayout {
            popup,
            body: None,
            vbar: None,
            body_rows: 0,
            tabs,
        };
    }
    // The body wraps (prose), so its height in rendered rows — not raw lines — is what the scroll
    // offset and scrollbar must be measured against. Sum the per-line WRAPPED rows with the EXACT
    // helper the content pane uses (`text_layout::line_wrapped_rows`), so the help clamp and the
    // content clamp can never drift. A long changelog otherwise can't scroll to its last entry
    // (AC-8/AC-9).
    //
    // Two-pass, mirroring the content pane (which measures at its live text width): the wrapped count
    // depends on the width the body is ACTUALLY drawn into, and reserving the 1-col vbar gutter
    // shrinks that width — so a count taken at the full `inner.width` UNDER-counts when the bar shows,
    // leaving the changelog's tail unreachable (FIX-A). Pass 1 estimates at `inner.width` to decide
    // whether the bar is needed; pass 2 recomputes against the post-gutter `text.width` actually drawn.
    let body_rows_at = |w: u16| -> u16 {
        let w = w as usize;
        let rows: usize = help
            .body
            .lines
            .iter()
            .map(|line| crate::text_layout::line_wrapped_rows(line, w))
            .sum();
        rows.min(u16::MAX as usize) as u16
    };
    let needs_v = body_rows_at(inner.width) > inner.height;
    let (text, vbar, _hbar) = bar_layout(inner, needs_v, false);
    // When the box is NOT clamped (terminal ≥ ~76 cols, the common case) AND the body overflows — the
    // real changelog always does, so the vbar is always present — the body is drawn at exactly
    // `help_body_text_width()`, the width the What's New glow render wraps to. Pin that agreement so
    // the shared constant can never silently drift from the `bar_layout` math it models. (A short body
    // with no vbar is drawn at the full interior, which is still ≥ the glow wrap width — fits fine.)
    debug_assert!(
        inner.width < HELP_WANT_INNER_W || vbar.is_none() || text.width == help_body_text_width(),
        "help body text width {} must match help_body_text_width() {} when unclamped + overflowing",
        text.width,
        help_body_text_width(),
    );
    // Recompute against the width the body is genuinely drawn into (post-gutter), so the scroll clamp
    // reaches the true last wrapped row — this now genuinely matches how the content pane measures.
    let body_rows = body_rows_at(text.width);
    HelpLayout {
        popup,
        body: Some(text),
        vbar,
        body_rows,
        tabs,
    }
}

/// Compute each section tab's screen rect in the help overlay's top-border tab row, paired with its
/// section index. This is the single place the tab x-positions are derived; both the draw path (via
/// the tab `Line` it builds with the same spans) and the hit-test (via [`PaneGeometry::help_tabs`])
/// flow from it, so a click can never map to a different tab than the one drawn.
///
/// Layout mirrors [`draw_help_overlay`]'s `title_top`: a left-aligned title begins at the first
/// interior border column (`popup.x + 1`) with the `"{HELP_TITLE}: "` prefix, then each label —
/// `sanitize_control(label)` wide — separated by [`HELP_TAB_SEP`]. A tab whose cells fall entirely
/// past the popup's right border is dropped (ratatui clips it off-screen, so it isn't clickable).
fn help_tab_rects(popup: Rect, labels: &[String], active: usize) -> Vec<(usize, Rect)> {
    // The title row is the popup's top border; left-aligned titles start one cell in from the corner.
    let row = popup.y;
    let mut x = popup.x.saturating_add(1).saturating_add(prefix_width());
    // The rightmost interior column (exclusive of the right border corner): popup.x + width - 1.
    let right_edge = popup.x.saturating_add(popup.width.saturating_sub(1));
    let active_marker_w = HELP_ACTIVE_MARKER.chars().count() as u16;
    let mut out = Vec::with_capacity(labels.len());
    for (i, label) in labels.iter().enumerate() {
        if i > 0 {
            x = x.saturating_add(HELP_TAB_SEP.chars().count() as u16);
        }
        // The active tab is drawn with a leading `▶ ` marker; include it in the tab's
        // hit-test rect (a click on the glyph still switches the right section) and advance past
        // it before placing the label rect.
        let marker_w = if i == active { active_marker_w } else { 0 };
        let label_w = sanitize_control(label).chars().count() as u16;
        let total_w = marker_w.saturating_add(label_w);
        // Keep only a tab that begins before the right border — its visible cells are clickable.
        if total_w > 0 && x < right_edge {
            // Clip the tab's width to what fits before the right border (covers marker + label).
            let visible_w = total_w.min(right_edge.saturating_sub(x));
            out.push((
                i,
                Rect {
                    x,
                    y: row,
                    width: visible_w,
                    height: 1,
                },
            ));
        }
        x = x.saturating_add(total_w);
    }
    out
}

/// The display width (columns) of the help tab row's leading `"{HELP_TITLE}: "` prefix.
fn prefix_width() -> u16 {
    format!("{HELP_TITLE}: ").chars().count() as u16
}

/// Draw the in-app help overlay as a centered, bordered, fixed-size modal over everything else
/// (AC-1, AC-5, AC-11). The interior is the active section's body, scrollable; a vertical
/// scrollbar appears when it overflows. The chrome rides the border:
///   - **Top border:** the section tabs (`HELP_TITLE` is the box label; each label is a tab, the
///     ACTIVE one REVERSED so it is visibly indicated — AC-5).
///   - **Bottom border:** the self-operating key-hints footer (switch + close — AC-11).
///
/// Reuses [`centered_rect_sized`], `PICKER_PADDING`, and the `Clear`/`Block`/`Scrollbar` primitives
/// — no new layout abstraction. The body `Text` is already produced by the controller; this
/// function only lays it out (delegate-rendering, constitution #2).
fn draw_help_overlay(frame: &mut Frame, area: Rect, help: &HelpView) {
    // Delegate all sizing + centering to the shared layout helper, so this and `geometry()` agree.
    let layout = help_overlay_layout(area, help);

    // Top border: the box label followed by the section tabs, the active one REVERSED (AC-5). The
    // hints/labels are static or first-party (no untrusted repo input crosses into the overlay), but
    // `Color::Reset` is set so the tab spans match the body text rather than inheriting the (blue)
    // border tint — the same idiom the picker chrome uses.
    let mut tab_spans: Vec<Span<'static>> = vec![Span::styled(
        format!("{HELP_TITLE}: "),
        Style::new().fg(Color::Reset),
    )];
    for (i, label) in help.labels.iter().enumerate() {
        if i > 0 {
            tab_spans.push(Span::styled(HELP_TAB_SEP, Style::new().fg(Color::Reset)));
        }
        let mut style = Style::new().fg(Color::Reset);
        if i == help.active {
            // The active tab is REVERSED — the visible active-section indicator (AC-5) — AND carries
            // a leading `▶ ` marker so it stays distinguishable with color stripped.
            style = style
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::BOLD);
            tab_spans.push(Span::styled(HELP_ACTIVE_MARKER, style));
        }
        tab_spans.push(Span::styled(sanitize_control(label), style));
    }
    let tabs = Line::from(tab_spans);

    // Bottom border: the self-operating key-hints footer (AC-11), centered, in the body's color.
    let footer =
        Line::styled(sanitize_control(&help.hint), Style::new().fg(Color::Reset)).centered();

    // Clear whatever is beneath the popup so it reads as a true modal (on top of the picker/finder).
    frame.render_widget(Clear, layout.popup);

    let block = modal_frame()
        .title_top(tabs)
        .title_bottom(footer)
        .border_style(modal_border_style());
    frame.render_widget(block, layout.popup);

    if let Some(body_area) = layout.body {
        // The body wraps (prose: the rendered changelog / about text) and scrolls vertically.
        // About is center-aligned (`help.center`); What's New stays left as today.
        let alignment = if help.center {
            ratatui::layout::Alignment::Center
        } else {
            ratatui::layout::Alignment::Left
        };
        frame.render_widget(
            Paragraph::new(help.body.clone())
                .alignment(alignment)
                .wrap(Wrap { trim: false })
                .scroll((help.scroll, 0)),
            body_area,
        );
        // Vertical scrollbar when the body overflows — the same `layout.vbar` rect `geometry` feeds
        // back, so a press/drag on it hit-tests where it is drawn. Tracks the scroll OFFSET
        // (the body has a real offset, like the content pane — unlike the cursor-tracking tree bar).
        // Sized against the WRAPPED row total (`layout.body_rows`), not raw `lines.len()`, so the
        // thumb matches the offset extent the scroll clamp uses (the body is drawn with `wrap`).
        if let Some(track) = layout.vbar {
            draw_vscrollbar(
                frame,
                track,
                layout.body_rows as usize,
                help.scroll as usize,
                body_area.height as usize,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_layout::{clustered_lines, line_wrapped_rows};
    use ratatui::layout::Alignment;

    /// Flatten a line's spans to plain text (drops styling) so a test can read the result of
    /// `patch_char_range` back as a string.
    fn plain(spans: &[Span<'static>]) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The chars a `patch_char_range` result marked selected, in order (the run(s) that carry the
    /// patched style), so a test can assert exactly which characters were highlighted.
    fn selected_text(spans: &[Span<'static>], style: Style) -> String {
        spans
            .iter()
            .filter(|s| s.style == Style::new().patch(style))
            .map(|s| s.content.as_ref())
            .collect()
    }

    fn tree_node(name: &str, depth: usize, label: Option<&str>) -> Node {
        Node {
            path: std::path::PathBuf::from("root").join(name),
            kind: if label.is_some() || depth == 0 {
                NodeKind::Dir
            } else {
                NodeKind::File
            },
            depth,
            expanded: false,
            status: None,
            dir_dirty: false,
            label: label.map(str::to_owned),
        }
    }

    #[test]
    fn a_row_measures_as_wide_as_it_draws() {
        let names = [
            "plain.rs",
            "tab\there",
            "\u{1b}[2Jx",
            "漢字.md",
            "e\u{301}",
            "🦀 crab",
            "café",
        ];
        for name in names {
            for depth in [0, 1, 7] {
                for label in [None, Some("src/main/漢字"), Some("a/b")] {
                    let node = tree_node(name, depth, label);
                    let drawn = tree_row(&node, false, false).width();
                    assert_eq!(tree_row_width(&node), drawn, "{node:?}");
                }
            }
        }
    }

    #[test]
    fn patch_char_range_highlights_only_the_range_across_spans() {
        let hl = crate::highlight::HIGHLIGHT;
        // Two spans "fn " + "main" → chars 0..7; highlight [3, 7) == "main".
        let spans = vec![Span::raw("fn "), Span::raw("main")];
        let out = patch_char_range(&spans, 3, 7, hl);
        assert_eq!(
            plain(&out),
            "fn main",
            "no characters are lost or reordered"
        );
        assert_eq!(
            selected_text(&out, hl),
            "main",
            "exactly [3,7) is highlighted"
        );
    }

    #[test]
    fn patch_char_range_clamps_open_end_and_empty_range() {
        let hl = crate::highlight::HIGHLIGHT;
        let spans = vec![Span::raw("hello")];
        // Open-ended (usize::MAX) highlights to end of line.
        assert_eq!(
            selected_text(&patch_char_range(&spans, 2, usize::MAX, hl), hl),
            "llo"
        );
        // Empty range highlights nothing.
        assert_eq!(selected_text(&patch_char_range(&spans, 3, 3, hl), hl), "");
        assert_eq!(plain(&patch_char_range(&spans, 3, 3, hl)), "hello");
        // Nor does it cut the line, which inside an emoji would draw that in parts.
        let emoji = vec![Span::raw("👩\u{200d}💻")];
        assert_eq!(patch_char_range(&emoji, 1, 1, hl), emoji);
    }

    #[test]
    fn annotation_overview_horizontal_geometry_ignores_row_content() {
        let area = Rect::new(7, 3, 100, 24);
        let short = AnnotationOverviewView {
            rows: vec![AnnotationRowView {
                target: AnnotationTargetView {
                    path: "a.rs".into(),
                    lines: None,
                },
                note: "short".to_string(),
            }],
            cursor: 0,
        };
        let long = AnnotationOverviewView {
            rows: vec![AnnotationRowView {
                target: AnnotationTargetView {
                    path: "src/界\u{1b}[2J.rs".into(),
                    lines: None,
                },
                note: format!("🙂 control\u{7} {}", "very long ".repeat(30)),
            }],
            cursor: 0,
        };

        let short_layout = annotation_overview_layout(area, &short);
        let long_layout = annotation_overview_layout(area, &long);
        assert_eq!(
            (short_layout.popup.x, short_layout.popup.width),
            (long_layout.popup.x, long_layout.popup.width),
            "overview rows cannot move or resize the popup horizontally"
        );
        assert_eq!(short_layout.inner.width, ANNOTATION_MODAL_MAX_INNER_W);
        assert_eq!(Line::from(ANNOTATION_OVERVIEW_FOOTER).width(), 70);
    }

    #[test]
    fn annotation_editor_horizontal_geometry_ignores_mutable_text_and_error() {
        let area = Rect::new(7, 3, 100, 24);
        let target = AnnotationTargetView {
            path: "src/界\u{1b}[2J.rs".into(),
            lines: None,
        };
        let empty = AnnotationEditorView {
            kind: AnnotationEditorKind::Add,
            target: target.clone(),
            text: String::new(),
            cursor: 0,
            error: None,
        };
        let long_text = AnnotationEditorView {
            text: format!("🙂 input\u{7} {}", "very long ".repeat(30)),
            cursor: usize::MAX,
            ..empty.clone()
        };
        let with_error = AnnotationEditorView {
            error: Some(format!("界 error\u{1b}[2J {}", "very long ".repeat(30))),
            ..empty.clone()
        };

        let empty_layout = annotation_editor_layout(area, &empty);
        let long_layout = annotation_editor_layout(area, &long_text);
        let error_layout = annotation_editor_layout(area, &with_error);
        let horizontal = |layout: &AnnotationEditorLayout| (layout.popup.x, layout.popup.width);
        assert_eq!(horizontal(&empty_layout), horizontal(&long_layout));
        assert_eq!(horizontal(&empty_layout), horizontal(&error_layout));

        let expected_inner_w =
            Line::from(format!("Target: {}", annotation_target_text(&empty.target)))
                .width()
                .max(Line::from("Add annotation").width())
                .max(Line::from(ANNOTATION_EDITOR_FOOTER).width()) as u16;
        assert!(expected_inner_w < ANNOTATION_MODAL_MAX_INNER_W);
        assert_eq!(empty_layout.inner.width, expected_inner_w);

        let capped = AnnotationEditorView {
            target: AnnotationTargetView {
                path: format!("src/{}.rs", "long".repeat(40)).into(),
                lines: None,
            },
            ..empty
        };
        assert_eq!(
            annotation_editor_layout(area, &capped).inner.width,
            ANNOTATION_MODAL_MAX_INNER_W,
            "immutable target chrome is capped by the shared modal maximum"
        );
    }

    #[test]
    fn annotation_layouts_clamp_stably_on_narrow_frames() {
        let area = Rect::new(4, 6, 18, 10);
        let target = AnnotationTargetView {
            path: "src/界\u{1b}[2J.rs".into(),
            lines: None,
        };
        let short_overview = AnnotationOverviewView {
            rows: vec![AnnotationRowView {
                target: target.clone(),
                note: "short".to_string(),
            }],
            cursor: 0,
        };
        let long_overview = AnnotationOverviewView {
            rows: vec![AnnotationRowView {
                target: target.clone(),
                note: format!("🙂\u{7}{}", "long".repeat(30)),
            }],
            cursor: 0,
        };
        let empty_editor = AnnotationEditorView {
            kind: AnnotationEditorKind::Edit,
            target: target.clone(),
            text: String::new(),
            cursor: 0,
            error: None,
        };
        let long_editor = AnnotationEditorView {
            text: format!("界\u{1b}[2J{}", "long".repeat(30)),
            cursor: usize::MAX,
            error: Some(format!("🙂\u{7}{}", "error".repeat(30))),
            ..empty_editor.clone()
        };

        let short_layout = annotation_overview_layout(area, &short_overview);
        let long_layout = annotation_overview_layout(area, &long_overview);
        let empty_layout = annotation_editor_layout(area, &empty_editor);
        let long_editor_layout = annotation_editor_layout(area, &long_editor);
        assert_eq!(
            (short_layout.popup.x, short_layout.popup.width),
            (long_layout.popup.x, long_layout.popup.width)
        );
        assert_eq!(
            (empty_layout.popup.x, empty_layout.popup.width),
            (long_editor_layout.popup.x, long_editor_layout.popup.width)
        );
        assert_eq!(short_layout.popup.width, area.width.saturating_sub(2));
        assert_eq!(empty_layout.popup.width, area.width.saturating_sub(2));
    }

    #[test]
    fn annotation_layouts_are_saturating_at_zero_size() {
        let target = AnnotationTargetView {
            path: "src/界\u{1b}[2J.rs".into(),
            lines: None,
        };
        let overview = AnnotationOverviewView {
            rows: vec![AnnotationRowView {
                target: target.clone(),
                note: "🙂 note\u{7}".to_string(),
            }],
            cursor: usize::MAX,
        };
        let editor = AnnotationEditorView {
            kind: AnnotationEditorKind::Add,
            target,
            text: "界\u{1b}[2J".to_string(),
            cursor: usize::MAX,
            error: Some("🙂 error\u{7}".to_string()),
        };
        let zero = Rect::default();
        let list_layout = annotation_overview_layout(zero, &overview);
        let editor_layout = annotation_editor_layout(zero, &editor);
        assert_eq!(list_layout.popup, zero);
        assert_eq!((list_layout.inner.width, list_layout.inner.height), (0, 0));
        assert_eq!(editor_layout.popup, zero);
        assert_eq!(
            (editor_layout.inner.width, editor_layout.inner.height),
            (0, 0)
        );
        let (line, scroll) = annotation_input_line(&editor, 0);
        assert!(line.width() > 0, "input remains representable off-screen");
        assert_eq!(scroll, 0, "zero-width input never underflows its scroll");
    }

    #[test]
    fn annotation_truncation_is_unicode_column_safe() {
        assert_eq!(truncate_display("界🙂abc", 1), "…");
        assert_eq!(truncate_display("界🙂abc", 5), "界🙂…");
        assert_eq!(truncate_display("界🙂abc", 7), "界🙂abc");
        assert_eq!(truncate_display("anything", 0), "");
    }

    #[test]
    fn help_body_text_width_is_the_interior_minus_the_scrollbar_gutter() {
        // The glow `-w` target: the unclamped interior minus the 1-gap + 1-bar vbar gutter.
        assert_eq!(help_body_text_width(), HELP_WANT_INNER_W - 2);
        assert_eq!(help_body_text_width(), 70);
        assert!(
            help_body_text_width() < HELP_WANT_INNER_W,
            "the body text width must be narrower than the full interior (gutter reserved)"
        );
        assert!(
            help_body_text_width() > 0,
            "the body text width must be a usable positive column count"
        );
    }

    #[test]
    fn help_body_text_width_matches_the_drawn_body_on_a_wide_frame() {
        use ratatui::text::{Line, Text};
        // A body tall enough to overflow the fixed box → the vbar is present, so the drawn body
        // width equals `help_body_text_width()`. This pins the shared constant to the SAME width
        // `help_overlay_layout` actually draws (and that the glow `-w` is given), preventing drift.
        let body = Text::from(
            (0..200)
                .map(|i| Line::from(format!("line {i}")))
                .collect::<Vec<_>>(),
        );
        let help = HelpView {
            active: 0,
            labels: vec!["What's New".to_string(), "About".to_string()],
            body,
            scroll: 0,
            hint: "x".to_string(),
            center: false,
        };
        // A frame comfortably wider than the fixed box so it is NOT clamped.
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let layout = help_overlay_layout(area, &help);
        let body_rect = layout.body.expect("a non-degenerate body");
        assert!(layout.vbar.is_some(), "an overflowing body shows the vbar");
        assert_eq!(
            body_rect.width,
            help_body_text_width(),
            "the drawn body width must equal the shared help_body_text_width()"
        );
    }

    #[test]
    fn a_width_the_caller_measured_is_not_measured_again() {
        let mut preview = PreviewProjection::new("file", Text::raw("one\nthree"));
        assert_eq!(preview.max_line_width(), 5);
        preview.max_width = Some(80);
        assert_eq!(preview.max_line_width(), 80);
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn chance(&mut self) -> bool {
            self.below(2) == 0
        }

        fn line(&mut self, units: &[&str]) -> Line<'static> {
            let colors = [Color::Reset, Color::Red, Color::Blue];
            let spans = (0..self.below(5)).map(|_| {
                let text: String = (0..self.below(9))
                    .map(|_| units[self.below(units.len())])
                    .collect();
                Span::styled(text, Style::new().fg(colors[self.below(3)]))
            });
            let mut line = Line::from(spans.collect::<Vec<_>>());
            if self.chance() {
                line = line.style(Style::new().add_modifier(Modifier::ITALIC));
            }
            line.alignment = self.alignment();
            line
        }

        /// Mostly none, as in a real preview.
        fn alignment(&mut self) -> Option<Alignment> {
            [
                None,
                None,
                None,
                Some(Alignment::Center),
                Some(Alignment::Right),
            ][self.below(5)]
        }
    }

    /// Draw a preview the direct way: overlay every line of the file, then let ratatui skip to the
    /// scroll offset. What [`draw_content_text`] must be indistinguishable from.
    fn draw_every_line(
        frame: &mut Frame,
        text: Rect,
        preview: &PreviewProjection,
        ranges: &[LineRange],
    ) {
        let annotated = apply_annotation_lines(&preview.content.lines, 0, ranges);
        let content = if let Some(ls) = &preview.line_select {
            Text::from(apply_line_select(&annotated, 0, ls))
        } else if let Some(cs) = &preview.selection {
            Text::from(apply_char_selection(&annotated, 0, cs))
        } else if let Some(cs) = &preview.search {
            Text::from(crate::highlight::apply(&annotated, &cs.matches, cs.current))
        } else if !ranges.is_empty() {
            Text::from(annotated)
        } else {
            (*preview.content).clone()
        };
        let mut content = Paragraph::new(content).scroll((preview.scroll, preview.hscroll));
        if preview.wrap {
            content = content.wrap(Wrap { trim: false });
        }
        frame.render_widget(content, text);
        let every_line = 0..preview.content.lines.len();
        let rows = preview.rows_at(text.width);
        draw_blank_annotation_cells(frame, text, preview, ranges, &rows, every_line);
    }

    /// What a frame costs must not depend on how long the file is: it builds no more lines than the
    /// pane has rows, wherever it is scrolled to, and all of those that show.
    #[test]
    fn a_frame_builds_only_the_lines_that_show() {
        let lines = vec![Line::raw("one two three four"); 1_000];
        for (rows, rows_per_line) in [
            (RowMap::PerLine(lines.len()), 1),
            (
                RowMap::Wrapped(Arc::new(WrapIndex::new(&lines, 8, None))),
                3,
            ),
        ] {
            assert_eq!(rows.total(), lines.len() * rows_per_line);
            for height in 1..8 {
                for scroll in [0, 1, 2, 500, rows.total() - 3, rows.total(), 60_000] {
                    let (visible, skipped) =
                        visible_lines(&rows, lines.len(), scroll as u16, height);
                    let context = format!("{height} rows from {scroll}: {visible:?}");
                    assert!(visible.len() <= height as usize, "{context}");
                    let shown = scroll..(scroll + height as usize).min(rows.total());
                    if !shown.is_empty() {
                        assert_eq!(visible.start, shown.start / rows_per_line, "{context}");
                        assert_eq!(
                            visible.end,
                            (shown.end - 1) / rows_per_line + 1,
                            "{context}"
                        );
                        assert_eq!(skipped as usize, scroll % rows_per_line, "{context}");
                    }
                }
            }
        }
    }

    /// Building only the lines on screen must draw the same cells, symbols and styles alike, as
    /// building all of them: for every overlay, wrapped or not, at any scroll offset (past the end
    /// included), pane size, gutter and mix of wide, clustered and breakable text.
    #[test]
    fn drawing_only_the_visible_lines_draws_the_same_cells_as_drawing_every_line() {
        let units = [
            "word",
            "a",
            " ",
            "    ",
            "12 ",
            "汉字",
            "é",
            "-",
            "e\u{301}",
            "👩\u{200d}💻",
            "👍🏽",
            "❤\u{fe0f}",
            "\u{200b}",
            "\u{a0}",
            "🇩🇪",
        ];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut scrolled_into_a_line = 0;
        for case in 0..6_000 {
            let overlay = rng.below(6);
            let lines: Vec<Line> = (0..rng.below(14)).map(|_| rng.line(&units)).collect();
            let (count, width, height) = (
                lines.len(),
                2 + rng.below(18) as u16,
                1 + rng.below(7) as u16,
            );
            let plain_lines: Vec<String> = lines.iter().map(|line| plain(&line.spans)).collect();
            let mut content = Text::from(lines);
            if rng.chance() {
                content = content.style(Style::new().bg(Color::Green));
                content.alignment = rng.alignment();
            }
            let mut preview = PreviewProjection::new("file", content);
            preview.wrap = rng.chance();
            preview.scroll = rng.below(24) as u16;
            preview.hscroll = if preview.wrap {
                0
            } else {
                rng.below(12) as u16
            };
            let line = |rng: &mut Rng| 1 + rng.below(count.max(1) + 1);
            let (start, end) = (line(&mut rng), line(&mut rng));
            let (start, end) = (start.min(end), start.max(end));
            let char_sel = CharSelView {
                start_line: start,
                start_col: rng.below(6),
                end_line: end,
                end_col: 6 + rng.below(20),
                gutter: rng.below(3),
            };
            match overlay {
                1 => {
                    // The last four match a part of a cluster.
                    let query = ["word", "a", "汉", "-", "💻", "👍", "❤", "🇪"][rng.below(8)];
                    let matches = crate::search::find_matches(query, &plain_lines);
                    let current = rng.below(matches.len() + 1);
                    preview.search = Some(ContentSearch { matches, current });
                }
                2 => preview.selection = Some(char_sel),
                3..=5 => {
                    preview.line_select = Some(LineSelectView {
                        marker: if rng.chance() { start } else { end },
                        start,
                        end,
                        char_sel: (overlay == 3).then_some(char_sel),
                        passive: overlay == 5,
                    });
                }
                _ => {}
            }
            let ranges: Vec<LineRange> = if rng.chance() {
                vec![LineRange::new(start, end).unwrap()]
            } else {
                Vec::new()
            };
            // A layout for another width must be ignored, one for this width used.
            if preview.wrap && rng.chance() {
                let marked = preview
                    .line_select
                    .as_ref()
                    .and_then(LineSelectView::marked_lines);
                let index =
                    WrapIndex::new(&preview.content.lines, width + rng.below(2) as u16, marked);
                preview.wrap_index = Some(Arc::new(index));
            }

            let draw = |every_line: bool| {
                // One column of room for a row the widget lets overhang the pane.
                let backend = ratatui::backend::TestBackend::new(width + 1, height);
                let mut terminal = ratatui::Terminal::new(backend).unwrap();
                terminal
                    .draw(|frame| {
                        let text = Rect::new(0, 0, width, height);
                        if every_line {
                            draw_every_line(frame, text, &preview, &ranges);
                        } else {
                            let rows = preview.rows_at(width);
                            draw_content_text(frame, text, &preview, &rows, true, &ranges);
                        }
                    })
                    .unwrap();
                terminal.backend().buffer().clone()
            };
            assert_eq!(
                draw(false),
                draw(true),
                "case {case}: overlay {overlay}, wrap {}, scroll {}, hscroll {}, {width}x{height}, \
                 lines {start}-{end}, {plain_lines:?}",
                preview.wrap,
                preview.scroll,
                preview.hscroll,
            );
            scrolled_into_a_line +=
                usize::from(preview.rows_at(width).locate(preview.scroll as usize).1 > 0);
        }
        assert!(
            scrolled_into_a_line > 200,
            "the cases must reach the middle of wrapped lines, got {scrolled_into_a_line}"
        );
    }

    /// As `highlight::a_match_on_part_of_an_emoji_does_not_change_the_rows_of_its_line`, for a
    /// character selection.
    #[test]
    fn a_selection_of_part_of_an_emoji_does_not_change_the_rows_of_its_line() {
        for line in clustered_lines() {
            let chars = plain(&line.spans).chars().count();
            for caret in 0..=chars {
                let style = crate::highlight::HIGHLIGHT;
                let nothing = patch_char_range(&line.spans, caret, caret, style);
                assert_eq!(selected_text(&nothing, style), "", "{line:?} at {caret}");
            }
            for lo in 0..chars {
                for hi in lo + 1..=chars {
                    let style = crate::highlight::HIGHLIGHT;
                    let marked = Line::from(patch_char_range(&line.spans, lo, hi, style));
                    let context = format!("{line:?} at {lo}..{hi}");
                    for width in 1..14 {
                        assert_eq!(
                            line_wrapped_rows(&marked, width),
                            line_wrapped_rows(&line, width),
                            "{context}, {width} columns"
                        );
                    }
                    assert_eq!(plain(&marked.spans), plain(&line.spans), "{context}");
                    let wanted: String = plain(&line.spans).chars().take(hi).skip(lo).collect();
                    assert!(
                        selected_text(&marked.spans, style).contains(&wanted),
                        "{context}"
                    );
                }
            }
        }
    }

    /// The rows counted for line-select are those of the lines its overlay draws, whichever lines it
    /// marks: a row can break at the blank before an unmarked line, never at a marked line's glyph.
    #[test]
    fn line_select_rows_are_those_of_the_lines_its_overlay_draws() {
        let lines: Vec<Line> = ["  abcdefghijkl", "x", "", "    let a = 1;", " y z"]
            .into_iter()
            .map(Line::raw)
            .collect();
        for width in 1..20 {
            for start in 1..=lines.len() {
                for end in start..=lines.len() {
                    // A passive range is only marked by its colors and draws no column.
                    for (marker, passive) in [(start, false), (end, false), (start, true)] {
                        let select = LineSelectView {
                            marker,
                            start,
                            end,
                            char_sel: None,
                            passive,
                        };
                        let index = WrapIndex::new(&lines, width, select.marked_lines());
                        let rows = RowMap::Wrapped(Arc::new(index));
                        for (at, drawn) in apply_line_select(&lines, 0, &select).iter().enumerate()
                        {
                            assert_eq!(
                                rows.row_of(at + 1) - rows.row_of(at),
                                line_wrapped_rows(drawn, width.into()),
                                "line {at} at {width} columns, {start}..={end} from {marker}, \
                                 passive {passive}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The caller's layout is used as it is when it is for the width and the marks being drawn, so a
    /// frame does not lay the file out again, and never otherwise.
    #[test]
    fn only_a_layout_for_the_width_and_marks_being_drawn_is_reused() {
        let mut preview = PreviewProjection::new("file", Text::raw("  abcdefghijkl\nx"));
        preview.wrap = true;
        let mut select = LineSelectView {
            marker: 1,
            start: 1,
            end: 1,
            char_sel: None,
            passive: false,
        };
        preview.line_select = Some(select.clone());
        let kept = Arc::new(WrapIndex::new(
            &preview.content.lines,
            10,
            select.marked_lines(),
        ));
        preview.wrap_index = Some(Arc::clone(&kept));
        let index_at = |preview: &PreviewProjection, width| {
            preview.rows_at(width).into_wrap_index().expect("it wraps")
        };
        assert!(Arc::ptr_eq(&index_at(&preview, 10), &kept));

        let lines = preview.content.lines.clone();
        let fresh =
            |width, select: &LineSelectView| WrapIndex::new(&lines, width, select.marked_lines());
        assert_eq!(*index_at(&preview, 11), fresh(11, &select));
        (select.marker, select.start, select.end) = (2, 2, 2);
        preview.line_select = Some(select.clone());
        assert_ne!(*kept, fresh(10, &select), "the marks decide the rows here");
        assert_eq!(*index_at(&preview, 10), fresh(10, &select));
    }
}
