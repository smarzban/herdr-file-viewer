//! Column/tree pointer handling — wheel scroll, press/drag on the divider and scrollbars
//! (click-to-scroll), click vs double-click, and the scrollbar track→offset math.
//! `handle_mouse` lives here: it gates open modals, then routes the non-modal case to the
//! column handler below. Part of the Session Controller.

use super::*;

impl Controller {
    /// Map a mouse event to a state change. Mouse is additive to the keyboard-first design
    /// (AC-18). A `Shift`+mouse event is left untouched so the terminal's own selection/copy
    /// still works (herdr reserves Shift+mouse for exactly that). Selection/activation happen
    /// on button *release*, so a divider drag is never mistaken for a click.
    pub fn handle_mouse(&mut self, ev: MouseEvent) -> Effects {
        // Modal gate, exhaustive over `Modal` (so a new overlay variant forces a mouse-routing
        // decision here, and the keyboard gate in `handle` matches every variant too):
        // - Picker / ProjectSearch / Prompt / Annotations / AnnotationEditor / DiscardConfirm are
        //   keyboard-only — swallow the mouse entirely. Without this a click/wheel would reach the
        //   tree/content beneath and change the selection under the modal, so a later confirm
        //   would act on the WRONG file (or strand an override on a dir).
        // - LineSelect owns the mouse over the content pane: route to its own handler (BEFORE the
        //   column handler) so a click places the marker and never leaks to the columns or
        //   starts a divider/scrollbar drag while the mode is active (AC-8/AC-9/AC-12).
        // - Help / Finder ARE mouse-interactive (wheel scrolls, click selects/switches): route to
        //   their own handler, which consumes every event and never leaks to the columns (AC-21).
        // - None: no modal → the two-column mouse handler below.
        match self.modal {
            Modal::Picker(_)
            | Modal::ProjectSearch(_)
            | Modal::Prompt(_)
            | Modal::Annotations(_)
            | Modal::AnnotationEditor(_)
            | Modal::DiscardConfirm(_) => Effects::noop(),
            Modal::LineSelect(_) => self.handle_line_select_mouse(ev),
            Modal::Help(_) => self.handle_help_mouse(ev),
            Modal::Finder(_) => self.handle_finder_mouse(ev),
            Modal::None => self.handle_column_mouse(ev),
        }
    }

