//! The compaction seams the runner's request path works in terms of.
//!
//! The attempt the pre-assembly step settled on, the continuation an actor waits
//! for while a summary streams, and the history snapshot a summary reports
//! against. Types and pure history helpers: the decision they describe can be
//! read without the loop that produces them.

use super::*;

/// What the pre-assembly compaction attempt settled on.
pub(super) enum CompactionAttempt {
    /// Assemble the request from these messages. `failure` is set when
    /// summarization was attempted and produced no checkpoint, so the trim that
    /// follows can be reported as the fallback it is.
    Prepared {
        messages: Vec<Message>,
        failure: Option<CompactionFailure>,
        history_snapshot: CompactionHistorySnapshot,
    },
    /// The user cancelled during the summarization. The turn ends and no
    /// further provider request is made.
    Cancelled,
    /// Reported usage exhausted the turn token cap; the actor already closed
    /// the turn and the primary provider request must not be issued.
    BudgetExhausted,
}

pub(super) enum CompactionContinuation {
    Continue,
    StopTurn,
    Cancelled,
}

pub(super) async fn await_compaction_continuation(
    continue_rx: tokio::sync::oneshot::Receiver<bool>,
    cancel_token: &tokio_util::sync::CancellationToken,
) -> Result<CompactionContinuation> {
    tokio::select! {
        biased;
        result = continue_rx => match result.map_err(|_| AgentError::InputChannelClosed)? {
            false => Ok(CompactionContinuation::StopTurn),
            true if cancel_token.is_cancelled() => Ok(CompactionContinuation::Cancelled),
            true => Ok(CompactionContinuation::Continue),
        },
        _ = cancel_token.cancelled() => Ok(CompactionContinuation::Cancelled),
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CompactionHistorySnapshot {
    pub(super) durable_history_bytes: usize,
    pub(super) protected_prefix_len: usize,
    pub(super) active_checkpoint_id: Option<MessageId>,
    pub(super) checkpoint_covers_through_id: Option<MessageId>,
    pub(super) active_summary_covered_entries: Option<u64>,
}

impl From<&CompactedHistory> for CompactionHistorySnapshot {
    fn from(history: &CompactedHistory) -> Self {
        Self {
            durable_history_bytes: history.durable_history_bytes,
            protected_prefix_len: history.pinned.len() + usize::from(history.checkpoint.is_some()),
            active_checkpoint_id: history.checkpoint.as_ref().map(|cp| cp.id),
            checkpoint_covers_through_id: history
                .checkpoint
                .as_ref()
                .map(|cp| cp.covers_through_id),
            active_summary_covered_entries: history.active_summary_covered_entries,
        }
    }
}

pub(super) fn track_compaction_group(entry: &HistoryEntry, pending: &mut HashSet<String>) {
    match entry {
        HistoryEntry::Message(message) => {
            for call in &message.tool_calls {
                pending.insert(call.id.as_str().to_string());
            }
            if let Some(call_id) = &message.tool_call_id {
                pending.remove(call_id);
            }
        }
        HistoryEntry::ToolCancelled { tool_call_id, .. } => {
            pending.remove(tool_call_id.as_str());
        }
        HistoryEntry::TurnInterrupted { .. }
        | HistoryEntry::AgentTransition { .. }
        | HistoryEntry::Summary { .. } => {}
    }
}

pub(super) fn entry_is_user(entry: &HistoryEntry) -> bool {
    matches!(entry, HistoryEntry::Message(message) if message.role == Role::User)
}

pub(super) fn selected_user_prompts_are_pinned(
    compacted: &CompactedHistory,
    selected: &[crate::history::IdentifiedHistoryEntry],
    newer_user_in_tail: bool,
) -> bool {
    if selected.is_empty() || !selected.iter().all(|item| entry_is_user(&item.entry)) {
        return false;
    }
    // Checkpoint reconstruction pins the opening prompt and the newest
    // covered prompt, except that a newer user prompt in the tail suppresses
    // the latter. The selected slice is clipped by row id, so duplicate text
    // cannot make a newly covered row look already pinned.
    match (compacted.checkpoint.is_some(), newer_user_in_tail) {
        (false, false) => selected.len() <= 2,
        (false, true) => selected.len() == 1,
        (true, false) => selected.len() == 1,
        (true, true) => false,
    }
}
