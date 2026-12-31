//! Approval state and decision mapping.
//!
//! The modal stack owns precedence; this module owns the closed action set and
//! the immutable request selection. The screen coordinator only sequences the
//! resulting decision with transcript and engine effects.

use std::collections::VecDeque;

use crate::ui::transcript::LiveContent;
use pluto_engine::agent::{
    ApprovalCall, ApprovalDecision, ApprovalOffer, ArgumentPreview, ExternalFilesView,
};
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

/// The calls that one answer covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    calls: Vec<ApprovalCall>,
    /// One for each of `calls`. Made once, because the arguments of a write
    /// can be a whole file and the prompt is drawn many times.
    previews: Vec<Option<ArgumentPreview>>,
    actions: Vec<ApprovalAction>,
}

impl Step {
    fn new(calls: Vec<ApprovalCall>) -> Self {
        let actions = ApprovalOffer::common(&calls)
            .choices()
            .flat_map(ApprovalAction::for_choice)
            .copied()
            .collect();
        let previews = calls
            .iter()
            .map(|call| {
                let shows_arguments = call.external_files().is_some() || call.mcp_tool().is_some();
                shows_arguments.then(|| call.argument_preview())
            })
            .collect();
        Self {
            calls,
            previews,
            actions,
        }
    }
}

/// One request of the engine. A call that has to be allowed alone is a step of
/// its own, and the engine gets no answer before the last step has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalState {
    source: ApprovalSource,
    request_id: String,
    step: Step,
    later: VecDeque<Step>,
    answered: Vec<AnsweredStep>,
    selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AnsweredStep {
    calls: Vec<ApprovalCall>,
    decision: ApprovalDecision,
}

/// What follows once the user has answered the step in front.
#[derive(Debug)]
pub(crate) enum ApprovalProgress {
    NextStep(ApprovalState),
    /// The second part shows the first rejection, if there is one.
    Resolved(ApprovalResolution, Option<LiveContent>),
}

impl ApprovalState {
    pub(crate) fn new(
        source: ApprovalSource,
        request_id: String,
        calls: Vec<ApprovalCall>,
    ) -> Self {
        let (alone, together): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .partition(|call| call.reason.is_allowed_alone());
        let mut steps: VecDeque<_> = alone
            .into_iter()
            .map(|call| Step::new(vec![call]))
            .collect();
        let step = match (together.is_empty(), steps.pop_front()) {
            (true, Some(first)) => first,
            (true, None) => Step::new(together),
            (false, first) => {
                if let Some(first) = first {
                    steps.push_front(first);
                }
                Step::new(together)
            }
        };
        Self {
            source,
            request_id,
            step,
            later: steps,
            answered: Vec::new(),
            selected: 0,
        }
    }

    /// Which step is in front, from 1, and how many there are.
    pub(crate) fn step(&self) -> (usize, usize) {
        let current = self.answered.len() + 1;
        (current, current + self.later.len())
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

    /// The calls of the step in front.
    pub fn calls(&self) -> &[ApprovalCall] {
        &self.step.calls
    }

    /// Each of [`Self::calls`] that shows its arguments.
    pub(crate) fn previews(&self) -> impl Iterator<Item = (&ApprovalCall, &ArgumentPreview)> {
        self.step
            .calls
            .iter()
            .zip(&self.step.previews)
            .filter_map(|(call, preview)| Some((call, preview.as_ref()?)))
    }

    /// The menu rows, in the order the engine offers the choices.
    pub fn actions(&self) -> &[ApprovalAction] {
        &self.step.actions
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_action(&self) -> ApprovalAction {
        self.actions()
            .get(self.selected)
            .copied()
            .unwrap_or(ApprovalAction::Reject)
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let rows = self.actions().len().max(1) as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(rows) as usize;
    }

    /// Returns `false`, leaving the selection alone, when there is no such row.
    pub(crate) fn select_row(&mut self, index: usize) -> bool {
        let found = index < self.actions().len();
        if found {
            self.selected = index;
        }
        found
    }

    /// Returns `false`, leaving the selection alone, when `action` is not
    /// offered.
    pub(crate) fn select(&mut self, action: ApprovalAction) -> bool {
        self.actions()
            .iter()
            .position(|offered| *offered == action)
            .is_some_and(|index| self.select_row(index))
    }

    /// Answer the step in front with the selected action while keeping
    /// transcript mutation in the coordinator. The decision mapping belongs to
    /// the approval state; the coordinator still decides when the live rejection
    /// or cleared prompt is installed beside the modal transition.
    pub(crate) fn resolve(mut self) -> ApprovalProgress {
        let decision = match self.selected_action() {
            ApprovalAction::AllowOnce => ApprovalDecision::AllowOnce,
            ApprovalAction::AllowSession => ApprovalDecision::AllowSession,
            ApprovalAction::AllowWorkspace => ApprovalDecision::AllowWorkspace,
            ApprovalAction::Reject | ApprovalAction::RejectWithFeedback => ApprovalDecision::Deny,
        };
        self.answered.push(AnsweredStep {
            calls: self.step.calls,
            decision,
        });
        if let Some(step) = self.later.pop_front() {
            self.step = step;
            self.selected = 0;
            return ApprovalProgress::NextStep(self);
        }
        let feedback = self
            .answered
            .iter()
            .find(|step| step.decision == ApprovalDecision::Deny)
            .map(|step| rejected_approval(&step.calls));
        let answers = match self.answered.as_slice() {
            [only] => ApprovalAnswers::Together(only.decision),
            _ => ApprovalAnswers::ByStep,
        };
        let decisions = self.answered.into_iter().flat_map(|step| {
            let calls = step.calls.into_iter();
            calls.map(move |call| (ToolCallId::from(call.id), step.decision))
        });
        ApprovalProgress::Resolved(
            ApprovalResolution {
                source: self.source,
                request_id: self.request_id,
                answers,
                decisions: decisions.collect(),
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
        args: match (call.external_files(), call.mcp_tool()) {
            (Some(files), _) => rejected_files(&call.name, files),
            (None, Some(mcp)) => {
                format!(
                    "{} on the MCP server {}",
                    mcp.shown_tool(),
                    mcp.shown_server()
                )
            }
            (None, None) => call.args.clone(),
        },
    }
}

/// The files and not the arguments, which can hold the whole text of a file.
fn rejected_files(tool: &str, files: &ExternalFilesView) -> String {
    let mut line = tool.to_string();
    if let Some(first) = files.targets.first() {
        line.push(' ');
        line.push_str(&first.shown_path());
    }
    match files.targets.len().saturating_sub(1) {
        0 => {}
        1 => line.push_str(" and 1 more file"),
        more => line.push_str(&format!(" and {more} more files")),
    }
    line
}

/// A confirmed action that the reducer can turn into an external effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalResolution {
    pub(crate) source: ApprovalSource,
    pub(crate) request_id: String,
    pub(crate) answers: ApprovalAnswers,
    /// One for every call of the request.
    pub(crate) decisions: Vec<(ToolCallId, ApprovalDecision)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalAnswers {
    /// The user gave one answer to the whole request.
    Together(ApprovalDecision),
    ByStep,
}
