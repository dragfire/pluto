//! Pure conversion from stored history to transcript content.
//!
//! Replay resolves tool calls across the complete history before selecting the
//! visible suffix. It returns content for the `Transcript` owner to
//! install, so replay cannot mutate turn state, open modals, or start work.

use std::collections::HashMap;
use std::sync::Arc;

use pluto_engine::agent::ToolStatus;
use pluto_engine::history::{HistoryEntry, InterruptionCause, Role, ToolOutcome};

use super::content::{ActivityCall, ActivityDetail, ActivityState, LiveContent};
use super::reports::format_agent_transition;

pub(crate) fn restore_entries(
    entries: &[HistoryEntry],
    limit: usize,
    detail: ActivityDetail,
    workspace_root: Option<Arc<std::path::Path>>,
) -> Vec<LiveContent> {
    if detail == ActivityDetail::Compact {
        return restore_compact_entries(entries, limit, workspace_root);
    }
    let mut dispatched: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut blocks = Vec::new();
    let mut activity = ActivityState::new();
    for entry in entries {
        let message = match entry {
            HistoryEntry::Message(message) => message,
            HistoryEntry::ToolCancelled {
                tool_call_id,
                cause,
            } => {
                let (name, args) = dispatched
                    .get(tool_call_id.as_str())
                    .copied()
                    .unwrap_or(("tool", ""));
                blocks.push(LiveContent::ToolComplete {
                    name: name.to_string(),
                    args: args.to_string(),
                    output: cause.tool_result().to_string(),
                    status: ToolStatus::Cancelled,
                });
                continue;
            }
            HistoryEntry::TurnInterrupted { cause } => {
                blocks.push(LiveContent::Notice(match cause {
                    InterruptionCause::UserCancellation => "Interrupted by user".to_string(),
                    InterruptionCause::ProcessEnded => {
                        "Interrupted because Pluto exited".to_string()
                    }
                    // Restored from history, so the usage numbers the live
                    // notice carried are gone. The dimension is what a
                    // reader of an old transcript needs anyway.
                    InterruptionCause::BudgetExhausted(kind) => {
                        format!("Stopped: reached the {} limit", kind.label())
                    }
                }));
                continue;
            }
            HistoryEntry::AgentTransition { transition } => {
                blocks.push(LiveContent::Notice(format_agent_transition(transition)));
                continue;
            }
        };
        for call in &message.tool_calls {
            dispatched.insert(call.id.as_str(), (&call.name, &call.args));
        }
        if matches!(message.role, Role::Assistant)
            && let Some(reasoning) = message.reasoning.as_deref()
            && !reasoning.trim().is_empty()
        {
            blocks.push(LiveContent::Reasoning(reasoning.into()));
        }
        let content = match message.role {
            Role::User => LiveContent::Echo(message.content.clone()),
            Role::Assistant if !message.content.trim().is_empty() => {
                LiveContent::Markdown(message.content.clone())
            }
            // An assistant turn that only issued tool calls has no text of
            // its own; its calls surface as the results below.
            Role::Assistant => continue,
            Role::Tool => {
                let (name, args) = message
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| dispatched.get(id).copied())
                    .unwrap_or(("tool", ""));
                if detail == ActivityDetail::Compact {
                    activity.calls.push(ActivityCall {
                        id: message.tool_call_id.clone().unwrap_or_default(),
                        name: name.to_string(),
                        args: args.to_string(),
                        output: message.content.clone(),
                        status: message.tool_status.map(|status| match status {
                            ToolOutcome::Ok => ToolStatus::Ok,
                            ToolOutcome::Err => ToolStatus::Err,
                            ToolOutcome::Cancelled => ToolStatus::Cancelled,
                        }),
                        workspace_root: workspace_root.clone(),
                    });
                    continue;
                }
                LiveContent::ToolComplete {
                    name: name.to_string(),
                    args: args.to_string(),
                    output: message.content.clone(),
                    status: ToolStatus::Ok,
                }
            }
            Role::System => continue,
        };
        blocks.push(content);
    }
    if detail == ActivityDetail::Compact && activity.has_content() {
        blocks.push(LiveContent::ActivityReceipt(activity));
    }
    blocks.into_iter().rev().take(limit).rev().collect()
}

