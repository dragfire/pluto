//! The modal layer: what is in front of the transcript, and who gets the keys.
//!
//! Pluto has two classes of modal — an engine-initiated approval and a
//! user-initiated overlay — and they can be on screen at the same time: an
//! `ApprovalRequested` arrives asynchronously and does not consult the overlay,
//! and a `/resume` listing can arrive from the runtime while an approval is
//! already pending. Both orders are reachable.
//!
//! They used to live as two independent `Option` fields on `Screen`, with the
//! precedence between them written out twice — `view/layout.rs` rendered
//! approval-before-overlay while `state.rs` routed keys overlay-before-approval.
//! The two disagreed, so an approval landing over an open picker rendered the
//! approval prompt and delivered Enter to the invisible picker, resuming a
//! session instead of answering the prompt. See
//! `an_approval_over_an_open_picker_renders_and_routes_to_the_same_modal`.
//!
//! The fix is structural rather than a corrected comparison: precedence is
//! stated once, as [`ModalStack::top`], and both the renderer and the key
//! router read it. A third modal class is a new [`Priority`] row, not two more
//! branches that can drift apart.

use crate::ui::overlay::OverlayState;
pub(crate) mod approval;
use approval::ApprovalState;

/// One modal, tagged by class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Modal {
    /// A user-initiated picker or setup flow.
    Overlay(OverlayState),
    /// An engine-initiated approval request.
    Approval(ApprovalState),
}

/// Ordering between modal classes. Higher is nearer the front.
///
/// An approval outranks an overlay because it is the only one gating progress:
/// the turn is stopped until it is answered, and it cannot be dismissed without
/// a decision. A picker is a browse the user can come back to — and does, since
/// it is still there underneath once the approval resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Overlay,
    Approval,
}

impl Modal {
    fn priority(&self) -> Priority {
        match self {
            Self::Overlay(_) => Priority::Overlay,
            Self::Approval(_) => Priority::Approval,
        }
    }
}

/// The modals currently on screen, ordered back to front.
///
/// Ordered by [`Priority`] rather than by arrival, so the front modal does not
/// depend on which asynchronous event happened to land first. Holds at most one
/// modal per class: opening a second picker replaces the first, which is what
/// `/model` after `/resume` has always done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModalStack {
    /// Sorted by ascending priority, so the last element is the front one.
    entries: Vec<Modal>,
}

impl ModalStack {
    /// The modal that is on screen: the one that renders, and the one that
    /// receives keys. The single definition of precedence.
    pub(crate) fn top(&self) -> Option<&Modal> {
        self.entries.last()
    }

    pub(crate) fn overlay(&self) -> Option<&OverlayState> {
        self.entries.iter().find_map(|modal| match modal {
            Modal::Overlay(overlay) => Some(overlay),
            Modal::Approval(_) => None,
        })
    }

    pub(crate) fn overlay_mut(&mut self) -> Option<&mut OverlayState> {
        self.entries.iter_mut().find_map(|modal| match modal {
            Modal::Overlay(overlay) => Some(overlay),
            Modal::Approval(_) => None,
        })
    }

    pub(crate) fn approval(&self) -> Option<&ApprovalState> {
        self.entries.iter().find_map(|modal| match modal {
            Modal::Approval(approval) => Some(approval),
            Modal::Overlay(_) => None,
        })
    }

    pub(crate) fn approval_mut(&mut self) -> Option<&mut ApprovalState> {
        self.entries.iter_mut().find_map(|modal| match modal {
            Modal::Approval(approval) => Some(approval),
            Modal::Overlay(_) => None,
        })
    }

    pub(crate) fn set_overlay(&mut self, overlay: OverlayState) {
        self.replace(Modal::Overlay(overlay));
    }

    pub(crate) fn set_approval(&mut self, approval: ApprovalState) {
        self.replace(Modal::Approval(approval));
    }

    pub(crate) fn close_overlay(&mut self) {
        self.remove(Priority::Overlay);
    }

    pub(crate) fn close_approval(&mut self) {
        self.remove(Priority::Approval);
    }

