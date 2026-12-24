//! The line-select modal: its in-progress selection state, the enter/exit transitions on the
//! Controller, and the two confirm paths. `Enter` copies the selection's `path:line` /
//! `path:start-end` REFERENCE, while `y`/`Y` copy the selected lines' CONTENT (the actual file
//! text). One selection, two products, one keystroke apart.

use super::*;
use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

/// Format `rel_path` plus a 1-based line selection as `"<rel>:<n>"` for a single line
/// (`start == end`) or `"<rel>:<lo>-<hi>"` for a range, normalizing `start`/`end` to ascending
/// order first so a selection dragged either direction reads the same. Pure formatting only —
/// no sanitization of `rel_path` (the copy adapter handles that before this is called).
pub(crate) fn format_line_reference(rel_path: &str, start: usize, end: usize) -> String {
    let (lo, hi) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    if lo == hi {
        format!("{rel_path}:{lo}")
    } else {
        format!("{rel_path}:{lo}-{hi}")
    }
}

/// Strip a leading line-number gutter (as the syntax renderer adds — `bat --style=numbers` prints
/// a right-aligned number then a separator before each source line) from one rendered line's plain
/// text, given the 1-based source line number `n` that line displays.
///
/// Self-validating: it only strips when the digits immediately after the right-align padding EQUAL
/// `n` **and** are followed by a real separator (a space, and/or a box-drawing `│`/`|` with its
/// spaces). So a renderer that adds no gutter (the plain-text fallback, or the test stubs), or a
/// code line that merely happens to start with some other digits, is returned unchanged — and the
/// code's OWN leading indentation, which sits after the single separator, is preserved intact.
fn strip_line_gutter(plain: &str, n: usize) -> &str {
    let after_pad = plain.trim_start_matches(' ');
    let Some(rest) = after_pad.strip_prefix(&n.to_string()) else {
        return plain;
    };
    // The gutter number must be followed by a separator; otherwise this isn't a gutter.
    let mut rest = rest;
    let mut saw_sep = false;
    if let Some(r) = rest.strip_prefix(' ') {
        rest = r;
        saw_sep = true;
    }
    if let Some(r) = rest.strip_prefix('│').or_else(|| rest.strip_prefix('|')) {
        rest = r.strip_prefix(' ').unwrap_or(r);
        saw_sep = true;
    }
    if saw_sep { rest } else { plain }
}

/// Drop control characters from one line of untrusted file text while keeping `\t`, so
/// indentation survives the AC-16 scrub. The per-line counterpart of
/// [`crate::text_layout::sanitize_control`] (which would also eat tabs and newlines); callers
/// join lines with `\n` AFTER filtering so line structure survives.
fn filter_control_keep_tabs(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect()
}

/// The char index within `line` displayed at 0-based display column `col`, counted from the char
/// `first` its row starts with. Used to turn a mouse column into a character position for click-drag
/// selection. Clamps to the char count when `col` is at/past the end (a caret at end-of-line).
///
/// Terminal coordinates are display cells, not character indices. Sum the cells ratatui draws each
/// grapheme in, so a CJK glyph consumes its two cells but remains one char-indexed selection unit,
/// and an emoji made of several chars is selected whole or not at all. The spans are drawn one by
/// one, so an emoji whose parts are styled differently is drawn, and selected, in parts. A pointer
/// inside a multi-cell glyph resolves to the caret before it; its right boundary resolves after it.
fn char_at_col(line: &Line<'_>, first: usize, col: usize) -> usize {
    let (mut used, mut index) = (0, 0);
    for span in &line.spans {
        let text = filter_control_keep_tabs(&span.content);
        for (nth, part) in text.split('\t').enumerate() {
            index += usize::from(nth > 0); // the tab before this part, which ratatui does not draw
            for grapheme in Span::raw(part).styled_graphemes(Style::new()) {
                if index >= first {
                    used += grapheme.symbol.cell_width() as usize;
                    if col < used {
                        return index;
                    }
                }
                index += grapheme.symbol.chars().count();
            }
        }
    }
    index
}

