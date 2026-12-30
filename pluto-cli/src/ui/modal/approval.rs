//! Approval state and decision mapping.
//!
//! The modal stack owns precedence; this module owns the closed action set and
//! the immutable request selection. The screen coordinator only sequences the
//! resulting decision with transcript and engine effects.

use crate::ui::transcript::LiveContent;
use pluto_engine::agent::{ApprovalCall, ApprovalDecision, ApprovalOffer};
use pluto_engine::history::MessageId;
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCallId;

/// The closed set of actions shown while a tool call awaits approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAction {
    AllowOnce,
    AllowSession,
    AllowWorkspace,
    Reject,
    RejectWithFeedback,
}

impl ApprovalAction {
    /// The menu rows for one engine choice.
    fn for_choice(choice: ApprovalDecision) -> &'static [Self] {
        match choice {
            ApprovalDecision::AllowOnce => &[Self::AllowOnce],
            ApprovalDecision::AllowSession => &[Self::AllowSession],
            ApprovalDecision::AllowWorkspace => &[Self::AllowWorkspace],
            ApprovalDecision::Deny => &[Self::Reject, Self::RejectWithFeedback],
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Approve once",
            Self::AllowSession => "Approve for this session",
            Self::AllowWorkspace => "Approve for this project (8h)",
            Self::Reject => "Reject",
            Self::RejectWithFeedback => "Reject with feedback",
        }
    }
}

/// Who asked, with what the engine needs besides `request_id` to route the
/// answer back to that one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalSource {
    Root { issuing_message_id: MessageId },
    Subagent(SubagentId),
}

/// The immutable request details plus the current list selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalState {
    source: ApprovalSource,
    request_id: String,
    calls: Vec<ApprovalCall>,
    actions: Vec<ApprovalAction>,
    selected: usize,
}

impl ApprovalState {
    pub(crate) fn new(
        source: ApprovalSource,
        request_id: String,
        calls: Vec<ApprovalCall>,
    ) -> Self {
        let actions = ApprovalOffer::common(&calls)
            .choices()
            .flat_map(ApprovalAction::for_choice)
            .copied()
            .collect();
        Self {
            source,
            request_id,
            calls,
            actions,
            selected: 0,
        }
    }

    pub(crate) fn subagent_id(&self) -> Option<&SubagentId> {
        match &self.source {
            ApprovalSource::Root { .. } => None,
            ApprovalSource::Subagent(id) => Some(id),
        }
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn calls(&self) -> &[ApprovalCall] {
        &self.calls
    }

    /// The menu rows, in the order the engine offers the choices.
    pub fn actions(&self) -> &[ApprovalAction] {
        &self.actions
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_action(&self) -> ApprovalAction {
        self.actions
            .get(self.selected)
            .copied()
            .unwrap_or(ApprovalAction::Reject)
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let rows = self.actions.len().max(1) as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(rows) as usize;
    }

    /// Returns `false`, leaving the selection alone, when there is no such row.
    pub(crate) fn select_row(&mut self, index: usize) -> bool {
        let found = index < self.actions.len();
        if found {
            self.selected = index;
        }
        found
    }

    /// Returns `false`, leaving the selection alone, when `action` is not
    /// offered.
    pub(crate) fn select(&mut self, action: ApprovalAction) -> bool {
        self.actions
            .iter()
            .position(|offered| *offered == action)
            .is_some_and(|index| self.select_row(index))
    }

    /// Resolve the selected action while keeping transcript mutation in the
    /// coordinator. The decision mapping belongs to the approval state; the
    /// coordinator still decides when the live rejection or cleared prompt is
    /// installed beside the modal transition.
    pub(crate) fn resolve(self) -> (ApprovalResolution, Option<LiveContent>) {
        let action = self.selected_action();
        let feedback = matches!(
            action,
            ApprovalAction::Reject | ApprovalAction::RejectWithFeedback
        )
        .then(|| rejected_approval(&self.calls));
        let decision = match action {
            ApprovalAction::AllowOnce => ApprovalDecision::AllowOnce,
            ApprovalAction::AllowSession => ApprovalDecision::AllowSession,
            ApprovalAction::AllowWorkspace => ApprovalDecision::AllowWorkspace,
            ApprovalAction::Reject | ApprovalAction::RejectWithFeedback => ApprovalDecision::Deny,
        };
        (
            ApprovalResolution {
                source: self.source,
                request_id: self.request_id,
                decision,
                call_ids: self
                    .calls
                    .into_iter()
                    .map(|call| ToolCallId::from(call.id))
                    .collect(),
            },
            feedback,
        )
    }
}

pub(crate) fn rejected_approval(calls: &[ApprovalCall]) -> LiveContent {
    let Some(call) = calls.first() else {
        return LiveContent::ApprovalRejected {
            name: "tool".to_string(),
            args: String::new(),
        };
    };
    LiveContent::ApprovalRejected {
        name: call.name.clone(),
        args: call.args.clone(),
    }
}

/// A confirmed action that the reducer can turn into an external effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalResolution {
    pub(crate) source: ApprovalSource,
    pub(crate) request_id: String,
    pub(crate) decision: ApprovalDecision,
    pub(crate) call_ids: Vec<ToolCallId>,
}
