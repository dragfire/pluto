//! Approval state and decision mapping.
//!
//! The modal stack owns precedence; this module owns the closed action set and
//! the immutable request selection. The screen coordinator only sequences the
//! resulting decision with transcript and engine effects.

use crate::ui::transcript::LiveContent;
use pluto_engine::agent::{ApprovalCall, ApprovalDecision};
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
    pub const COUNT: usize = 5;

    /// Every action, in the order they are offered.
    ///
    /// The renderer iterates this rather than listing the variants again:
    /// a second spelling of the order is a second place to forget a variant,
    /// and one that would show a shorter menu without failing to compile.
    pub const ALL: [Self; Self::COUNT] = [
        Self::AllowOnce,
        Self::AllowSession,
        Self::AllowWorkspace,
        Self::Reject,
        Self::RejectWithFeedback,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::AllowOnce),
            1 => Some(Self::AllowSession),
            2 => Some(Self::AllowWorkspace),
            3 => Some(Self::Reject),
            4 => Some(Self::RejectWithFeedback),
            _ => None,
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::AllowOnce => 0,
            Self::AllowSession => 1,
            Self::AllowWorkspace => 2,
            Self::Reject => 3,
            Self::RejectWithFeedback => 4,
        }
    }

    /// Ordered least-durable first, so the cheapest answer is the one under
    /// the cursor when the list opens and the durable one takes a deliberate
    /// keystroke to reach.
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

/// The immutable request details plus the current list selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalState {
    subagent_id: Option<SubagentId>,
    request_id: String,
    calls: Vec<ApprovalCall>,
    selected: usize,
}

impl ApprovalState {
    pub(crate) fn new(request_id: String, calls: Vec<ApprovalCall>) -> Self {
        Self {
            subagent_id: None,
            request_id,
            calls,
            selected: 0,
        }
    }

    pub(crate) fn for_subagent(
        id: SubagentId,
        request_id: String,
        calls: Vec<ApprovalCall>,
    ) -> Self {
        Self {
            subagent_id: Some(id),
            request_id,
            calls,
            selected: 0,
        }
    }

    pub(crate) fn subagent_id(&self) -> Option<&SubagentId> {
        self.subagent_id.as_ref()
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn calls(&self) -> &[ApprovalCall] {
        &self.calls
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_action(&self) -> ApprovalAction {
        ApprovalAction::from_index(self.selected).unwrap_or(ApprovalAction::AllowOnce)
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        self.selected =
            (self.selected as isize + delta).rem_euclid(ApprovalAction::COUNT as isize) as usize;
    }

    pub(crate) fn select(&mut self, index: usize) -> bool {
        let Some(action) = ApprovalAction::from_index(index) else {
            return false;
        };
        self.selected = action.index();
        true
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
                subagent_id: self.subagent_id,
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
    pub(crate) subagent_id: Option<SubagentId>,
    pub(crate) request_id: String,
    pub(crate) decision: ApprovalDecision,
    pub(crate) call_ids: Vec<ToolCallId>,
}
