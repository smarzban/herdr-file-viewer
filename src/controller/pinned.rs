//! One frozen, in-memory preview snapshot and its lifecycle operation.

use super::*;

fn branch_label(branch: &crate::preview::BranchState) -> &str {
    match branch {
        crate::preview::BranchState::Named(name) => name,
        crate::preview::BranchState::Detached => "detached",
        crate::preview::BranchState::Unknown => "unknown",
    }
}

/// The one optional reference preview retained for this controller session.
///
/// The document is an applied render only; the interaction state starts as a clone of the active
/// preview and subsequently receives only pinned-viewport measurements. Neither side shares
/// mutable state with the active preview.
pub(super) struct PinnedSnapshot {
    pub(super) document: PreviewDocument,
    pub(super) interaction: PreviewInteractionState,
    /// The document's wrapped rows at the pinned width, kept while that width stays the same.
    pub(super) wrap_index: RefCell<Option<Arc<WrapIndex>>>,
}

/// A document to pin once git has named its branch. Whether it replaces the pin there is or takes it
/// away depends on that name.
pub(super) struct PendingPin {
    document: PreviewDocument,
    interaction: PreviewInteractionState,
    stamp: Option<PreviewStamp>,
}

impl Controller {
    pub(super) fn pinned_interaction(&self) -> Option<&PreviewInteractionState> {
        self.pinned_snapshot.as_ref().map(|pin| &pin.interaction)
    }

    pub(super) fn pinned_interaction_mut(&mut self) -> Option<&mut PreviewInteractionState> {
        self.pinned_snapshot
            .as_mut()
            .map(|pin| &mut pin.interaction)
    }

    pub(super) fn pinned_document(&self) -> Option<&PreviewDocument> {
        self.pinned_snapshot.as_ref().map(|pin| &pin.document)
    }

    /// Create, replace, remove, or reject the one in-memory pinned snapshot.
    ///
    /// It never starts a render because a pin is a clone of the already-applied document. While git is
    /// being asked which branch this is, the pin waits for the answer; asking for it once more takes
    /// that back.
    pub fn pin_active_preview(&mut self) -> Effects {
        self.name_document();
        let Some(document) = self.active_document().cloned() else {
            self.action_notice = Some(
                match self.active_display {
                    ActiveDisplay::Loading { .. } => "Cannot pin while preview is rendering",
                    ActiveDisplay::Directory { .. } => "Cannot pin a directory",
                    ActiveDisplay::EmptyTree(_) => "Cannot pin: no file is selected",
                    ActiveDisplay::Document(_) => unreachable!("checked above"),
                }
                .into(),
            );
            return Effects::redraw();
        };

        let withdrawn = self.pending_pin.take().is_some_and(|pin| {
            pin.document.origin().absolute_path() == document.origin().absolute_path()
        });
        if self.branch_known {
            if document.origin().branch() == &BranchState::Unknown {
                // The file changed while the branch did, so this may be the text of either.
                self.refresh_stale_preview();
                self.action_notice = Some("Not pinned: the preview has changed since".into());
            } else {
                self.toggle_pin(document, self.active_interaction.clone());
            }
        } else if withdrawn {
            self.action_notice = Some("Not pinned".into());
        } else {
            self.action_notice = Some("Pins once git has named the branch".into());
            self.pending_pin = Some(PendingPin {
                document,
                interaction: self.active_interaction.clone(),
                stamp: self.displayed_stamp.clone(),
            });
            if self.pending_git.is_none() {
                self.request_git_state(GitRefresh::Late); // the last one got no answer
            }
        }
        Effects::redraw()
    }

    /// Do what `p` was pressed for, now that git has named the branch or will not. Without that name
    /// the pin there was stays: whether this is the same file cannot be told.
    pub(super) fn settle_pending_pin(&mut self) {
        let Some(mut pin) = self.pending_pin.take() else {
            return;
        };
        let branch = self.branch_now(pin.document.origin().branch(), pin.stamp.as_ref());
        if !self.branch_known {
            self.action_notice = Some("Not pinned: git did not name the branch".into());
        } else if branch == BranchState::Unknown {
            self.action_notice = Some("Not pinned: the preview has changed since".into());
        } else {
            pin.document.set_branch(branch);
            self.toggle_pin(pin.document, pin.interaction);
        }
    }

