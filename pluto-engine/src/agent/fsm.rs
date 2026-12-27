//! Pure agent-state transitions.
//!
//! Keeping this table separate from task spawning makes the protocol's legal
//! transitions reviewable without reading persistence, provider, or tool code.
//!
//! Exhaustive arms make new inputs require an explicit decision in each phase.

use crate::agent::{AgentInput, AgentState, LlmPhase};

/// Apply one protocol input to the current state without performing I/O.
pub fn transition(state: AgentState, input: &AgentInput) -> AgentState {
    match state {
        AgentState::Idle => match input {
            AgentInput::Prompt(_) | AgentInput::ContinueSubagent { .. } => {
                AgentState::AwaitingLlm {
                    phase: LlmPhase::Connecting,
                }
            }
            AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::ContinueAfterChildren { .. }
            | AgentInput::CompleteAfterChildren { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::ToolTaskFailed { .. }
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. } => AgentState::Idle,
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
            // The compaction pair is where it is actually sent from, and it is
            // deliberately state-preserving: a summarization happens *inside*
            // the wait for this turn's model request, so the phase the UI shows
            // must not move. They carry budget accounting, not control flow.
            AgentInput::Prompt(_)
            | AgentInput::ContinueSubagent { .. }
            | AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::ContinueAfterChildren { .. }
            | AgentInput::CompleteAfterChildren { .. }
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::ToolTaskFailed { .. }
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. } => AgentState::AwaitingLlm { phase },
        },
        AgentState::AwaitingChildren => match input {
            AgentInput::ContinueAfterChildren { .. } => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            AgentInput::CompleteAfterChildren { .. } => AgentState::Idle,
            AgentInput::CancelRequested => AgentState::Idle,
            AgentInput::Prompt(_)
            | AgentInput::ContinueSubagent { .. }
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::ToolTaskFailed { .. }
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. } => AgentState::AwaitingChildren,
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
            | AgentInput::ContinueSubagent { .. }
            | AgentInput::ShutdownRequested
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::ContinueAfterChildren { .. }
            | AgentInput::CompleteAfterChildren { .. }
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::ToolTaskFailed { .. }
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. } => AgentState::AwaitingApproval {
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
            //
            // `ToolTaskFailed` is unchanged in every state: the runner
            // intercepts it ahead of this function because the fault needs
            // sibling tasks halted and history reconciled, and the resulting
            // `Faulted` message describes that recovery rather than the bare
            // task error.
            AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::ToolTaskFailed { .. }
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. }
            | AgentInput::Prompt(_)
            | AgentInput::ContinueSubagent { .. }
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::ContinueAfterChildren { .. }
            | AgentInput::CompleteAfterChildren { .. }
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled => AgentState::ExecutingTools { pending },
        },
        AgentState::Faulted(message) => match input {
            AgentInput::Prompt(_) | AgentInput::ContinueSubagent { .. } => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::ContinueAfterChildren { .. }
            | AgentInput::CompleteAfterChildren { .. }
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::LlmCompleted { .. }
            // The first error is the root cause; a later failure arriving here
            // would replace it with a symptom.
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled
            | AgentInput::ToolCompleted { .. }
            | AgentInput::ToolFailed { .. }
            | AgentInput::ToolTaskFailed { .. }
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. } => AgentState::Faulted(message),
        },
    }
}
