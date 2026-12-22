//! One frozen, in-memory preview snapshot and its lifecycle operation.

use super::*;

fn branch_label(branch: &crate::preview::BranchState) -> &str {
    match branch {
        crate::preview::BranchState::Named(name) => name,
        crate::preview::BranchState::Detached => "detached",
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
    /// It never starts a render because a pin is a clone of the already-applied document.
    pub fn pin_active_preview(&mut self) -> Effects {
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

        self.action_notice = None;
        if self
            .pinned_snapshot
            .as_ref()
            .is_some_and(|pin| pin.document.origin().identity() == document.origin().identity())
        {
            self.pinned_snapshot = None;
            self.pinned_v_extent = None;
            self.pinned_h_extent = None;
            if self.focus == Focus::Pinned {
                self.focus = Focus::Content;
            }
        } else {
            self.pinned_v_extent = None;
            self.pinned_h_extent = None;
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
                interaction: self.active_interaction.clone(),
            });
            if let Some((old, new)) = branch_change {
                self.action_notice = Some(format!("Replaced pin (branch changed: {old} → {new})"));
            }
        }
        Effects::redraw()
    }

    /// Project the frozen snapshot for the shared Presenter path.
    pub(super) fn pinned_projection(&self) -> Option<PreviewProjection> {
        let pin = self.pinned_snapshot.as_ref()?;
        let presentation = pin.document.presentation();
        Some(PreviewProjection {
            content: pin.document.shared_content(),
            notices: pin.document.notices().to_vec(),
            flash: None,
            title: None,
            rendering: false,
            scroll: pin.interaction.vertical_scroll,
            hscroll: pin.interaction.horizontal_scroll,
            rows: rendered_rows(
                &pin.interaction,
                &pin.document.content().lines,
                presentation.wrap(),
                0,
            ),
            wrap: presentation.wrap(),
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
        clamp_offsets(
            &mut pin.interaction,
            &pin.document.content().lines,
            pin.document.presentation().wrap(),
            0,
        );
        need_redraw
            || (
                pin.interaction.vertical_scroll,
                pin.interaction.horizontal_scroll,
            ) != before
    }
}