fn restore_compact_entries(
    entries: &[HistoryEntry],
    limit: usize,
    workspace_root: Option<Arc<std::path::Path>>,
) -> Vec<LiveContent> {
    let mut dispatched: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut activity = ActivityState::new();
    let mut blocks = Vec::new();
    let flush = |activity: &mut ActivityState, blocks: &mut Vec<LiveContent>| {
        if activity.has_content() {
            blocks.push(LiveContent::ActivityReceipt(std::mem::replace(
                activity,
                ActivityState::new(),
            )));
        }
    };
    for entry in entries {
        match entry {
            HistoryEntry::Message(message) => {
                for call in &message.tool_calls {
                    dispatched.insert(call.id.as_str(), (&call.name, &call.args));
                }
                if message.role == Role::Assistant {
                    if let Some(reasoning) = message.reasoning.as_deref() {
                        activity.push_reasoning(reasoning);
                    }
                    if !message.content.trim().is_empty() {
                        flush(&mut activity, &mut blocks);
                        blocks.push(LiveContent::Markdown(message.content.clone()));
                    }
                } else if message.role == Role::User {
                    flush(&mut activity, &mut blocks);
                    blocks.push(LiveContent::Echo(message.content.clone()));
                } else if message.role == Role::Tool {
                    let (name, args) = message
                        .tool_call_id
                        .as_deref()
                        .and_then(|id| dispatched.get(id).copied())
                        .unwrap_or(("tool", ""));
                    activity.calls.push(ActivityCall {
                        id: message.tool_call_id.clone().unwrap_or_default(),
                        name: name.to_string(),
                        args: args.to_string(),
                        output: message.content.clone(),
                        status: message.tool_status.map(|status| match status {
                            ToolOutcome::Ok => ToolStatus::Ok,
                            ToolOutcome::Err => ToolStatus::Err,
                            ToolOutcome::Cancelled => ToolStatus::Cancelled,
                        }),
                        workspace_root: workspace_root.clone(),
                    });
                }
            }
            HistoryEntry::ToolCancelled {
                tool_call_id,
                cause,
            } => {
                let (name, args) = dispatched
                    .get(tool_call_id.as_str())
                    .copied()
                    .unwrap_or(("tool", ""));
                activity.calls.push(ActivityCall {
                    id: tool_call_id.as_str().to_string(),
                    name: name.to_string(),
                    args: args.to_string(),
                    output: cause.tool_result().to_string(),
                    status: Some(ToolStatus::Cancelled),
                    workspace_root: workspace_root.clone(),
                });
            }
            HistoryEntry::TurnInterrupted { cause } => {
                flush(&mut activity, &mut blocks);
                blocks.push(LiveContent::Notice(match cause {
                    InterruptionCause::UserCancellation => "Interrupted by user".to_string(),
                    InterruptionCause::ProcessEnded => {
                        "Interrupted because Pluto exited".to_string()
                    }
                    // Restored from history, so the usage numbers the live
                    // notice carried are gone. The dimension is what a
                    // reader of an old transcript needs anyway.
                    InterruptionCause::BudgetExhausted(kind) => {
                        format!("Stopped: reached the {} limit", kind.label())
                    }
                }));
            }
            HistoryEntry::AgentTransition { transition } => {
                flush(&mut activity, &mut blocks);
                blocks.push(LiveContent::Notice(format_agent_transition(transition)));
            }
        }
    }
    flush(&mut activity, &mut blocks);
    blocks.into_iter().rev().take(limit).rev().collect()
}
