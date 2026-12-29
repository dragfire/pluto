//! Pure conversion from stored history to transcript content.
//!
//! Replay resolves tool calls across the complete history before selecting the
//! visible suffix. It returns content for the `Transcript` owner to
//! install, so replay cannot mutate turn state, open modals, or start work.

use std::collections::HashMap;
use std::sync::Arc;

use pluto_engine::agent::ToolStatus;
use pluto_engine::history::{HistoryEntry, InterruptionCause, Role};

use super::content::{ActivityCall, ActivityDetail, ActivityState, LiveContent};
use super::reports::format_agent_transition;

const COMPACTION_REPLAY_NOTICE: &str = "Context summarized";

/// Notice text for a restored `TurnInterrupted` record. One function for both
/// the full and compact replay paths: duplicating the match is a second place
/// to forget a cause.
fn interruption_notice(cause: &InterruptionCause) -> String {
    match cause {
        InterruptionCause::UserCancellation => "Interrupted by user".to_string(),
        InterruptionCause::ProcessEnded => "Interrupted because Pluto exited".to_string(),
        InterruptionCause::AgentFault => {
            "Interrupted: a tool result could not be saved".to_string()
        }
        InterruptionCause::Killed => {
            "Interrupted: child stopped after cancellation grace period".to_string()
        }
        // Restored from history, so the usage numbers the live notice carried
        // are gone. The dimension is what a reader of an old transcript needs
        // anyway.
        InterruptionCause::BudgetExhausted(kind) => {
            format!("Stopped: reached the {} limit", kind.label())
        }
    }
}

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
                blocks.push(LiveContent::Notice(interruption_notice(cause)));
                continue;
            }
            HistoryEntry::AgentTransition { transition } => {
                blocks.push(LiveContent::Notice(format_agent_transition(transition)));
                continue;
            }
            // Covered messages remain durable for reconstruction and audit.
            // Replay the fact of compaction at its chronological position,
            // without exposing summary prose or duplicating that work.
            HistoryEntry::Summary { .. } => {
                blocks.push(LiveContent::Notice(COMPACTION_REPLAY_NOTICE.to_string()));
                continue;
            }
            // For the model only.
            HistoryEntry::Attachment { .. } => continue,
        };
        for call in &message.tool_calls {
            dispatched.insert(call.id.as_str(), (&call.name, call.args.raw()));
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
                LiveContent::ToolComplete {
                    name: name.to_string(),
                    args: args.to_string(),
                    output: message.content.clone(),
                    // A row stored before `tool_status` existed has no outcome
                    // to restore; it predates any failure this could report,
                    // so it reads as the success it was displayed as.
                    status: message.tool_status.map_or(ToolStatus::Ok, ToolStatus::from),
                }
            }
            Role::System => continue,
        };
        blocks.push(content);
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
                    dispatched.insert(call.id.as_str(), (&call.name, call.args.raw()));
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
                        status: message.tool_status.map(ToolStatus::from),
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
                blocks.push(LiveContent::Notice(interruption_notice(cause)));
            }
            HistoryEntry::AgentTransition { transition } => {
                flush(&mut activity, &mut blocks);
                blocks.push(LiveContent::Notice(format_agent_transition(transition)));
            }
            HistoryEntry::Summary { .. } => {
                flush(&mut activity, &mut blocks);
                blocks.push(LiveContent::Notice(COMPACTION_REPLAY_NOTICE.to_string()));
            }
            HistoryEntry::Attachment { .. } => {}
        }
    }
    flush(&mut activity, &mut blocks);
    blocks.into_iter().rev().take(limit).rev().collect()
}

#[cfg(test)]
mod tests {
    use super::{COMPACTION_REPLAY_NOTICE, restore_entries};
    use crate::ui::transcript::{ActivityDetail, LiveContent};
    use pluto_engine::history::{HistoryEntry, Message, MessageId, Role};

    fn user(content: &str) -> HistoryEntry {
        HistoryEntry::Message(Message {
            role: Role::User,
            content: content.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        })
    }

    #[test]
    fn an_attachment_is_never_replayed() {
        let entries = [
            user("go"),
            HistoryEntry::Attachment {
                tool_call_id: "c".into(),
                content: "ATTACHED_RULES".to_string(),
            },
        ];

        for detail in [ActivityDetail::Verbose, ActivityDetail::Compact] {
            let blocks = restore_entries(&entries, usize::MAX, detail, None);
            assert_eq!(blocks.len(), 1, "{blocks:?}");
            assert!(!format!("{blocks:?}").contains("ATTACHED_RULES"));
        }
    }

    #[test]
    fn compaction_record_survives_full_and_compact_transcript_replay() {
        let entries = [
            user("opening task"),
            HistoryEntry::Summary {
                covers_through_id: MessageId::from(1),
                content: "private summary prose must not be replayed".to_string(),
            },
            user("follow-up"),
        ];

        for detail in [ActivityDetail::Verbose, ActivityDetail::Compact] {
            let blocks = restore_entries(&entries, usize::MAX, detail, None);
            let marker = blocks
                .iter()
                .position(|block| {
                    matches!(block, LiveContent::Notice(text) if text == COMPACTION_REPLAY_NOTICE)
                })
                .expect("the persisted compaction record is visible after restart");
            assert!(
                marker > 0 && marker + 1 < blocks.len(),
                "the record stays between the covered work and the later prompt: {blocks:?}"
            );
            assert!(
                blocks.iter().any(
                    |block| matches!(block, LiveContent::Echo(text) if text == "opening task")
                )
            );
            assert!(
                blocks
                    .iter()
                    .any(|block| matches!(block, LiveContent::Echo(text) if text == "follow-up"))
            );
            assert!(!format!("{blocks:?}").contains("private summary prose"));
        }
    }
}
