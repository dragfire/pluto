//! The only path from a user's answer to authority to run a call.
//!
//! [`PendingApproval`] checks each answer against the offer that was shown.
//! What passes becomes [`CheckedAnswers`], which nothing else can build and
//! which rule founding and [`execution_grant_for_call`] require.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use thiserror::Error;

use crate::agent::approval::{ApprovalCall, ApprovalOffer};
use crate::agent::protocol::{ApprovalDecision, WORKSPACE_GRANT_TTL};
use crate::history::MessageId;
use crate::providers::{ToolCall, ToolCallId};
use crate::tools::{ApprovalReason, ExecutionGrant, GrantResolution, GrantScope};

/// Why an answer was ignored. The open request, if any, keeps waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub(super) enum AnswerError {
    #[error("no approval request is open")]
    NoOpenRequest,
    #[error("the answer is for a different approval request")]
    OtherRequest,
    #[error("the answer names a call that is not waiting for approval")]
    UnknownCall,
    #[error("the call already has an answer")]
    AlreadyAnswered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckedAnswer {
    AllowOnce,
    AllowSession,
    AllowWorkspace,
    Denied,
    /// The answer was for this call but was not one it could be given.
    Rejected,
}

impl CheckedAnswer {
    fn new(offer: &ApprovalOffer, decision: ApprovalDecision) -> Self {
        if !offer.allows(decision) {
            tracing::warn!(
                ?decision,
                "an approval answer was not one of the offered choices; the call will not run"
            );
            return Self::Rejected;
        }
        match decision {
            ApprovalDecision::AllowOnce => Self::AllowOnce,
            ApprovalDecision::AllowSession => Self::AllowSession,
            ApprovalDecision::AllowWorkspace => Self::AllowWorkspace,
            ApprovalDecision::Deny => Self::Denied,
        }
    }
}

/// The approval request the actor is waiting on.
#[derive(Debug)]
pub(super) struct PendingApproval {
    /// Providers reuse call ids across responses, so `request_id` alone could
    /// also name an earlier request in the same session.
    issuing_message_id: MessageId,
    request_id: ToolCallId,
    calls: Vec<ApprovalCall>,
    answers: HashMap<ToolCallId, CheckedAnswer>,
}

impl PendingApproval {
    pub(super) fn new(
        issuing_message_id: MessageId,
        request_id: ToolCallId,
        calls: &[ToolCall],
        resolutions: &HashMap<ToolCallId, GrantResolution>,
    ) -> Self {
        let calls = calls
            .iter()
            .filter_map(|call| match resolutions.get(&call.id) {
                Some(GrantResolution::NeedsAsk(reason)) => Some(ApprovalCall::new(
                    call.id.as_str(),
                    call.name.as_str(),
                    call.args.raw(),
                    *reason,
                )),
                Some(GrantResolution::AutoApproved(_)) | None => None,
            })
            .collect();
        Self {
            issuing_message_id,
            request_id,
            calls,
            answers: HashMap::new(),
        }
    }

    pub(super) fn calls(&self) -> &[ApprovalCall] {
        &self.calls
    }

    /// Apply one answer to every call that has none yet.
    pub(super) fn answer_all(
        &mut self,
        issuing_message_id: MessageId,
        request_id: &ToolCallId,
        decision: ApprovalDecision,
    ) -> Result<(), AnswerError> {
        self.expect_request(issuing_message_id, request_id)?;
        let waiting: Vec<&ApprovalCall> = self
            .calls
            .iter()
            .filter(|call| !self.answers.contains_key(&call_id(call)))
            .collect();
        if waiting.is_empty() {
            return Err(AnswerError::AlreadyAnswered);
        }
        let answer = CheckedAnswer::new(&ApprovalOffer::common(waiting.iter().copied()), decision);
        let answers: Vec<_> = waiting
            .into_iter()
            .map(|call| (call_id(call), answer))
            .collect();
        self.answers.extend(answers);
        Ok(())
    }

    /// Answer one call. The first answer is final.
    pub(super) fn answer_call(
        &mut self,
        issuing_message_id: MessageId,
        request_id: &ToolCallId,
        id: &ToolCallId,
        decision: ApprovalDecision,
    ) -> Result<(), AnswerError> {
        self.expect_request(issuing_message_id, request_id)?;
        let call = self
            .calls
            .iter()
            .find(|call| call.id == id.as_str())
            .ok_or(AnswerError::UnknownCall)?;
        if self.answers.contains_key(id) {
            return Err(AnswerError::AlreadyAnswered);
        }
        self.answers
            .insert(id.clone(), CheckedAnswer::new(call.offer(), decision));
        Ok(())
    }