    /// Mouse handling while line-select mode owns the pointer. A left **press** in the content pane
    /// drops the selection caret on the character under the cursor; **dragging** extends a
    /// character-granular selection (scrolling the pane when the drag runs past an edge); the
    /// **release** finalizes it, leaving the selection standing for `Enter` (the `path:line`
    /// reference) or `y` (the content) to confirm. A press with no drag collapses the selection to
    /// that character — click-then-`y` still copies the clicked line (the content path's
    /// collapsed-selection fallback) and click-then-`Enter` its reference. Works under wrap too:
    /// `char_at_content_col` maps the clicked row through the same break-position simulation the
    /// wrapped scroll math uses, so the caret lands on the character actually under the cursor.
    ///
    /// `Shift`+mouse is deliberately left untouched (returned inert) so the terminal's OWN native
    /// selection/copy still works — herdr reserves `Shift`+drag for exactly that, and we don't want
    /// to swallow it. Every non-left event (wheel, other buttons) is inert so nothing leaks to the
    /// columns beneath while the mode holds the mouse.
    fn handle_line_select_mouse(&mut self, ev: MouseEvent) -> Effects {
        // Leave Shift+mouse for the terminal's native selection — never swallow it.
        if ev.modifiers.contains(KeyModifiers::SHIFT) {
            return Effects::noop();
        }
        let (col, row) = (ev.column, ev.row);
        let last = self.active_lines().len().max(1);
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A press outside the content region is inert and drops any in-flight drag.
                if self.hit_test(col, row) != MouseRegion::Content {
                    self.drag = None;
                    return Effects::noop();
                }
                let (line, caret) = self.char_at_content_col(col, row);
                if let Some(state) = self.modal.line_select_mut() {
                    state.begin_char(line, caret, last);
                }
                self.drag = Some(Drag::ContentSelect); // subsequent drags extend the selection
                Effects::redraw()
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // Only extend when this drag began as a text selection (a press inside content);
                // otherwise it's a stray drag we don't own.
                if !matches!(self.drag, Some(Drag::ContentSelect)) {
                    return Effects::noop();
                }
                let (line, caret) = self.char_at_content_col(col, row);
                if let Some(state) = self.modal.line_select_mut() {
                    state.drag_char(line, caret, last);
                }
                self.autoscroll_selection(row); // follow the cursor past a viewport edge
                Effects::redraw()
            }
            MouseEventKind::Up(MouseButton::Left) => {
                // Finalize only a selection drag; a stray release is inert (so it can't be mistaken
                // for a click that changes state).
                if matches!(self.drag, Some(Drag::ContentSelect)) {
                    self.drag = None;
                    return Effects::redraw();
                }
                Effects::noop()
            }
            _ => Effects::noop(),
        }
    }

    /// While dragging out a selection, nudge the content pane one line when the cursor is above the
    /// top or below the bottom of the text viewport, so the selection can extend past what's on
    /// screen. Only fires at the edges; a drag inside the viewport leaves the scroll alone.
    fn autoscroll_selection(&mut self, row: u16) {
        let Some(c) = self.geom.content_inner else {
            return;
        };
        if row < c.y {
            self.scroll_content(-1);
        } else if row >= c.y + c.height {
            self.scroll_content(1);
        }
    }

    /// Handle a mouse event over the two columns, with no modal open (the [`handle_mouse`] gate
    /// routes here only for [`Modal::None`]). Shift+mouse is inert so the terminal can do its own
    /// text selection; otherwise the wheel scrolls the column under the pointer, a left press
    /// starts a divider or scrollbar drag (scrollbars also jump to the pressed position), and a
    /// left release is a click — unless it ended a drag, in which case it's consumed.
    fn handle_column_mouse(&mut self, ev: MouseEvent) -> Effects {
        if ev.modifiers.contains(KeyModifiers::SHIFT) {
            return Effects::noop();
        }
        let (col, row) = (ev.column, ev.row);
        match ev.kind {
            MouseEventKind::ScrollDown => self.scroll_at(col, row, self.wheel_step),
            MouseEventKind::ScrollUp => self.scroll_at(col, row, -self.wheel_step),
            MouseEventKind::ScrollRight => self.hscroll_at(col, row, HSCROLL_STEP as i32),
            MouseEventKind::ScrollLeft => self.hscroll_at(col, row, -(HSCROLL_STEP as i32)),
            MouseEventKind::Down(MouseButton::Left) => {
                // A press in the content pane begins an ambient character selection; on the divider a
                // resize drag; on a scrollbar a scroll drag AND a jump to the pressed position
                // (click-to-scroll). Anything else waits for the release (a click) and drops a standing
                // selection (click-away deselect). Always (re)set `drag` from the press — so a stale
                // drag from a release we never saw (e.g. swallowed by a modal) can't act on later moves.
                let region = self.hit_test(col, row);
                if region == MouseRegion::Content {
                    // Seed a fresh collapsed char selection at the pressed caret; the Drag arm
                    // extends it and Up finalizes (collapsed ⇒ a click; non-collapsed ⇒ copy).
                    // `char_at_content_col` is wrap-aware, so this works on wrapped prose too.
                    self.last_click = None;
                    self.focus = Focus::Content;
                    self.drag = None;
                    // But not over the "Rendering…" placeholder: a file *is* selected mid-render, so
                    // the is-file guard in `copy_content_selection` wouldn't stop a drag from copying
                    // the placeholder text. (The press still focuses the pane.)
                    if self.active_display.is_loading() {
                        return Effects::redraw();
                    }
                    let (line, caret) = self.char_at_content_col(col, row);
                    let last = self.active_lines().len().max(1);
                    let mut sel = PreviewSelection::new(line);
                    sel.begin_char(line, caret, last);
                    self.active_interaction.selection = Some(sel);
                    self.drag = Some(Drag::ContentSelect);
                    return Effects::redraw();
                }
                if matches!(region, MouseRegion::Pinned | MouseRegion::PinnedTitle) {
                    // A pinned snapshot is scrollable and focusable, but it deliberately has no
                    // text-selection/copy path. Treat a press as focus only and leave the active
                    // preview's standing selection intact.
                    self.last_click = None;
                    self.focus = Focus::Pinned;
                    self.drag = None;
                    return Effects::redraw();
                }
                // A press anywhere outside the content region drops a standing ambient selection,
                // except a pinned scrollbar: it only controls the frozen preview and must not
                // dismiss a selection belonging to the active preview.
                let had_selection =
                    if matches!(region, MouseRegion::PinnedVBar | MouseRegion::PinnedHBar) {
                        false
                    } else {
                        self.active_interaction.selection.take().is_some()
                    };
                self.drag = match region {
                    MouseRegion::Divider => Some(Drag::Divider),
                    MouseRegion::PreviewDivider => Some(Drag::PreviewDivider),
                    MouseRegion::ContentVBar => Some(Drag::ContentV),
                    MouseRegion::ContentHBar => Some(Drag::ContentH),
                    MouseRegion::PinnedVBar => Some(Drag::PinnedV),
                    MouseRegion::PinnedHBar => Some(Drag::PinnedH),
                    MouseRegion::TreeVBar => Some(Drag::TreeV),
                    MouseRegion::TreeHBar => Some(Drag::TreeH),
                    _ => None,
                };
                let fx = match region {
                    MouseRegion::ContentVBar => self.scroll_content_to_row(row),
                    MouseRegion::ContentHBar => self.scroll_content_h_to_col(col),
                    MouseRegion::PinnedVBar => self.scroll_pinned_to_row(row),
                    MouseRegion::PinnedHBar => self.scroll_pinned_h_to_col(col),
                    MouseRegion::TreeVBar => self.scroll_tree_to_row(row),
                    MouseRegion::TreeHBar => self.scroll_tree_h_to_col(col),
                    _ => Effects::noop(),
                };
                // A cleared selection needs a repaint even when the press itself was inert.
                if had_selection { Effects::redraw() } else { fx }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.drag {
                Some(Drag::Divider) => self.resize_split_to_col(col),
                Some(Drag::PreviewDivider) => self.resize_preview_split_to_col(col),
                Some(Drag::ContentV) => self.scroll_content_to_row(row),
                Some(Drag::ContentH) => self.scroll_content_h_to_col(col),
                Some(Drag::PinnedV) => self.scroll_pinned_to_row(row),
                Some(Drag::PinnedH) => self.scroll_pinned_h_to_col(col),
                Some(Drag::TreeV) => self.scroll_tree_to_row(row),
                Some(Drag::TreeH) => self.scroll_tree_h_to_col(col),
                // The finder is modal: its scrollbar drag is handled in handle_finder_mouse and
                // never reaches this (non-finder) path. Covered here only for exhaustiveness.
                Some(Drag::FinderV) => Effects::noop(),
                // Extend the ambient selection to the dragged caret and autoscroll past a viewport
                // edge. Same motion as the L-mode drag, mutating `active_interaction.selection`.
                Some(Drag::ContentSelect) => {
                    let (line, caret) = self.char_at_content_col(col, row);
                    let last = self.active_lines().len().max(1);
                    if let Some(sel) = self.active_interaction.selection.as_mut() {
                        sel.drag_char(line, caret, last);
                    }
                    self.autoscroll_selection(row);
                    Effects::redraw()
                }
                None => Effects::noop(),
            },
            MouseEventKind::Up(MouseButton::Left) => match self.drag.take() {
                // End of an ambient drag. Still collapsed ⇒ it was a plain click (no Drag events):
                // drop it and just focus, as a bare content click did. Non-collapsed ⇒ auto-copy,
                // keeping the highlight.
                Some(Drag::ContentSelect) => {
                    let collapsed = self
                        .active_interaction
                        .selection
                        .as_ref()
                        .map(|s| {
                            let (a, b) = s.char_span();
                            a == b
                        })
                        .unwrap_or(true);
                    self.last_click = None;
                    if collapsed {
                        self.active_interaction.selection = None;
                        self.focus = Focus::Content;
                        Effects::redraw()
                    } else {
                        self.copy_content_selection()
                    }
                }
                // End of a divider/scrollbar drag, not a click. Clear the pending-click so a
                // tree-row click made before the drag can't pair with a later one as a double-click
                // — the drag may have scrolled the viewport, so the same screen row now maps to a
                // different node.
                Some(_) => {
                    self.last_click = None;
                    Effects::noop()
                }
                None => self.handle_click(col, row),
            },
            _ => Effects::noop(),
        }
    }

    /// A completed left-click: select the tree row it landed on (or focus the content pane). A
    /// double-click on a directory toggles expand/collapse via [`activate`](Self::activate); a
    /// double-click on a file follows `double_click_file` (default: [`activate`](Self::activate)
    /// into zoom mode, or hand off via [`open_with_app`](Self::open_with_app) /
    /// [`open_in_editor`](Self::open_in_editor)).
    fn handle_click(&mut self, col: u16, row: u16) -> Effects {
        let region = self.hit_test(col, row);
        let now = Instant::now();
        match region {
            MouseRegion::TreeRow(idx) => {
                let Some(clicked) = self
                    .tree
                    .visible_nodes()
                    .get(idx)
                    .map(|n| (n.path.clone(), n.kind))
                else {
                    self.last_click = None; // empty area below the nodes — inert, and breaks any
                    self.last_tree_click = None;
                    return Effects::noop(); // pending double-click sequence
                };
                // Double-click: same tree origin + same screen row within the window while the
                // cursor is still on that row AND the row still names the same `(path, kind)` that
                // click 1 landed on (moving away via keyboard/wheel, or a vanished/refreshed row
                // shifting another entry into the same index, breaks the pair). Origin is required
                // so a content-title click cannot pair with a tree click that happens to share a
                // row (geometry is not the safety net). Column is ignored within the tree origin
                // for touchpad jitter — see [`is_double_click`].
                let double = self.tree.cursor() == idx
                    && self.last_tree_click.as_ref() == Some(&clicked)
                    && is_double_click(self.last_click, (col, row), now, ClickOrigin::Tree);
                if double {
                    // Consume the pair so a rapid third click cannot immediately fire the action a
                    // second time (matters especially for external hand-offs, where the tree stays
                    // visible under the pointer; mirrors `ContentTitle` below).
                    self.last_click = None;
                    self.last_tree_click = None;
                } else {
                    self.last_click = Some((col, row, now, ClickOrigin::Tree));
                    self.last_tree_click = Some(clicked.clone());
                }
                let had_notice = self.action_notice.take().is_some();
                self.focus = Focus::Tree;
                self.tree.set_cursor(idx);
                if double {
                    let is_file = self
                        .tree
                        .selected()
                        .is_some_and(|n| n.kind == NodeKind::File);
                    return match (is_file, self.double_click_file) {
                        // External hand-offs run BEFORE `dispatch_render()`: if the clicked file
                        // vanished or moved behind a symlink since click 1, `dispatch_render`
                        // would drop it and move the cursor onto the fallback row, causing the
                        // hand-off to open a file the user never clicked. `hand_off_target()`
                        // validates the clicked row first, sets the notice, and dispatches the
                        // fallback render itself.
                        (true, crate::config::DoubleClickFile::OpenWithApp) => {
                            let mut fx = self.open_with_app();
                            if had_notice {
                                fx.redraw = true;
                            }
                            fx
                        }
                        (true, crate::config::DoubleClickFile::OpenInEditor) => {
                            let mut fx = self.open_in_editor();
                            if had_notice {
                                fx.redraw = true;
                            }
                            fx
                        }
                        _ => {
                            self.dispatch_render(); // selection changed → re-render the content pane
                            self.activate() // folder → expand/collapse, file → zoom mode
                        }
                    };
                }
                self.dispatch_render(); // selection changed → re-render the content pane
                if self.tree.selected().map(|n| (n.path, n.kind)) != Some(clicked) {
                    // `dispatch_render` dropped a vanished or symlink-escaped row and moved the
                    // selection to another entry (which may now occupy the same screen row): clear
                    // the pending pair so click 2 of a double-click on the vanished row cannot
                    // launch the fallback entry instead.
                    self.last_click = None;
                    self.last_tree_click = None;
                }
                Effects::redraw()
            }
            MouseRegion::ContentTitle => {
                // Double-click the content title (filename border) toggles zoom: hide/show the
                // tree without needing `z`. Complements tree double-click on a file (zoom on) so
                // there is a mouse path back out when the tree is hidden (GH #106).
                let double =
                    is_double_click(self.last_click, (col, row), now, ClickOrigin::ContentTitle);
                self.focus = Focus::Content;
                if double {
                    // Consume the pair so a third click is not immediately another toggle.
                    self.last_click = None;
                    return self.toggle_zoom();
                }
                self.last_click = Some((col, row, now, ClickOrigin::ContentTitle));
                Effects::redraw()
            }
            MouseRegion::Content => {
                self.last_click = None; // a non-title content click breaks any pending double-click
                self.focus = Focus::Content;
                Effects::redraw()
            }
            MouseRegion::Pinned | MouseRegion::PinnedTitle => {
                self.last_click = None;
                self.focus = Focus::Pinned;
                Effects::redraw()
            }
            // Scrollbars are handled on press/drag (above), not as a click; reaching here is inert.
            MouseRegion::Divider
            | MouseRegion::PreviewDivider
            | MouseRegion::ContentVBar
            | MouseRegion::ContentHBar
            | MouseRegion::PinnedVBar
            | MouseRegion::PinnedHBar
            | MouseRegion::TreeVBar
            | MouseRegion::TreeHBar
            | MouseRegion::Outside => {
                self.last_click = None;
                Effects::noop()
            }
        }
    }

    /// Scroll the pane under the cursor: the content pane scrolls vertically; over the tree the
    /// wheel moves the selection (the tree then scrolls to keep it in view, #45).
    fn scroll_at(&mut self, col: u16, row: u16, delta: isize) -> Effects {
        match self.hit_test(col, row) {
            MouseRegion::Content => scroll_effects(self.scroll_content(delta)),
            MouseRegion::Pinned => scroll_effects(self.scroll_pinned(delta)),
            MouseRegion::TreeRow(_) => {
                let focus_changed = self.focus != Focus::Tree;
                self.focus = Focus::Tree;
                let moved = self.tree.move_cursor_changed(delta.signum());
                if moved {
                    self.last_click = None;
                    self.dispatch_render();
                }
                scroll_effects(focus_changed || moved)
            }
            _ => Effects::noop(),
        }
    }

    /// Horizontal wheel / trackpad swipe scrolls sideways: the content pane (like the `←`/`→`
    /// keys, for unwrapped long lines) or the tree (like the `H`/`L` keys). Each clamps to
    /// `[0, widest − viewport]`, so it is inert when nothing overflows.
    fn hscroll_at(&mut self, col: u16, row: u16, delta: i32) -> Effects {
        match self.hit_test(col, row) {
            MouseRegion::Content => self.scroll_content_h(delta),
            MouseRegion::Pinned => self.scroll_pinned_h(delta),
            MouseRegion::TreeRow(_) => self.scroll_tree_h(delta),
            _ => Effects::noop(),
        }
    }

    /// Scroll the tree horizontally by `delta` columns, clamped to `[0, widest − tree width]` from
    /// the last drawn frame, so a long / deeply-nested row can be read sideways without ever
    /// over-scrolling past the content.
    fn scroll_tree_h(&mut self, delta: i32) -> Effects {
        let max = self
            .geom
            .tree_inner
            .map_or(0, |t| self.geom.tree_content_width.saturating_sub(t.width));
        let next = (self.tree_hscroll as i32 + delta).clamp(0, max as i32);
        self.tree_hscroll = next as u16;
        Effects::redraw()
    }

    /// The keyboard path for tree horizontal scroll (AC-18): `H`/`L` move `tree_hscroll` by the
    /// same step the mouse wheel uses, clamped to the measured max — mirroring how the content
    /// pane's `←`/`→` scroll `content_hscroll`. Inert unless the tree is focused, so the keys
    /// never fight the content pane's own horizontal scroll when the content is focused.
    pub(super) fn scroll_tree_h_focus(&mut self, delta: i32) -> Effects {
        if self.focus != Focus::Tree {
            return Effects::noop();
        }
        self.scroll_tree_h(delta)
    }

    /// The fraction `[0,1]` of a press/drag along a scrollbar track of `len` cells starting at
    /// `start`, as a rounding numerator/denominator: returns `(rel, span)` so callers stay in
    /// integer math (`offset = round(rel/span * max)`). `span` is 0 for a degenerate 1-cell track.
    pub(super) fn track_fraction(pos: u16, start: u16, len: u16) -> (u32, u32) {
        let rel = pos.saturating_sub(start).min(len.saturating_sub(1)) as u32;
        (rel, len.saturating_sub(1) as u32)
    }

    /// Map a press/drag at `pos` on a scrollbar track `[start, start + len)` onto an offset in
    /// `[0, max]`, rounded to the nearest integer. `None` (the caller no-ops) when the mapping is
    /// degenerate — a 1-cell track (`span == 0`) or a zero range (`max == 0`). The single
    /// track→offset rounding rule every linear scrollbar drag shares: a vertical bar passes the
    /// row + track `y`/`height`, a horizontal bar the col + track `x`/`width`. (The finder maps a
    /// drag to a *match index* and intentionally differs at the degenerate boundary, so it keeps
    /// its own mapping — see `finder_scroll_to_row`.)
    fn track_to_offset(pos: u16, start: u16, len: u16, max: u32) -> Option<u32> {
        let (rel, span) = Self::track_fraction(pos, start, len);
        if span == 0 || max == 0 {
            return None;
        }
        Some((rel * max + span / 2) / span)
    }

    /// Map a vertical press/drag on the content scrollbar track to a content scroll offset. The
    /// track is the fed-back `content_vbar` rect; the fraction maps linearly onto
    /// `[0, max_content_scroll]`, rounded to the nearest line. No-op without overflow.
    fn scroll_content_to_row(&mut self, row: u16) -> Effects {
        let Some(track) = self.geom.content_vbar else {
            return Effects::noop();
        };
        let Some(off) =
            Self::track_to_offset(row, track.y, track.height, self.max_content_scroll() as u32)
        else {
            return Effects::noop();
        };
        self.active_interaction.vertical_scroll = off as u16;
        Effects::redraw()
    }

    /// Map a horizontal press/drag on the content horizontal scrollbar to a content h-scroll offset.
    fn scroll_content_h_to_col(&mut self, col: u16) -> Effects {
        let Some(track) = self.geom.content_hbar else {
            return Effects::noop();
        };
        let Some(off) =
            Self::track_to_offset(col, track.x, track.width, self.max_content_hscroll() as u32)
        else {
            return Effects::noop();
        };
        self.active_interaction.horizontal_scroll = off as u16;
        Effects::redraw()
    }

    /// Map a vertical press/drag on the frozen pinned preview's scrollbar to only its viewport
    /// offset. The active preview's `content_*` geometry and interaction never participate.
    fn scroll_pinned_to_row(&mut self, row: u16) -> Effects {
        let Some(track) = self.geom.pinned_vbar else {
            return Effects::noop();
        };
        let Some(off) =
            Self::track_to_offset(row, track.y, track.height, self.max_pinned_scroll() as u32)
        else {
            return Effects::noop();
        };
        if let Some(interaction) = self.pinned_interaction_mut() {
            interaction.vertical_scroll = off as u16;
            Effects::redraw()
        } else {
            Effects::noop()
        }
    }

    /// Map a horizontal press/drag on the frozen pinned preview's scrollbar to only its viewport
    /// offset.
    fn scroll_pinned_h_to_col(&mut self, col: u16) -> Effects {
        let Some(track) = self.geom.pinned_hbar else {
            return Effects::noop();
        };
        let Some(off) =
            Self::track_to_offset(col, track.x, track.width, self.max_pinned_hscroll() as u32)
        else {
            return Effects::noop();
        };
        if let Some(interaction) = self.pinned_interaction_mut() {
            interaction.horizontal_scroll = off as u16;
            Effects::redraw()
        } else {
            Effects::noop()
        }
    }

    /// Map a horizontal press/drag on the tree's horizontal scrollbar to a tree h-scroll offset.
    fn scroll_tree_h_to_col(&mut self, col: u16) -> Effects {
        let Some(track) = self.geom.tree_hbar else {
            return Effects::noop();
        };
        let max = self.geom.tree_content_width.saturating_sub(track.width);
        let Some(off) = Self::track_to_offset(col, track.x, track.width, max as u32) else {
            return Effects::noop();
        };
        self.tree_hscroll = off as u16;
        Effects::redraw()
    }

    /// Map a vertical press/drag on the tree's vertical scrollbar to a selection — scrubbing the
    /// cursor through the file list, which scrolls the tree to keep it in view (the tree has no
    /// independent vertical offset; its position follows the selection, #45).
    fn scroll_tree_to_row(&mut self, row: u16) -> Effects {
        let Some(track) = self.geom.tree_vbar else {
            return Effects::noop();
        };
        let rows = self.tree.visible_nodes();
        let len = rows.len();
        // `max = len - 1` (the last index): a 1-cell track or a list of ≤ 1 node yields `None`
        // here.
        let Some(idx) =
            Self::track_to_offset(row, track.y, track.height, len.saturating_sub(1) as u32)
        else {
            return Effects::noop();
        };
        let idx = idx as usize;
        self.focus = Focus::Tree;
        // A drag fires many events on the same row; only re-select (and re-render the content, an
        // expensive job) when the target actually changes, so a held scrub doesn't re-render the
        // same file every tick.
        if idx == self.tree.cursor_in(&rows) {
            return Effects::redraw();
        }
        self.tree.set_cursor(idx);
        self.dispatch_render();
        Effects::redraw()
    }

    /// During a divider drag, set the split so the divider tracks the cursor column — clamped
    /// like the keyboard resize so neither column can collapse. The tree width is measured from
    /// whichever edge the tree hugs, so a drag toward the content pane always *grows* the tree
    /// regardless of the side: from the left edge when the tree is on the left, and from the right
    /// edge when it is on the right.
    fn resize_split_to_col(&mut self, col: u16) -> Effects {
        if self.geom.area_width == 0 {
            return Effects::noop();
        }
        // A drag is an explicit resize: lift the `tree_max_cols` cap (the drag below sets `split_pct`
        // straight from the cursor, so there is no jump — the divider is grabbed at its drawn,
        // possibly-capped, position).
        self.engage_manual_split();
        let tree_w = match self.tree_position {
            crate::config::TreePosition::Left => col.saturating_sub(self.geom.area_x) as i32,
            crate::config::TreePosition::Right => {
                let right_edge = self.geom.area_x as i32 + self.geom.area_width as i32;
                (right_edge - col as i32).max(0)
            }
        };
        let pct = (tree_w * 100 / self.geom.area_width as i32)
            .clamp(self.split_floor_pct() as i32, SPLIT_MAX as i32);
        self.split_pct = pct as u16;
        Effects::redraw()
    }

    /// During a pinned/active preview-divider drag, set only the frozen preview's share from the
    /// measured preview area. This intentionally does not engage or modify the tree split: that
    /// divider remains owned by [`resize_split_to_col`](Self::resize_split_to_col).
    fn resize_preview_split_to_col(&mut self, col: u16) -> Effects {
        if self.pinned_snapshot.is_none() || self.geom.preview_area_width == 0 {
            return Effects::noop();
        }
        let right_edge = self.geom.preview_area_x as u32 + self.geom.preview_area_width as u32;
        let pinned_width = right_edge.saturating_sub(col as u32);
        self.preview_split_pct = (pinned_width * 100 / self.geom.preview_area_width as u32)
            .clamp(PREVIEW_SPLIT_MIN as u32, PREVIEW_SPLIT_MAX as u32)
            as u16;
        Effects::redraw()
    }

    /// Which region of the last-drawn frame a cell falls in. The divider is checked first (it
    /// sits between the columns); a tree click maps to a visible node index by its row.
    fn hit_test(&self, col: u16, row: u16) -> MouseRegion {
        if let Some(dx) = self.geom.divider_x
            && (col == dx || col + 1 == dx)
        {
            return MouseRegion::Divider;
        }
        if let Some(dx) = self.geom.preview_divider_x
            && (col == dx || col + 1 == dx)
        {
            return MouseRegion::PreviewDivider;
        }
        // Scrollbars live INSIDE the panes (a reserved gutter), fed back as 1-cell track rects that
        // are present only when that bar is drawn — so a hit on a `Some` track is a real bar. Check
        // them before the text rects. The tree's vertical bar no longer shares the divider column.
        let pos = Position { x: col, y: row };
        if self.geom.content_vbar.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::ContentVBar;
        }
        if self.geom.content_hbar.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::ContentHBar;
        }
        if self.geom.pinned_vbar.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::PinnedVBar;
        }
        if self.geom.pinned_hbar.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::PinnedHBar;
        }
        if self.geom.tree_vbar.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::TreeVBar;
        }
        if self.geom.tree_hbar.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::TreeHBar;
        }
        if let Some(t) = self.geom.tree_inner
            && t.contains(pos)
        {
            // Map the screen row to the node actually drawn there: the on-screen offset plus the
            // tree's scroll offset (#45), the same value `draw_tree` scrolled by. The row index may
            // still exceed the node count (the empty area below the last node): the click handler
            // treats that as inert, while the wheel still scrolls the column.
            return MouseRegion::TreeRow((row - t.y) as usize + self.geom.tree_scroll as usize);
        }
        // Title is the top border of the content column (outside `content_inner`); check before
        // the text interior so a click on the filename toggles zoom rather than only focusing.
        if self
            .geom
            .content_title_rect
            .is_some_and(|r| r.contains(pos))
        {
            return MouseRegion::ContentTitle;
        }
        if self.geom.pinned_title_rect.is_some_and(|r| r.contains(pos)) {
            return MouseRegion::PinnedTitle;
        }
        if let Some(c) = self.geom.content_inner
            && c.contains(Position { x: col, y: row })
        {
            return MouseRegion::Content;
        }
        if let Some(pinned) = self.geom.pinned_inner
            && pinned.contains(Position { x: col, y: row })
        {
            return MouseRegion::Pinned;
        }
        MouseRegion::Outside
    }
}