    /// Pin `document`, or take the pin away when it is of the same file on the same branch.
    fn toggle_pin(&mut self, document: PreviewDocument, interaction: PreviewInteractionState) {
        self.action_notice = None;
        if self
            .pinned_snapshot
            .as_ref()
            .is_some_and(|pin| pin.document.origin().identity() == document.origin().identity())
        {
            self.pinned_snapshot = None;
            if self.focus == Focus::Pinned {
                self.focus = Focus::Content;
            }
        } else {
            let branch_change = self.pinned_snapshot.as_ref().and_then(|pin| {
                let old = pin.document.origin();
                let new = document.origin();
                (old.root() == new.root()
                    && old.root_relative_path() == new.root_relative_path()
                    && old.branch() != new.branch())
                .then(|| {
                    (
                        branch_label(old.branch()).to_owned(),
                        branch_label(new.branch()).to_owned(),
                    )
                })
            });
            self.pinned_snapshot = Some(PinnedSnapshot {
                document,
                interaction,
                wrap_index: RefCell::new(None),
            });
            if let Some((old, new)) = branch_change {
                self.action_notice = Some(format!("Replaced pin (branch changed: {old} → {new})"));
            }
        }
    }

    /// The rows `pin` is drawn on, laid out only from its own document and measured width.
    pub(super) fn pinned_rows(&self, pin: &PinnedSnapshot) -> RowMap {
        let lines = &pin.document.content().lines;
        if !pin.document.presentation().wrap() {
            return RowMap::PerLine(lines.len());
        }
        let width = pin.interaction.viewport_width;
        let mut kept = pin.wrap_index.borrow_mut();
        if let Some(index) = kept.as_ref().filter(|index| index.fits(width, None)) {
            return RowMap::Wrapped(Arc::clone(index));
        }
        self.extent_recomputes.set(self.extent_recomputes.get() + 1);
        let index = Arc::new(WrapIndex::new(lines, width, None));
        *kept = Some(Arc::clone(&index));
        RowMap::Wrapped(index)
    }

    /// Project the frozen snapshot for the shared Presenter path.
    pub(super) fn pinned_projection(&self) -> Option<PreviewProjection> {
        let pin = self.pinned_snapshot.as_ref()?;
        let presentation = pin.document.presentation();
        let rows = self.pinned_rows(pin);
        Some(PreviewProjection {
            content: pin.document.preview_text().shared(),
            max_width: Some(pin.document.preview_text().max_width()),
            notices: pin.document.notices().to_vec(),
            flash: None,
            title: None,
            rendering: false,
            scroll: pin.interaction.vertical_scroll,
            hscroll: pin.interaction.horizontal_scroll,
            rows: clamped_rows(&rows),
            wrap: presentation.wrap(),
            wrap_index: rows.into_wrap_index(),
            pad_left: presentation.pad_left(),
            search: pin.interaction.search.as_ref().map(|search| ContentSearch {
                matches: search.matches.clone(),
                current: search.current,
            }),
            line_select: None,
            selection: None,
            origin: Some(pin.document.origin().clone()),
        })
    }

    /// Record the pinned preview's independently measured viewport without triggering work.
    ///
    /// `None` means the structural layout did not draw the pinned region, so mirror the active
    /// preview's hidden-pane convention with a zero-sized viewport instead of retaining stale
    /// wide-layout dimensions. Returns `true` when clamping changed a scroll offset or hiding the
    /// pin shifted focus, so the run loop repaints the corrected state.
    pub(super) fn set_pinned_viewport(&mut self, viewport: Option<(u16, u16)>) -> bool {
        let (width, height) = viewport.unwrap_or_default();
        let mut need_redraw = false;
        if viewport.is_none() && self.focus == Focus::Pinned {
            // AC-17: a pin omitted for space cannot retain focus after the frame that hid it.
            self.focus = Focus::Content;
            need_redraw = true;
        }
        let Some(pin) = self.pinned_snapshot.as_mut() else {
            return need_redraw;
        };
        if width == pin.interaction.viewport_width && height == pin.interaction.viewport_height {
            return need_redraw; // unchanged — avoid re-walking the frozen document on every idle draw
        }
        pin.interaction.viewport_width = width;
        pin.interaction.viewport_height = height;
        let before = (
            pin.interaction.vertical_scroll,
            pin.interaction.horizontal_scroll,
        );
        let Some(rows) = self
            .pinned_snapshot
            .as_ref()
            .map(|pin| self.pinned_rows(pin))
        else {
            return need_redraw;
        };
        let Some(pin) = self.pinned_snapshot.as_mut() else {
            return need_redraw;
        };
        clamp_offsets(
            &mut pin.interaction,
            &rows,
            pin.document.preview_text(),
            pin.document.presentation().wrap(),
        );
        need_redraw
            || (
                pin.interaction.vertical_scroll,
                pin.interaction.horizontal_scroll,
            ) != before
    }
}