    /// Answer a child's whole request at once.
    ///
    /// Answers that do not name every waiting call exactly once are an answer
    /// to some other batch. The request still closes, with every call
    /// rejected, because its prompt is already gone and the child would
    /// otherwise wait forever.
    pub(super) fn answer_child(
        &mut self,
        request_id: &ToolCallId,
        decisions: &[(ToolCallId, ApprovalDecision)],
    ) -> Result<(), AnswerError> {
        self.expect_child_request(request_id)?;
        let waiting: HashSet<ToolCallId> = self.calls.iter().map(call_id).collect();
        let named: HashMap<&ToolCallId, ApprovalDecision> = decisions
            .iter()
            .map(|(id, decision)| (id, *decision))
            .collect();
        let exact = named.len() == decisions.len()
            && named.len() == waiting.len()
            && waiting.iter().all(|id| named.contains_key(id));
        if !exact {
            tracing::warn!(
                waiting = waiting.len(),
                answers = decisions.len(),
                "approval answers did not match the waiting calls; none of them will run"
            );
        }
        self.answers = self
            .calls
            .iter()
            .map(|call| {
                let id = call_id(call);
                let answer = match named.get(&id) {
                    Some(decision) if exact => CheckedAnswer::new(call.offer(), *decision),
                    Some(_) | None => CheckedAnswer::Rejected,
                };
                (id, answer)
            })
            .collect();
        Ok(())
    }

    /// Close a child's request with every call denied.
    pub(super) fn withdraw_child(&mut self, request_id: &ToolCallId) -> Result<(), AnswerError> {
        self.expect_child_request(request_id)?;
        self.answers = self
            .calls
            .iter()
            .map(|call| (call_id(call), CheckedAnswer::Denied))
            .collect();
        Ok(())
    }

    pub(super) fn is_answered(&self) -> bool {
        self.calls
            .iter()
            .all(|call| self.answers.contains_key(&call_id(call)))
    }

    /// The answers, or `None` while a call still has none.
    pub(super) fn into_answers(self) -> Option<CheckedAnswers> {
        self.is_answered().then_some(CheckedAnswers(self.answers))
    }

    fn expect_request(
        &self,
        issuing_message_id: MessageId,
        request_id: &ToolCallId,
    ) -> Result<(), AnswerError> {
        if self.issuing_message_id != issuing_message_id {
            return Err(AnswerError::OtherRequest);
        }
        self.expect_child_request(request_id)
    }

    /// A child's request id already contains its message id.
    fn expect_child_request(&self, request_id: &ToolCallId) -> Result<(), AnswerError> {
        if self.request_id != *request_id {
            return Err(AnswerError::OtherRequest);
        }
        Ok(())
    }
}

fn call_id(call: &ApprovalCall) -> ToolCallId {
    ToolCallId::from(call.id.as_str())
}

/// Answers that passed [`PendingApproval`]'s checks, one per call that asked.
#[derive(Debug)]
pub(super) struct CheckedAnswers(HashMap<ToolCallId, CheckedAnswer>);

impl CheckedAnswers {
    /// For a batch in which no call had to ask.
    pub(super) fn none() -> Self {
        Self(HashMap::new())
    }

    /// How long the user let the approval of `id` be reused, if at all.
    pub(super) fn reuse_scope(&self, id: &ToolCallId, now: SystemTime) -> Option<GrantScope> {
        match self.0.get(id)? {
            CheckedAnswer::AllowSession => Some(GrantScope::Session),
            CheckedAnswer::AllowWorkspace => Some(GrantScope::Workspace {
                expires_at: now + WORKSPACE_GRANT_TTL,
            }),
            CheckedAnswer::AllowOnce | CheckedAnswer::Denied | CheckedAnswer::Rejected => None,
        }
    }
}

/// The only place the runner decides what one call may do.
pub(super) fn execution_grant_for_call(
    id: &ToolCallId,
    resolutions: &HashMap<ToolCallId, GrantResolution>,
    answers: &CheckedAnswers,
) -> ExecutionGrant {
    match resolutions.get(id) {
        None => ExecutionGrant::sandboxed(),
        Some(GrantResolution::AutoApproved(reason)) => host_grant(*reason),
        Some(GrantResolution::NeedsAsk(reason)) => match answers.0.get(id) {
            Some(
                CheckedAnswer::AllowOnce
                | CheckedAnswer::AllowSession
                | CheckedAnswer::AllowWorkspace,
            ) => host_grant(*reason),
            Some(CheckedAnswer::Denied) => ExecutionGrant::host_denied(),
            Some(CheckedAnswer::Rejected) => ExecutionGrant::answer_rejected(),
            None => ExecutionGrant::sandboxed(),
        },
    }
}

/// A generic host grant does not say which files the user allowed, so it is
/// never made for a reason that needs the user's explicit answer.
fn host_grant(reason: ApprovalReason) -> ExecutionGrant {
    if reason.requires_explicit_answer() {
        ExecutionGrant::sandboxed()
    } else {
        ExecutionGrant::host_approved()
    }
}
