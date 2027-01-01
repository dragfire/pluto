//! The only path from a user's answer to authority to run a call.
//!
//! [`PendingApproval`] keeps what each call needs beside the call, and checks
//! each answer against the offer that was shown. What passes becomes
//! [`CheckedAnswers`], which nothing else can build and which rule founding and
//! [`execution_grant_for_call`] require.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use thiserror::Error;

use crate::access::ReadScopeDisplay;
use crate::agent::approval::{ApprovalCall, ApprovalOffer};
use crate::agent::protocol::{ApprovalDecision, WORKSPACE_GRANT_TTL};
use crate::history::MessageId;
use crate::providers::{ToolCall, ToolCallId};
use crate::tools::{
    ExecutionGrant, ExecutionRequirement, ExternalFilesystemRequest, GrantResolution, GrantScope,
    HostApprovalReason, Tool, ToolError,
};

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

/// One call the user is asked about.
#[derive(Debug)]
pub(super) struct WaitingCall {
    id: ToolCallId,
    shown: ApprovalCall,
    /// What an allow answer turns into a grant. Lives in memory only.
    requirement: ExecutionRequirement,
    answer: Option<CheckedAnswer>,
}

impl WaitingCall {
    /// `None` if the call needs no approval.
    pub(super) fn new(
        call: &ToolCall,
        tool: Option<&dyn Tool>,
        requirement: ExecutionRequirement,
        display: ReadScopeDisplay,
    ) -> Option<Self> {
        Some(Self {
            id: call.id.clone(),
            shown: ApprovalCall::for_requirement(call, tool, &requirement, display)?,
            requirement,
            answer: None,
        })
    }
}

/// The approval request the actor is waiting on.
#[derive(Debug)]
pub(super) struct PendingApproval {
    /// Providers reuse call ids across responses, so `request_id` alone could
    /// also name an earlier request in the same session.
    issuing_message_id: MessageId,
    request_id: ToolCallId,
    calls: Vec<WaitingCall>,
}

impl PendingApproval {
    pub(super) fn new(
        issuing_message_id: MessageId,
        request_id: ToolCallId,
        calls: Vec<WaitingCall>,
    ) -> Self {
        Self {
            issuing_message_id,
            request_id,
            calls,
        }
    }

    pub(super) fn calls(&self) -> impl Iterator<Item = &ApprovalCall> {
        self.calls.iter().map(|call| &call.shown)
    }

    /// Apply one answer to every call that has none yet.
    pub(super) fn answer_all(
        &mut self,
        issuing_message_id: MessageId,
        request_id: &ToolCallId,
        decision: ApprovalDecision,
    ) -> Result<(), AnswerError> {
        self.expect_request(issuing_message_id, request_id)?;
        let mut waiting: Vec<&mut WaitingCall> = self
            .calls
            .iter_mut()
            .filter(|call| call.answer.is_none())
            .collect();
        if waiting.is_empty() {
            return Err(AnswerError::AlreadyAnswered);
        }
        let offer = ApprovalOffer::common(waiting.iter().map(|call| &call.shown));
        let answer = CheckedAnswer::new(&offer, decision);
        for call in &mut waiting {
            call.answer = Some(answer);
        }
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
            .iter_mut()
            .find(|call| call.id == *id)
            .ok_or(AnswerError::UnknownCall)?;
        if call.answer.is_some() {
            return Err(AnswerError::AlreadyAnswered);
        }
        call.answer = Some(CheckedAnswer::new(call.shown.offer(), decision));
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
        let named: HashMap<&ToolCallId, ApprovalDecision> = decisions
            .iter()
            .map(|(id, decision)| (id, *decision))
            .collect();
        let exact = named.len() == decisions.len()
            && named.len() == self.calls.len()
            && self.calls.iter().all(|call| named.contains_key(&call.id));
        if !exact {
            tracing::warn!(
                waiting = self.calls.len(),
                answers = decisions.len(),
                "approval answers did not match the waiting calls; none of them will run"
            );
        }
        for call in &mut self.calls {
            call.answer = Some(match named.get(&call.id) {
                Some(decision) if exact => CheckedAnswer::new(call.shown.offer(), *decision),
                Some(_) | None => CheckedAnswer::Rejected,
            });
        }
        Ok(())
    }

    /// Close a child's request with every call denied.
    pub(super) fn withdraw_child(&mut self, request_id: &ToolCallId) -> Result<(), AnswerError> {
        self.expect_child_request(request_id)?;
        for call in &mut self.calls {
            call.answer = Some(CheckedAnswer::Denied);
        }
        Ok(())
    }

    pub(super) fn is_answered(&self) -> bool {
        self.calls.iter().all(|call| call.answer.is_some())
    }