/// Two left-clicks on the same row within this window are a double-click (a folder toggles
/// expand/collapse; a file follows `double_click_file`, defaulting to zoom mode).
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Two left-clicks on the same **origin** and same **row** within [`DOUBLE_CLICK`] are a
/// double-click. The column is ignored on purpose: a tree (or title) row is one target end-to-end,
/// and a touchpad double-tap commonly lands a column or two apart between taps — requiring the
/// exact cell would silently drop those. Origin is **not** ignored: tree / content-title / finder
/// pairs must not cross-match even if they share a screen row. Pure over its timestamps so the
/// timing rule is unit-testable without sleeping.
pub(super) fn is_double_click(
    prev: Option<(u16, u16, Instant, ClickOrigin)>,
    pos: (u16, u16),
    now: Instant,
    origin: ClickOrigin,
) -> bool {
    matches!(
        prev,
        Some((_px, py, t, o))
            if o == origin
                && py == pos.1
                && now.saturating_duration_since(t) <= DOUBLE_CLICK
    )
}

#[cfg(test)]
mod tests {
    use super::{DOUBLE_CLICK, is_double_click};
    use crate::controller::ClickOrigin;
    use std::time::Instant;

    #[test]
    fn is_double_click_requires_the_same_row_within_the_window() {
        let t0 = Instant::now();
        let within = t0 + DOUBLE_CLICK / 2;
        let after = t0 + DOUBLE_CLICK * 2;
        let tree = ClickOrigin::Tree;
        // Same cell, inside the window → double-click.
        assert!(is_double_click(
            Some((5, 5, t0, tree)),
            (5, 5),
            within,
            tree
        ));
        // Same ROW, different column, inside the window → still a double-click. A tree row is
        // one node end-to-end, and a touchpad double-tap often lands a column or two apart, so
        // requiring the exact cell would drop legitimate double-taps.
        assert!(is_double_click(
            Some((5, 5, t0, tree)),
            (40, 5),
            within,
            tree
        ));
        // Too slow → not a double-click.
        assert!(!is_double_click(
            Some((5, 5, t0, tree)),
            (5, 5),
            after,
            tree
        ));
        // A different ROW → not a double-click (it would target a different node).
        assert!(!is_double_click(
            Some((5, 5, t0, tree)),
            (5, 6),
            within,
            tree
        ));
        // No previous click → never a double-click.
        assert!(!is_double_click(None, (5, 5), within, tree));
    }

    #[test]
    fn is_double_click_rejects_cross_origin_same_row() {
        // Safety is by construction: a title click cannot complete a tree double-click (or vice
        // versa) even when both land on the same screen row inside the window.
        let t0 = Instant::now();
        let within = t0 + DOUBLE_CLICK / 2;
        assert!(!is_double_click(
            Some((10, 0, t0, ClickOrigin::Tree)),
            (50, 0),
            within,
            ClickOrigin::ContentTitle,
        ));
        assert!(!is_double_click(
            Some((50, 0, t0, ClickOrigin::ContentTitle)),
            (10, 0),
            within,
            ClickOrigin::Tree,
        ));
        assert!(!is_double_click(
            Some((10, 3, t0, ClickOrigin::Finder)),
            (10, 3),
            within,
            ClickOrigin::Tree,
        ));
        // Same origin still pairs.
        assert!(is_double_click(
            Some((10, 0, t0, ClickOrigin::ContentTitle)),
            (50, 0),
            within,
            ClickOrigin::ContentTitle,
        ));
    }
}
