//! Pure agent-state transitions.
//!
//! Keeping this table separate from task spawning makes the protocol's legal
//! transitions reviewable without reading persistence, provider, or tool code.
//!
//! Every arm is enumerated. The `_ =>` catch-alls this table used to end with
//! were cheaper to read but meant a new `AgentInput` compiled silently into
//! "does nothing everywhere", which is exactly the review this file exists to
//! force.

use crate::agent::{AgentInput, AgentState, LlmPhase};

/// Apply one protocol input to the current state without performing I/O.
pub fn transition(state: AgentState, input: &AgentInput) -> AgentState {
    match state {
        AgentState::Idle => match input {
            AgentInput::Prompt(_) => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. } => AgentState::Idle,
        },
        AgentState::AwaitingLlm { phase } => match input {
            AgentInput::StreamingStarted => AgentState::AwaitingLlm {
                phase: LlmPhase::Streaming,
            },
            AgentInput::ReasoningStarted => AgentState::AwaitingLlm {
                phase: LlmPhase::Reasoning,
            },
            AgentInput::LlmCompleted { calls, .. } if calls.is_empty() => AgentState::Idle,
            AgentInput::LlmCompleted { calls, .. } => AgentState::ExecutingTools {
                pending: calls.iter().map(|call| call.id.clone()).collect(),
            },
            AgentInput::LlmFailed(error) => AgentState::Faulted(error.to_string()),
            AgentInput::LlmCancelled => AgentState::Idle,
            AgentInput::Prompt(_)
            | AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. } => AgentState::AwaitingLlm { phase },
        },
        AgentState::AwaitingApproval {
            request_id,
            calls,
            approval_reasons,
        } => match input {
            AgentInput::ApprovalResolved {
                request_id: resolved_id,
                ..
            } if *resolved_id == request_id => AgentState::ExecutingTools {
                pending: calls.iter().map(|call| call.id.clone()).collect(),
            },
            AgentInput::CancelRequested => AgentState::Idle,
            // A resolution for a different request id is stale — the batch it
            // approved is gone — so it must not release this one.
            AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::Prompt(_)
            | AgentInput::ShutdownRequested
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. } => AgentState::AwaitingApproval {
                request_id,
                calls,
                approval_reasons,
            },
        },
        AgentState::ExecutingTools { pending } => match input {
            AgentInput::ToolCompleted { id, .. } | AgentInput::ToolFailed { id, .. }
                if pending.contains(id) =>
            {
                let mut pending = pending;
                pending.remove(id);
                if pending.is_empty() {
                    AgentState::AwaitingLlm {
                        phase: LlmPhase::Connecting,
                    }
                } else {
                    AgentState::ExecutingTools { pending }
                }
            }
            AgentInput::CancelRequested => AgentState::Idle,
            // A report for an id outside `pending` belongs to a cancelled batch;
            // removing nothing is correct, and it must not empty the set.
            AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::Prompt(_)
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled => AgentState::ExecutingTools { pending },
        },
        AgentState::Faulted(message) => match input {
            AgentInput::Prompt(_) => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            // The first error is the root cause; a later failure arriving here
            // would replace it with a symptom.
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. } => AgentState::Faulted(message),
        },
    }
}