    /// The answers, or `None` while a call still has none.
    pub(super) fn into_answers(self) -> Option<CheckedAnswers> {
        self.calls
            .into_iter()
            .map(|call| {
                let answered = AnsweredCall {
                    answer: call.answer?,
                    requirement: call.requirement,
                };
                Some((call.id, answered))
            })
            .collect::<Option<_>>()
            .map(CheckedAnswers)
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

#[derive(Debug)]
struct AnsweredCall {
    answer: CheckedAnswer,
    requirement: ExecutionRequirement,
}

/// Answers that passed [`PendingApproval`]'s checks, one per call that asked.
#[derive(Debug)]
pub(super) struct CheckedAnswers(HashMap<ToolCallId, AnsweredCall>);

impl CheckedAnswers {
    /// For a batch in which no call had to ask.
    pub(super) fn none() -> Self {
        Self(HashMap::new())
    }

    /// What the user allowed beyond the call `id` itself, if anything.
    pub(super) fn reuse(&self, id: &ToolCallId, now: SystemTime) -> Option<Reuse<'_>> {
        let AnsweredCall {
            answer,
            requirement,
        } = self.0.get(id)?;
        let scope = match answer {
            CheckedAnswer::AllowSession => GrantScope::Session,
            CheckedAnswer::AllowWorkspace => GrantScope::Workspace {
                expires_at: now + WORKSPACE_GRANT_TTL,
            },
            CheckedAnswer::AllowOnce | CheckedAnswer::Denied | CheckedAnswer::Rejected => {
                return None;
            }
        };
        match (requirement, scope) {
            (ExecutionRequirement::ExternalFilesystem(request), GrantScope::Session) => {
                Some(Reuse::Reads(request))
            }
            // Never offered: an external scope is not kept beyond the session.
            (ExecutionRequirement::ExternalFilesystem(_), GrantScope::Workspace { .. }) => None,
            (ExecutionRequirement::Sandboxed | ExecutionRequirement::HostApproval(_), scope) => {
                Some(Reuse::Rule(scope))
            }
        }
    }
}

/// What a lasting answer founds.
#[derive(Debug)]
pub(super) enum Reuse<'a> {
    /// A rule for calls like the approved one.
    Rule(GrantScope),
    /// The read scope that this request carried and the user saw.
    Reads(&'a ExternalFilesystemRequest),
}

/// What each call of one response needs, looked up by the model task so that
/// the actor never waits for a file system.
///
/// Beside the protocol and not in it, because a request to approve is in
/// memory only.
#[derive(Debug, Clone, Default)]
pub(super) struct PlannedRequirements(
    Arc<Mutex<HashMap<ToolCallId, Result<ExecutionRequirement, ToolError>>>>,
);

impl PlannedRequirements {
    pub(super) fn record(
        &self,
        id: ToolCallId,
        requirement: Result<ExecutionRequirement, ToolError>,
    ) {
        self.planned().insert(id, requirement);
    }

    /// A call that was not looked up fails here, so it is dispatched without
    /// any authority.
    pub(super) fn take(&self, id: &ToolCallId) -> Result<ExecutionRequirement, ToolError> {
        self.planned().remove(id).unwrap_or_else(|| {
            Err(ToolError::Execution {
                message: "what the call needs was not looked up".to_string(),
            })
        })
    }

    fn planned(
        &self,
    ) -> MutexGuard<'_, HashMap<ToolCallId, Result<ExecutionRequirement, ToolError>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The only place the runner decides what one call may do.
///
/// Takes the answer out of `answers`, so an approval is spent on one call.
pub(super) fn execution_grant_for_call(
    id: &ToolCallId,
    resolutions: &HashMap<ToolCallId, GrantResolution>,
    answers: &mut CheckedAnswers,
) -> ExecutionGrant {
    match resolutions.get(id) {
        None => ExecutionGrant::sandboxed(),
        Some(GrantResolution::AutoApproved(reason)) => {
            match HostApprovalReason::try_from(*reason) {
                Ok(reason) => ExecutionGrant::host_approved(reason),
                Err(error) => {
                    tracing::warn!(%error, "ignoring an automatic approval");
                    ExecutionGrant::sandboxed()
                }
            }
        }
        Some(GrantResolution::NeedsAsk(_)) => match answers.0.remove(id) {
            None => ExecutionGrant::sandboxed(),
            Some(AnsweredCall {
                answer,
                requirement,
            }) => match answer {
                CheckedAnswer::AllowOnce
                | CheckedAnswer::AllowSession
                | CheckedAnswer::AllowWorkspace => approved_grant(requirement),
                CheckedAnswer::Denied => ExecutionGrant::host_denied(),
                CheckedAnswer::Rejected => ExecutionGrant::answer_rejected(),
            },
        },
    }
}

/// The grant for exactly what the user was asked about.
fn approved_grant(requirement: ExecutionRequirement) -> ExecutionGrant {
    match requirement {
        ExecutionRequirement::Sandboxed => ExecutionGrant::sandboxed(),
        ExecutionRequirement::HostApproval(reason) => ExecutionGrant::host_approved(reason),
        ExecutionRequirement::ExternalFilesystem(request) => {
            ExecutionGrant::external_filesystem(request)
        }
    }
}