impl Controller {
    /// Enter line-select mode with the marker on the top *visible* source line (AC-1, AC-15).
    ///
    /// - **Source view, up to date** (`SyntaxContent` AND `applied_seq == latest_seq`): the
    ///   line→row mapping is valid now, so open synchronously at
    ///   `line_at_content_row(active_interaction.vertical_scroll)`, clamped into `[1, line_count]`
    ///   so an empty/short file still yields line 1. The selection starts collapsed (anchor == marker).
    /// - **Transformed view, or a source render still in flight**: a source line has no display row in
    ///   a transformed view (RenderedMarkdown / Diff / FullDiff), and a still-in-flight source render
    ///   holds stale content — either way the marker can't be placed now. If the view is transformed,
    ///   switch this file to the source-mapped content view (`SyntaxContent` override + re-render);
    ///   then queue the entry against the dispatched render's seq. [`poll`](Controller::poll) opens the
    ///   modal at the top visible source line once that render lands (the same seq-guard `pending_goto`
    ///   uses). This faithfully mirrors the proven go-to-line auto-switch machinery.
    ///
    /// Read-only: touches only in-memory modal / view-override / scroll state.
    pub fn enter_line_select_at_top(&mut self) {
        // Reset double-click state (mirrors open_finder/open_help): a tree click made just before
        // entry must not pair with the FIRST content click inside the mode as a double-click —
        // `is_double_click` only compares the row, not the column/pane, so a stale prior-context
        // click could otherwise fire `copy_line_content` (copy + close) before the marker is
        // ever placed. Cleared here, at the top of entry, so BOTH the synchronous path below and
        // the deferred auto-switch path are covered: the clear happens when entry begins,
        // not when the (possibly-deferred) modal actually opens.
        self.last_click = None;
        // Drop any ambient selection AND in-flight drag so L mode starts clean: a still-held ambient
        // press left `drag = Some(ContentSelect)`, which the mouse drag arm would otherwise honor and
        // use to extend this freshly-opened L-mode selection from a press never made in L mode.
        self.active_interaction.selection = None;
        self.drag = None;
        let source_mapped = self.selected_view_mode() == Some(ViewMode::SyntaxContent);
        if source_mapped && self.applied_seq == self.latest_seq {
            let last = self.active_lines().len().max(1);
            let top = self
                .line_at_content_row(self.active_interaction.vertical_scroll as usize)
                .clamp(1, last);
            self.modal = Modal::LineSelect(PreviewSelection::new(top));
        } else if let Some(path) = self
            .tree
            .selected()
            .filter(|node| node.kind == NodeKind::File)
            .map(|node| node.path.clone())
        {
            // Either a transformed view (no 1:1 source→display row) or a source render still in flight
            // (the override reports SyntaxContent before its render lands). Switch the view only when we
            // must (a transformed view), then queue the entry against the dispatched render's seq;
            // `poll` opens the modal once the matching source-mapped render lands (AC-15). `dispatch_render`
            // bumps `latest_seq`, so read it AFTER the (re)dispatch — mirrors `pending_goto`.
            if !source_mapped {
                if self.tree.drop_vanished_selection() {
                    self.dispatch_render();
                    return;
                }
                self.overrides.insert(path.clone(), ViewMode::SyntaxContent);
                self.dispatch_render();
                if !self.active_display.is_loading()
                    || self.tree.selected().as_ref().map(|n| n.path.as_path())
                        != Some(path.as_path())
                {
                    return;
                }
            } else if !(self.active_display.is_loading()
                || self.reflow_seq == Some(self.latest_seq))
            {
                return;
            }
            self.pending_line_select = Some(self.latest_seq);
        }
    }

