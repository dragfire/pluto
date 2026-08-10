//! Pure agent-state transitions.
//!
//! Keeping this table separate from task spawning makes the protocol's legal
//! transitions reviewable without reading persistence, provider, or tool code.

use crate::agent::{AgentInput, AgentState, LlmPhase};

/// Apply one protocol input to the current state without performing I/O.
pub fn transition(state: AgentState, input: &AgentInput) -> AgentState {
    match state {
        AgentState::Idle => match input {
            AgentInput::Prompt(_) => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            _ => AgentState::Idle,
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
            _ => AgentState::AwaitingLlm { phase },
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
            _ => AgentState::AwaitingApproval {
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
            _ => AgentState::ExecutingTools { pending },
        },
        AgentState::Faulted(message) => match input {
            AgentInput::Prompt(_) => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            _ => AgentState::Faulted(message),
        },
    }
}