    /// Remove a persisted permission row from the open permissions picker.
    /// Closing the empty picker is part of the same modal invariant: an empty
    /// surface would suggest that another grant can still be selected.
    pub(crate) fn revoke_grant(&mut self, id: &str) {
        let Some(picker) = self
            .overlay_mut()
            .and_then(OverlayState::permissions_picker_mut)
        else {
            return;
        };
        picker.remove(id);
        if picker.is_empty() {
            self.close_overlay();
        }
    }

    pub(crate) fn take_approval(&mut self) -> Option<ApprovalState> {
        let index = self
            .entries
            .iter()
            .position(|modal| modal.priority() == Priority::Approval)?;
        match self.entries.remove(index) {
            Modal::Approval(approval) => Some(approval),
            // Selected by priority immediately above, so the class is settled.
            Modal::Overlay(overlay) => {
                self.entries.insert(index, Modal::Overlay(overlay));
                None
            }
        }
    }

    /// Insert `modal`, evicting any existing modal of the same class and
    /// keeping the vector sorted by priority.
    fn replace(&mut self, modal: Modal) {
        let priority = modal.priority();
        self.remove(priority);
        // `partition_point` over a vector this short (at most one per class) is
        // clarity, not optimization: it states the invariant the field's doc
        // claims, so a third class inserts in the right place for free.
        let index = self
            .entries
            .partition_point(|existing| existing.priority() <= priority);
        self.entries.insert(index, modal);
    }

    fn remove(&mut self, priority: Priority) {
        self.entries.retain(|modal| modal.priority() != priority);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::session_picker::{SessionChoice, SessionPickerState};

    fn overlay() -> OverlayState {
        OverlayState::session_picker(SessionPickerState::new(
            vec![SessionChoice::new("s-1", "a task", 1)],
            None,
        ))
    }

    fn approval() -> ApprovalState {
        ApprovalState::new("req-1".to_string(), Vec::new())
    }

    /// The reachable ordering that produced the shipped bug: a picker opened
    /// first, an approval landing on top of it.
    #[test]
    fn an_approval_takes_the_front_when_it_arrives_over_an_overlay() {
        let mut stack = ModalStack::default();
        stack.set_overlay(overlay());
        stack.set_approval(approval());

        assert!(matches!(stack.top(), Some(Modal::Approval(_))));
        assert!(stack.overlay().is_some(), "the picker survives underneath");
    }

    /// The other reachable order — a `/resume` listing arriving from the
    /// runtime while an approval is already pending — must reach the same
    /// front modal. Priority ordering, not arrival ordering, is the point.
    #[test]
    fn an_overlay_opened_under_a_pending_approval_stays_behind_it() {
        let mut stack = ModalStack::default();
        stack.set_approval(approval());
        stack.set_overlay(overlay());

        assert!(matches!(stack.top(), Some(Modal::Approval(_))));
        assert!(stack.overlay().is_some());
    }

    #[test]
    fn resolving_the_approval_reveals_the_overlay_underneath() {
        let mut stack = ModalStack::default();
        stack.set_overlay(overlay());
        stack.set_approval(approval());

        assert!(stack.take_approval().is_some());
        assert!(matches!(stack.top(), Some(Modal::Overlay(_))));
        assert!(stack.approval().is_none());
        assert!(
            stack.take_approval().is_none(),
            "taking twice is idempotent"
        );
    }

    /// `/model` over an open `/resume` replaces the picker rather than stacking
    /// a second one, which is what the single-overlay field did before.
    #[test]
    fn a_second_overlay_replaces_the_first_rather_than_stacking() {
        let mut stack = ModalStack::default();
        stack.set_overlay(overlay());
        stack.set_overlay(OverlayState::plan_handoff(
            crate::ui::plan::PlanHandoffState::new(
                crate::ui::contract::PlanArtifact::new("a plan").expect("non-empty plan"),
            ),
        ));

        assert!(matches!(stack.top(), Some(Modal::Overlay(_))));
        assert_eq!(stack.entries.len(), 1);
    }

    #[test]
    fn closing_one_class_leaves_the_other_alone() {
        let mut stack = ModalStack::default();
        stack.set_overlay(overlay());
        stack.set_approval(approval());

        stack.close_overlay();
        assert!(stack.overlay().is_none());
        assert!(matches!(stack.top(), Some(Modal::Approval(_))));

        stack.close_approval();
        assert!(stack.top().is_none());
    }
}