    /// Join the plain text of the currently-selected 1-based source lines `[start, end]` with `\n`.
    ///
    /// Line-select forces the source-mapped content view (`SyntaxContent`), so each
    /// `active_lines()` entry is exactly one source line. The selection indexes straight into
    /// it (`line - 1`). For each selected line we (1) join its spans' text, (2) drop any residual
    /// control char **while keeping `\t`** so indentation survives, and (3) strip the syntax
    /// renderer's line-number gutter via [`strip_line_gutter`] so the copy is the source text
    /// alone — not `bat`'s `   1 …` decoration. The `\n` joins are added only *after* that
    /// per-line work so line structure survives (a whole-string `sanitize_control` would eat the
    /// newlines/tabs — hence the per-line approach). Bounds are clamped into `[1, line_count]`; an
    /// empty body yields an empty string.
    fn selected_lines_text(&self, start: usize, end: usize) -> String {
        let total = self.active_lines().len();
        if total == 0 {
            return String::new();
        }
        let lo = start.max(1).min(total);
        let hi = end.max(1).min(total);
        (lo..=hi)
            .map(|n| {
                // Prefer the retained SOURCE line (byte-faithful: real tabs, no renderer
                // decoration, no gutter to strip) — the control filter still applies, since file
                // bytes are untrusted (AC-16). Fall back to display extraction + gutter strip
                // when no source is retained (transformed views / providers without it).
                if let Some(src) = self.source_line(n) {
                    return filter_control_keep_tabs(src);
                }
                let plain = self.filtered_display_line(n);
                let gutter = self.gutter_len_of(&plain, n);
                plain.chars().skip(gutter).collect()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The retained raw source text of 1-based displayed line `n`, when the current content is
    /// source-mapped (see [`RenderResult::source`]); `None` otherwise. `active_source()` matches
    /// `active_lines()`, so `Some` means index `n - 1` is displayed line `n`'s source.
    fn source_line(&self, n: usize) -> Option<&str> {
        self.active_source()
            .and_then(|src| src.get(n - 1))
            .map(String::as_str)
    }

    /// Width (in chars) of the renderer's line-number gutter on displayed line `n`, given that
    /// line's already-extracted plain text. **Source-anchored when possible**: the syntax renderer
    /// emits the source line verbatim after its gutter, so if the displayed line ends with the
    /// (control-filtered) source text, the gutter is exactly the length difference — no guessing,
    /// and immune to the heuristic's one false positive (a gutter-less line that happens to start
    /// with its own line number). When the anchor can't apply — no retained source, or the
    /// renderer transformed the text (e.g. `bat` expands tabs, so a tab-bearing line won't match)
    /// — fall back to the self-validating [`strip_line_gutter`] heuristic.
    fn gutter_len_of(&self, displayed: &str, n: usize) -> usize {
        // A line-number gutter exists ONLY behind a `SyntaxContent` render (`bat --style=numbers`),
        // which is exactly when the raw source is retained (see `RenderResult::source`). Every
        // other view (rendered markdown, diff, plain-text fallback, binary) has NO gutter and no
        // source, so there is nothing to strip: return 0 rather than run the digit heuristic, which
        // would otherwise drop a legitimate leading "N " from a copied line that happens to begin
        // with its own display-line number.
        let Some(src) = self.source_line(n) else {
            return 0;
        };
        let src = filter_control_keep_tabs(src);
        if displayed.ends_with(src.as_str()) {
            return displayed.chars().count() - src.chars().count();
        }
        // Source retained but the renderer transformed the line (e.g. `bat` expanded tabs, so it no
        // longer ends with the raw source): the gutter is real but unanchorable, so fall back to
        // the self-validating digit heuristic.
        let code = strip_line_gutter(displayed, n);
        displayed.chars().count() - code.chars().count()
    }

    /// The plain text of 1-based source line `n` (its spans joined), with residual control chars
    /// dropped but `\t` kept. Includes the syntax renderer's gutter — callers strip it via
    /// [`gutter_len_of`](Self::gutter_len_of). Caller guarantees `n` is in
    /// `[1, active_lines().len()]`.
    fn filtered_display_line(&self, n: usize) -> String {
        let joined: String = self.active_lines()[n - 1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        filter_control_keep_tabs(&joined)
    }

    /// Map a screen `(col, row)` to a `(source line, char caret)` for mouse selection — used by both
    /// the L-mode drag and the ambient content-pane drag. The row maps to a source line exactly as
    /// [`handle_line_select_mouse`](Self::handle_line_select_mouse) does; the column subtracts the
    /// pane origin and whatever leading glyph columns the ACTIVE overlay prepends
    /// ([`content_overlay_glyph_cols`](Self::content_overlay_glyph_cols) — 1 in L mode, 0 ambient),
    /// adds any horizontal scroll, then resolves to a char caret in the displayed line. Clamped to
    /// `[1, line_count]` for the line and `[0, line_len]` for the caret.
    ///
    /// The char caret is an index into the *displayed* line (gutter included); the copy path strips
    /// the gutter afterward. Wrap-correct: unwrapped, the column indexes the line directly; under
    /// wrap, the clicked display row is located within the line via
    /// [`WrapIndex::row_starts`], whose rows break where the drawn ones do, so the caret lands on the
    /// character actually under the cursor.
    pub(crate) fn char_at_content_col(&self, col: u16, row: u16) -> (usize, usize) {
        if self.active_lines().is_empty() {
            return (1, 0); // no content to index (line-select can't open on an empty pane anyway)
        }
        let last = self.active_lines().len();
        let top = self.geom.content_inner.map_or(row, |c| c.y);
        let x = self.geom.content_inner.map_or(0, |c| c.x);
        let display_row =
            self.active_interaction.vertical_scroll as usize + row.saturating_sub(top) as usize;
        let line = self.line_at_content_row(display_row).clamp(1, last);
        // The pane-relative column, plus any horizontal scroll. The active overlay's leading glyph
        // column(s) (see `content_overlay_glyph_cols`) are subtracted per display row below — they
        // sit on the FIRST row only.
        let within =
            (col.saturating_sub(x)) as usize + self.active_interaction.horizontal_scroll as usize;
        let overlay = self.content_overlay_glyph_cols();
        let text = &self.active_lines()[line - 1];
        let rows = self.active_rows();
        let RowMap::Wrapped(index) = &rows else {
            // The whole line is display row 0, so the overlay glyph precedes it.
            return (line, char_at_col(text, 0, within.saturating_sub(overlay)));
        };
        // Under wrap a source line spans several display rows; the caret is the clicked row's START
        // char plus the column, clamped into that row's span so a click past a row's end lands at its
        // end, not on the next row. The overlay column precedes the FIRST display row only, so it is
        // subtracted from the column on row 0 and NOT on continuation rows — its effect on where
        // later rows break is already part of the layout.
        let starts = index.row_starts(line - 1, text);
        // Keep a stale geometry calculation from indexing past the layout rows during a resize.
        let row_within = display_row
            .saturating_sub(rows.row_of(line - 1))
            .min(starts.len() - 1);
        let base = starts[row_within];
        let seg_end = starts.get(row_within + 1).copied().unwrap_or(usize::MAX);
        let col_in_row = if row_within == 0 {
            within.saturating_sub(overlay)
        } else {
            within
        };
        (line, char_at_col(text, base, col_in_row).min(seg_end))
    }

    /// Leading columns the active content overlay prepends before the text, so a mouse column maps
    /// back to a caret: L mode draws a 1-col ▶/│ gutter glyph, the ambient overlay none — which is
    /// exactly `line_select_active()`.
    fn content_overlay_glyph_cols(&self) -> usize {
        if self.line_select_active() { 1 } else { 0 }
    }

    /// The lines L mode marks, for the wrapped layout to count its overlay column on every line.
    pub(super) fn marked_lines(&self) -> Option<MarkedLines> {
        self.modal.line_select().map(|state| {
            let (start, end) = state.selection();
            MarkedLines {
                marker: state.marker(),
                start,
                end,
            }
        })
    }

    /// Auto-copy an ambient selection on the drag's release, leaving the highlight standing for
    /// feedback (the L-mode confirm instead closes the mode). Reuses
    /// [`char_selection_text`](Self::char_selection_text), so the gutter handling / control-byte
    /// scrub match the L-mode copy. Copies nothing for a non-file selection (a directory / empty
    /// tree shows guidance with no file node) or an empty span. NB the `is_file` guard does NOT
    /// cover the "Rendering…" placeholder (a file *is* selected mid-render) —
    /// `handle_column_mouse` blocks seeding a selection while a render is in flight instead.
    pub(super) fn copy_content_selection(&mut self) -> Effects {
        let Some((lo, hi)) = self
            .active_interaction
            .selection
            .as_ref()
            .map(|s| s.char_span())
        else {
            return Effects::redraw();
        };
        let is_file = self
            .tree
            .selected()
            .is_some_and(|node| node.kind == NodeKind::File);
        if !is_file {
            return Effects::redraw();
        }
        let text = self.char_selection_text(lo, hi);
        if text.is_empty() {
            return Effects::redraw();
        }
        self.action_notice = Some(match self.clipboard.copy(&text) {
            Ok(()) => "Copied selection".to_string(),
            Err(e) => format!("Could not copy selection: {e}"),
        });
        Effects::redraw()
    }

    /// Width of the syntax renderer's line-number gutter on 1-based source `line` (0 with no gutter —
    /// plain-text fallback / test stubs — or empty content). Both char-selection overlays subtract it
    /// so a highlight never paints the gutter. `line` is clamped into `[1, line_count]`.
    pub(crate) fn content_gutter_len(&self, line: usize) -> usize {
        let total = self.active_lines().len();
        if total == 0 {
            return 0;
        }
        let n = line.clamp(1, total);
        let displayed = self.filtered_display_line(n);
        self.gutter_len_of(&displayed, n)
    }

    /// The gutter width on the L-mode marker line — [`content_gutter_len`](Self::content_gutter_len)
    /// measured off the active line-select marker. `0` when line-select is inactive or content is
    /// empty. The Presenter uses it for the L-mode character-selection highlight.
    pub(crate) fn selection_gutter_len(&self) -> usize {
        let Some(s) = self.modal.line_select() else {
            return 0;
        };
        self.content_gutter_len(s.marker())
    }

    /// The text of a character-granular selection from `(lo_line, lo_col)` to `(hi_line, hi_col)`
    /// (both ordered ascending, char carets into the displayed line). The gutter is stripped per
    /// line and the carets are re-based into the ungutter'd code, so the copy is source text alone:
    /// the tail of the first line, whole middle lines, and the head of the last, joined by `\n`.
    /// A collapsed selection (same line and caret) yields the empty string.
    ///
    /// Deliberately extracts from the DISPLAYED text (what-you-see-is-what-you-copy — the carets
    /// are display positions, so the copy is exactly the glyphs the user swept), with the gutter
    /// width source-anchored via [`gutter_len_of`](Self::gutter_len_of). Whole-line copies
    /// ([`selected_lines_text`](Self::selected_lines_text)) are the byte-faithful, source-backed
    /// path.
    fn char_selection_text(
        &self,
        (lo_line, lo_col): (usize, usize),
        (hi_line, hi_col): (usize, usize),
    ) -> String {
        let total = self.active_lines().len();
        if total == 0 {
            return String::new();
        }
        let lo_line = lo_line.clamp(1, total);
        let hi_line = hi_line.clamp(1, total);
        (lo_line..=hi_line)
            .map(|n| {
                let displayed = self.filtered_display_line(n);
                let gutter = self.gutter_len_of(&displayed, n);
                let chars: Vec<char> = displayed.chars().skip(gutter).collect();
                let start = if n == lo_line {
                    lo_col.saturating_sub(gutter)
                } else {
                    0
                };
                let end = if n == hi_line {
                    hi_col.saturating_sub(gutter)
                } else {
                    chars.len()
                };
                let start = start.min(chars.len());
                let end = end.min(chars.len()).max(start);
                chars[start..end].iter().collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The root-relative path of the file whose lines are on screen: what a line selection's
    /// numbers index. Not the tree's selection, which a focus-gain can move under an open
    /// selection when the file is deleted elsewhere. `None` when no file preview is displayed.
    pub(super) fn displayed_file(&self) -> Option<PathBuf> {
        self.active_document()
            .map(|doc| doc.origin().root_relative_path().to_path_buf())
    }

    /// Copy the current line reference for the displayed file to the clipboard and close the mode
    /// (the `Enter` confirm; `y`/`Y` copy the CONTENT instead, see
    /// [`copy_line_content`](Self::copy_line_content)). Mirrors [`copy_path`](Controller::copy_path):
    /// build the `path:line` / `path:start-end` reference, run it through
    /// [`sanitize_control`](crate::text_layout::sanitize_control) **before** it reaches the
    /// clipboard *or* the notice (AC-16 — a crafted file name may carry ESC/newline), then surface
    /// the outcome as a transient notice ("Copied …" on `Ok` / a failure message on `Err`,
    /// AC-10/AC-11). A character-granular (mouse) selection references the lines its span covers —
    /// the drag's line range is exactly [`line_selection`](Self::line_selection).
    ///
    /// Guards the no-real-file case exactly as [`copy_line_content`](Self::copy_line_content)
    /// does: no active selection or no displayed file ⇒ copy nothing, [`Effects::noop`] — never
    /// fabricate a reference. Read-only (AC-17): touches only the clipboard and in-memory
    /// notice / modal state. The mode closes on **both** `Ok` and `Err` (via
    /// [`exit_line_select`](Self::exit_line_select)) so `Enter` is a completed action.
    pub fn copy_line_reference(&mut self) -> Effects {
        // Both an active selection AND a displayed file are required; otherwise there is no
        // reference to copy — do not fabricate one.
        let Some((start, end)) = self.line_selection() else {
            return Effects::noop();
        };
        let Some(rel_path) = self.displayed_file() else {
            return Effects::noop();
        };

        let raw = format_line_reference(&rel_path.to_string_lossy(), start, end);
        // Sanitize the WHOLE reference before it reaches the clipboard OR the notice (AC-16) — the
        // path segment is untrusted, exactly as in `copy_path`.
        let text = crate::text_layout::sanitize_control(&raw);
        self.action_notice = Some(match self.clipboard.copy(&text) {
            Ok(()) => format!("Copied {text}"),
            Err(e) => format!("Could not copy line reference: {e}"),
        });
        self.exit_line_select();
        Effects::redraw()
    }

    /// Copy the selected content to the clipboard and close the mode (the `y` / `Y`
    /// confirm — `Enter` copies the REFERENCE instead, see
    /// [`copy_line_reference`](Self::copy_line_reference)). Whole lines for a keyboard (line-granular) selection via
    /// [`selected_lines_text`](Self::selected_lines_text), or the exact character span for a mouse
    /// drag via [`char_selection_text`](Self::char_selection_text). Surfaces a concise outcome
    /// notice — the line range or "selection", NOT the content itself, which may be many lines
    /// ("Copied line 5" / "Copied lines 5-8" / "Copied selection" on `Ok`; a failure message on
    /// `Err`, AC-10/AC-11).
    ///
    /// Guards the no-real-file case: the mode can be open without a displayed file (the guidance
    /// screen is non-empty), so if there is no active selection or no file preview is up, copy nothing and return [`Effects::noop`] rather than copy the guidance text.
    /// Read-only (AC-17): touches only the clipboard and in-memory notice / modal state.
    ///
    /// The mode closes on **both** `Ok` and `Err` (via [`exit_line_select`](Self::exit_line_select))
    /// so the confirm is a completed action that returns to normal navigation — consistent with the
    /// finder/picker/prompt confirm paths; the notice conveys the outcome.
    pub fn copy_line_content(&mut self) -> Effects {
        // Both an active selection AND a displayed file are required; otherwise there is no
        // file content to copy: do not copy the non-file guidance screen.
        let Some((start, end)) = self.line_selection() else {
            return Effects::noop();
        };
        if self.active_document().is_none() {
            return Effects::noop();
        }

        // Character granularity (a mouse drag) copies the exact selected span; line granularity
        // (keyboard) copies whole lines. A collapsed character selection (a plain click, nothing
        // dragged) falls back to copying the clicked line, so click-then-Enter still yields a line.
        let char_span = self
            .modal
            .line_select()
            .filter(|s| s.is_char_mode())
            .map(|s| s.char_span());
        let (text, label) = match char_span {
            Some((lo, hi)) => {
                let text = self.char_selection_text(lo, hi);
                if text.is_empty() {
                    let marker = self.line_selection().map_or(start, |(_, e)| e);
                    (
                        self.selected_lines_text(marker, marker),
                        format!("line {marker}"),
                    )
                } else {
                    (text, "selection".to_string())
                }
            }
            None => {
                let text = self.selected_lines_text(start, end);
                let label = if start == end {
                    format!("line {start}")
                } else {
                    format!("lines {start}-{end}")
                };
                (text, label)
            }
        };
        self.action_notice = Some(match self.clipboard.copy(&text) {
            Ok(()) => format!("Copied {label}"),
            Err(e) => format!("Could not copy {label}: {e}"),
        });
        self.exit_line_select();
        Effects::redraw()
    }

    /// Leave line-select mode without copying (AC-4): close the modal, touching no clipboard and
    /// leaving the content scroll unchanged. Mirrors the finder/prompt cancel path. Also drops any
    /// still-queued deferred entry (AC-15), so a superseded/abandoned auto-switch can't reopen the
    /// modal when its render lands. The document was held for the selection, so a render or reflow
    /// put off meanwhile happens now.
    pub fn exit_line_select(&mut self) {
        self.modal = Modal::None;
        self.pending_line_select = None;
        self.reconcile_deferred_preview();
    }

    /// Whether line-select mode is currently active. Exposed for the Presenter and tests.
    pub fn line_select_active(&self) -> bool {
        self.modal.line_select().is_some()
    }

    /// The current line-select selection as an ascending 1-based `(start, end)` pair, or `None`
    /// when line-select is inactive. Exposed for the Presenter and tests.
    pub fn line_selection(&self) -> Option<(usize, usize)> {
        self.modal.line_select().map(|s| s.selection())
    }

    /// Route a key event while line-select mode is active. The run loop calls this instead of
    /// the normal key→intent map while `line_select_active()` — so `j`/`k`/arrows move the
    /// marker instead of firing viewer intents (mirrors the finder/prompt/help routing).
    ///
    /// `j`/`Down` move the marker down one line, `k`/`Up` up one — a plain (collapsing) move
    /// (AC-5); with Shift they extend from the held anchor instead (AC-12). This codebase
    /// reports Shift+letter as the **uppercase char** (`J`/`K`) and Shift+arrow as the arrow key
    /// plus `KeyModifiers::SHIFT`, so both spellings are accepted. `move_to`/`extend_to` clamp
    /// the target to `[1, last]` (AC-6). After any move the content pane scrolls so the marker
    /// stays visible (AC-7). `Esc` exits without copying (AC-4); `Enter` copies the `path:line`
    /// REFERENCE and closes the mode ([`copy_line_reference`](Self::copy_line_reference), AC-9);
    /// `y`/`Y` copy the selected CONTENT instead
    /// ([`copy_line_content`](Self::copy_line_content)): one selection, two products. Any other key
    /// is inert. Ctrl/Alt chords are rejected up
    /// front so a reserved combo never moves the marker; Shift is meaningful (extend / shifted
    /// arrows) and is allowed.
    pub fn handle_line_select_key(&mut self, key: KeyEvent) -> Effects {
        // Only Shift is a meaningful modifier here (extend / shifted arrows); reject Ctrl/Alt/…
        // chords so a reserved combo never drives the marker.
        if key.modifiers.difference(KeyModifiers::SHIFT) != KeyModifiers::NONE {
            return Effects::noop();
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::Esc => {
                self.exit_line_select(); // AC-4: close, copy nothing, scroll unchanged
                return Effects::redraw();
            }
            // Two confirms, one selection: `Enter` copies the `path:line` REFERENCE (ready to
            // paste into an agent chat or an issue), while `y`/`Y` copy
            // the selected CONTENT (the actual text — vim's yank, and the app's `y`=copy idiom;
            // they reach here because line-select routes every key through this handler). `Y`
            // arrives as the uppercase char + SHIFT, which the modifier guard above permits —
            // accepted so holding Shift never makes copy silently fail. Both close the mode.
            KeyCode::Enter => {
                return self.copy_line_reference(); // AC-9: the reference, as shipped
            }
            // Line-select-local `a`: snapshot this exact selection (including character-mode
            // carets), derive its covering line range, and replace the modal with the annotation
            // editor. Esc in that editor restores this snapshot; save returns to normal mode.
            KeyCode::Char('a') if key.modifiers == KeyModifiers::NONE => {
                return self.add_annotation_for_line_selection();
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                return self.copy_line_content();
            }
            _ => {}
        }

        let Some(marker) = self.modal.line_select().map(|s| s.marker()) else {
            return Effects::noop();
        };
        let last = self.active_lines().len();

        // Classify the key into a marker target + whether it extends the selection. Shift+letter
        // arrives as the uppercase char (`J`/`K`); Shift+arrow as the arrow + the SHIFT bit.
        let (target, extend) = match key.code {
            KeyCode::Char('j') => (marker + 1, false),
            KeyCode::Char('k') => (marker.saturating_sub(1), false),
            KeyCode::Char('J') => (marker + 1, true),
            KeyCode::Char('K') => (marker.saturating_sub(1), true),
            KeyCode::Down => (marker + 1, shift),
            KeyCode::Up => (marker.saturating_sub(1), shift),
            _ => return Effects::noop(),
        };

        if let Some(state) = self.modal.line_select_mut() {
            if extend {
                state.extend_to(target, last);
            } else {
                state.move_to(target, last);
            }
        }

        // AC-7: keep the marker's source row within the viewport. The marker is a 1-based source
        // line; `content_row_of_line` maps it to its 0-based display-row offset — `marker - 1` when
        // unwrapped, or the cumulative wrapped-row count when the `w` override wraps the view (the
        // same mapping `scroll_to_line` uses, so the two agree). If it fell above the top, pin the
        // top to it; if it fell below the bottom, pin the bottom row to it; then clamp to the last
        // screenful.
        if let Some(marker) = self.modal.line_select().map(|s| s.marker()) {
            let row = self.content_row_of_line(marker);
            let scroll = self.active_interaction.vertical_scroll as usize;
            let height = self.active_interaction.viewport_height as usize;
            let new_scroll = if row < scroll {
                row
            } else if height > 0 && row >= scroll + height {
                row + 1 - height
            } else {
                scroll
            };
            self.active_interaction.vertical_scroll =
                (new_scroll.min(u16::MAX as usize) as u16).min(self.max_content_scroll());
        }

        Effects::redraw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Stylize;

    fn char_index_at_col(s: &str, col: usize) -> usize {
        char_at_col(&Line::raw(s), 0, col)
    }

    #[test]
    fn single_line_has_no_range_suffix() {
        assert_eq!(
            format_line_reference("src/editor.rs", 50, 50),
            "src/editor.rs:50"
        );
    }

    #[test]
    fn range_normalizes_ascending() {
        assert_eq!(
            format_line_reference("src/editor.rs", 50, 58),
            "src/editor.rs:50-58"
        );
        assert_eq!(
            format_line_reference("src/editor.rs", 58, 50),
            "src/editor.rs:50-58"
        );
    }

    #[test]
    fn strip_gutter_removes_number_and_space_keeps_code() {
        // `bat --style=numbers`-style: right-aligned number + one space, then the source line.
        assert_eq!(
            strip_line_gutter("   1 # Architecture", 1),
            "# Architecture"
        );
        assert_eq!(strip_line_gutter("  42 fn main() {", 42), "fn main() {");
    }

    #[test]
    fn strip_gutter_preserves_code_indentation() {
        // Only the single separator space is consumed; the code's own leading indentation stays.
        assert_eq!(strip_line_gutter("  2     let x = 5;", 2), "    let x = 5;");
    }

    #[test]
    fn strip_gutter_handles_box_drawing_separator() {
        // Some `bat` styles put a `│` between the number and the code.
        assert_eq!(strip_line_gutter("  1 │ code", 1), "code");
        assert_eq!(strip_line_gutter("  1 | code", 1), "code");
    }

    #[test]
    fn strip_gutter_blank_line_becomes_empty() {
        assert_eq!(strip_line_gutter("   2 ", 2), "");
    }

    #[test]
    fn strip_gutter_leaves_ungutter_content_untouched() {
        // No matching leading number (the test stubs render "line4" etc.) → unchanged.
        assert_eq!(strip_line_gutter("line4", 5), "line4");
        // Digits present but NOT equal to the line number → not a gutter, unchanged.
        assert_eq!(strip_line_gutter("42 is the answer", 7), "42 is the answer");
        // Leading digits equal to `n` but with no separator (code that just starts with them) →
        // unchanged, so we never eat real content.
        assert_eq!(strip_line_gutter("5000 loops", 5), "5000 loops");
    }

    /// An emoji can be several chars in one pair of cells. The caret goes before or after all of them,
    /// so what is copied is what is marked, and the columns behind it are not counted twice.
    #[test]
    fn a_caret_never_lands_inside_an_emoji() {
        let text = "a👍🏽b👩\u{200d}💻c";
        let carets: Vec<usize> = (0..8).map(|col| char_index_at_col(text, col)).collect();
        assert_eq!(carets, [0, 1, 1, 3, 4, 4, 7, 8]);
        assert_eq!(char_index_at_col("\ta\tb", 0), 1, "a tab takes no cell");
        assert_eq!(char_index_at_col("\ta\tb", 1), 3);

        // An emoji and a flag whose parts are styled differently, among others.
        let mut lines = crate::text_layout::clustered_lines();
        lines.push(Line::from(vec!["🇦".red(), "🇩🇪x".blue()]));
        lines.push(Line::from(vec!["👩\u{200d}".red(), "💻y".blue()]));
        for mut line in lines {
            for span in &mut line.spans {
                span.content = filter_control_keep_tabs(&span.content).into();
            }
            let text = line.to_string();
            for col in 0..20 {
                let caret = char_at_col(&line, 0, col);
                let at = text.char_indices().nth(caret).map_or(text.len(), |c| c.0);
                let mut range = at..text.len();
                crate::text_layout::widen_to_graphemes(
                    &line.spans,
                    std::slice::from_mut(&mut range),
                );
                assert_eq!(range, at..text.len(), "{text:?} at column {col}");

                // And it is the one drawn there.
                let area = ratatui::layout::Rect::new(0, 0, 40, 1);
                let mut drawn = ratatui::buffer::Buffer::empty(area);
                ratatui::widgets::Widget::render(&line, area, &mut drawn);
                let before: String = (0..col as u16).map(|x| drawn[(x, 0)].symbol()).collect();
                let left_of_caret: String = text[..at].chars().filter(|c| *c != '\t').collect();
                assert!(
                    before
                        .replace(' ', "")
                        .starts_with(&left_of_caret.replace(' ', "")),
                    "{text:?} at column {col}: {before:?}"
                );
            }
        }
    }

    #[test]
    fn char_index_at_col_maps_terminal_cells_to_char_carets_and_clamps() {
        assert_eq!(char_index_at_col("hello", 0), 0);
        assert_eq!(char_index_at_col("hello", 3), 3);
        // Each CJK glyph occupies two terminal cells. A caret at a cell boundary after it must
        // advance only one character, rather than treating every display cell as a character.
        assert_eq!(char_index_at_col("ab汉字cd", 2), 2);
        assert_eq!(
            char_index_at_col("ab汉字cd", 3),
            2,
            "the second cell of 汉 remains before the glyph"
        );
        assert_eq!(char_index_at_col("ab汉字cd", 4), 3);
        assert_eq!(char_index_at_col("ab汉字cd", 6), 4);
        // Past the end clamps to a caret at end-of-line.
        assert_eq!(char_index_at_col("hello", 99), 5);
        assert_eq!(char_index_at_col("", 4), 0);
    }

    #[test]
    fn char_span_orders_by_line_then_column() {
        // Anchor after marker on the same line → ordered ascending by column.
        let mut s = PreviewSelection::new(3);
        s.begin_char(3, 7, 10);
        s.drag_char(3, 2, 10);
        assert_eq!(s.char_span(), ((3, 2), (3, 7)));
        assert!(s.is_char_mode());

        // Anchor on a later line than the marker → ordered ascending by line.
        let mut s = PreviewSelection::new(5);
        s.begin_char(5, 1, 10);
        s.drag_char(2, 9, 10);
        assert_eq!(s.char_span(), ((2, 9), (5, 1)));
    }

    #[test]
    fn keyboard_move_reverts_to_line_mode() {
        let mut s = PreviewSelection::new(1);
        s.begin_char(1, 4, 10);
        assert!(s.is_char_mode(), "a mouse press is character-granular");
        s.move_to(3, 10);
        assert!(
            !s.is_char_mode(),
            "a keyboard move reverts to line granularity"
        );
    }

    #[test]
    fn move_clamps_to_bounds() {
        let mut state = PreviewSelection::new(5);
        state.move_to(0, 10);
        assert_eq!(state.selection(), (1, 1));

        let mut state = PreviewSelection::new(5);
        state.move_to(999, 10);
        assert_eq!(state.selection(), (10, 10));
    }

    #[test]
    fn move_keeps_single_line_selection() {
        let mut state = PreviewSelection::new(5);
        state.move_to(8, 10);
        assert_eq!(state.selection(), (8, 8));
    }

    #[test]
    fn extend_holds_anchor_and_orders() {
        let mut state = PreviewSelection::new(5);
        state.extend_to(2, 10);
        assert_eq!(state.selection(), (2, 5));

        let mut state = PreviewSelection::new(5);
        state.extend_to(9, 10);
        assert_eq!(state.selection(), (5, 9));
    }
}
