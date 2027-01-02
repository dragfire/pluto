use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::AgentRunner;
use super::turn::record_source_model_request;
use super::turn::record_source_response;
use crate::agent::budget::SharedTokenCeiling;
use crate::agent::compaction::{
    CompactionRequest, KEEP_RECENT_ENTRIES, MIN_BUDGET_FOR_SUMMARY_BYTES, ModelCompactor,
    SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_MIN_BYTES, SUMMARY_SYSTEM_PROMPT,
    compaction_threshold_bytes, min_reclaim_bytes,
};
use crate::agent::protocol::{AgentEvent, AgentInput, CompactionBudgetDecision, CompactionFailure};
use crate::agent::{AgentError, Result};
use crate::context::{
    BYTES_PER_TOKEN, add_checkpoint_recall_index, message_bytes, plain_message_bytes,
};
use crate::history::{Checkpoint, HistoryEntry, IdentifiedHistoryEntry, Message, MessageId, Role};
use crate::providers::TokenUsage;
use crate::store::{
    CompactedHistory, HistoryStore as _, IdentifiedMessage, flatten, pinned_prompts,
};
use std::sync::Mutex;
/// What the pre-assembly compaction attempt settled on.
pub(super) enum CompactionAttempt {
    /// Assemble the request from these messages. `failure` is set when
    /// summarization was attempted and produced no checkpoint, so the trim that
    /// follows can be reported as the fallback it is.
    Prepared {
        messages: Vec<IdentifiedMessage>,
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
    cancel_token: &CancellationToken,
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
fn track_compaction_group(entry: &HistoryEntry, pending: &mut HashSet<String>) {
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
        | HistoryEntry::Summary { .. }
        | HistoryEntry::Attachment { .. } => {}
    }
}

/// How many entries of `span` fit under `limit` as whole tool-call groups.
pub(super) fn summarizable_len(
    span: &[IdentifiedHistoryEntry],
    mut used_bytes: usize,
    limit: usize,
) -> usize {
    let mut pending_calls = HashSet::new();
    let mut safe_len = 0;
    for (index, identified) in span.iter().enumerate() {
        let message_size = message_bytes(&identified.entry.clone().into_message());
        if used_bytes.saturating_add(message_size) > limit {
            break;
        }
        used_bytes = used_bytes.saturating_add(message_size);
        track_compaction_group(&identified.entry, &mut pending_calls);
        let attachment_follows = matches!(
            span.get(index + 1).map(|next| &next.entry),
            Some(HistoryEntry::Attachment { .. })
        );
        if pending_calls.is_empty() && !attachment_follows {
            safe_len = index + 1;
        }
    }
    safe_len
}

fn entry_is_user(entry: &HistoryEntry) -> bool {
    matches!(entry, HistoryEntry::Message(message) if message.role == Role::User)
}

pub(super) fn request_messages(
    mut history: CompactedHistory,
    recall_result_available: bool,
) -> (Vec<IdentifiedMessage>, CompactionSummaryHistory) {
    let checkpoint_id = history.checkpoint.as_ref().map(|checkpoint| checkpoint.id);
    let summary_history = CompactionSummaryHistory {
        checkpoint: history.checkpoint.clone(),
        pinned: history.pinned.clone(),
        tail_user_positions: history
            .tail
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry_is_user(&entry.entry).then_some(index))
            .collect(),
    };
    let covered = std::mem::take(&mut history.covered);
    let messages = add_checkpoint_recall_index(
        history.into_messages(),
        &covered,
        checkpoint_id,
        recall_result_available,
    );
    (messages, summary_history)
}

/// What choosing a span to summarize needs after the request took the rest.
pub(super) struct CompactionSummaryHistory {
    checkpoint: Option<Checkpoint>,
    pinned: Vec<IdentifiedMessage>,
    tail_user_positions: Vec<usize>,
}

/// The most that a summary of `selected`, the first entries of the tail, can
/// take off the request. It assumes the shortest valid summary and leaves out
/// the reference index, because neither is known yet.
pub(super) fn most_reclaimable_bytes(
    active: &[IdentifiedMessage],
    history: &CompactionSummaryHistory,
    selected: &[IdentifiedHistoryEntry],
) -> usize {
    let Some(boundary) = selected.last().map(|entry| entry.id) else {
        return 0;
    };
    let newer_prompt_in_tail = history
        .tail_user_positions
        .iter()
        .any(|index| *index >= selected.len());
    let covered_prompts = history
        .pinned
        .iter()
        .filter_map(|pinned| pinned.id)
        .chain(
            selected
                .iter()
                .filter(|entry| entry_is_user(&entry.entry))
                .map(|entry| entry.id),
        )
        .collect::<Vec<_>>();
    let kept = pinned_prompts(covered_prompts.into_iter(), newer_prompt_in_tail);
    // Compared by id, because the row of a checkpoint is newer than its boundary.
    let old_checkpoint = history.checkpoint.as_ref().map(|checkpoint| checkpoint.id);
    let replaced = active
        .iter()
        .filter(|message| {
            message.id.is_some_and(|id| {
                Some(id) == old_checkpoint || (id <= boundary && !kept.contains(&id))
            })
        })
        .map(|message| message_bytes(&message.message))
        .sum::<usize>();
    replaced.saturating_sub(plain_message_bytes("").saturating_add(SUMMARY_MIN_BYTES))
}

impl AgentRunner {
    pub(super) async fn attempt_compaction(
        &self,
        session_id: &str,
        budget: Option<usize>,
        model_silence_timeout: Duration,
        token_ceiling: Option<&SharedTokenCeiling>,
        source_usage: &Mutex<crate::agent::BudgetUsage>,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> Result<CompactionAttempt> {
        let mode = self.compaction_mode();
        let recall_result_available = self.recall_result_available();
        let compacted = self.history_store.load_compacted(session_id).await?;
        let mut history_snapshot = CompactionHistorySnapshot::from(&compacted);
        let (active, compacted) = request_messages(compacted, recall_result_available);
        let active_bytes: usize = active
            .iter()
            .map(|entry| message_bytes(&entry.message))
            .sum();
        let Some(budget) = budget.filter(|_| mode.summarizes()) else {
            return Ok(CompactionAttempt::Prepared {
                messages: active,
                failure: None,
                history_snapshot,
            });
        };
        // A small request budget cannot carry a useful checkpoint and its live
        // tail, so the bounded fallback trim handles it directly.
        if budget < MIN_BUDGET_FOR_SUMMARY_BYTES {
            return Ok(CompactionAttempt::Prepared {
                messages: active,
                failure: None,
                history_snapshot,
            });
        }

        if active_bytes <= compaction_threshold_bytes(budget) {
            return Ok(CompactionAttempt::Prepared {
                messages: active,
                failure: None,
                history_snapshot,
            });
        }

        // Scoped so the guard is released before the first `await` below: a
        // `std::sync::MutexGuard` is not `Send`, and holding one across an
        // await would make this whole task unspawnable.
        let suppression = {
            let mut retry = self
                .compaction_retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retry.may_attempt(history_snapshot.durable_history_bytes) {
                None
            } else {
                Some(
                    retry
                        .take_abandoned_notice()
                        .then_some(CompactionFailure::Abandoned),
                )
            }
        };
        if let Some(failure) = suppression {
            return Ok(CompactionAttempt::Prepared {
                messages: active,
                failure,
                history_snapshot,
            });
        }

        let Some(candidate_boundary) = self
            .history_store
            .checkpoint_boundary(session_id, KEEP_RECENT_ENTRIES)
            .await?
        else {
            return Ok(self.compaction_deferred(active, history_snapshot, budget));
        };
        // A boundary that does not advance past the active checkpoint would
        // summarize a summary and reclaim nothing.
        if compacted
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| candidate_boundary <= checkpoint.covers_through_id)
        {
            return Ok(self.compaction_deferred(active, history_snapshot, budget));
        }

        let previous_cover = compacted
            .checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.covers_through_id);
        let span = self
            .history_store
            .load_entries_span(session_id, previous_cover, candidate_boundary)
            .await?;
        let summary_system = Message {
            role: Role::System,
            content: SUMMARY_SYSTEM_PROMPT.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        };
        let prior_checkpoint = compacted.checkpoint.as_ref().map(|checkpoint| Message {
            role: Role::Assistant,
            content: format!("Previous context checkpoint:\n{}", checkpoint.content),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        });
        let system_and_output_bytes = message_bytes(&summary_system)
            .saturating_add(SUMMARY_MAX_OUTPUT_TOKENS as usize * BYTES_PER_TOKEN);
        let summary_input_limit = budget.saturating_sub(system_and_output_bytes);
        let mut used_bytes = compacted
            .pinned
            .iter()
            .map(|entry| message_bytes(&entry.message))
            .sum::<usize>();
        used_bytes = used_bytes.saturating_add(prior_checkpoint.as_ref().map_or(0, message_bytes));
        let safe_len = summarizable_len(&span, used_bytes, summary_input_limit);
        if safe_len == 0 {
            return Ok(self.compaction_deferred(active, history_snapshot, budget));
        }
        let selected = &span[..safe_len];
        let reclaimable = most_reclaimable_bytes(&active, &compacted, selected);
        let required = min_reclaim_bytes(budget);
        if reclaimable < required {
            tracing::debug!(reclaimable, required, "a summary could not reclaim enough");
            return Ok(self.compaction_deferred(active, history_snapshot, budget));
        }
        let boundary = selected.last().map(|entry| entry.id).ok_or_else(|| {
            AgentError::Failure("bounded compaction span lost its boundary".to_string())
        })?;
        let covered_entries = selected.len();
        let mut covered = Vec::with_capacity(
            covered_entries + compacted.pinned.len() + usize::from(prior_checkpoint.is_some()),
        );
        covered.extend(compacted.pinned.iter().map(|entry| entry.message.clone()));
        if let Some(checkpoint) = prior_checkpoint {
            covered.push(checkpoint);
        }
        covered.extend(flatten(
            selected.iter().map(|identified| identified.entry.clone()),
        ));
        let summary_request_bytes = message_bytes(&summary_system)
            .saturating_add(covered.iter().map(message_bytes).sum::<usize>());
        let reserved_tokens = u64::try_from(summary_request_bytes.div_ceil(BYTES_PER_TOKEN))
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(SUMMARY_MAX_OUTPUT_TOKENS));
        let input = CompactionRequest {
            session_id: session_id.to_string(),
            covered,
        };

        let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
        self.input_tx
            .send(AgentInput::CompactionStarted {
                reserved_tokens,
                decision: Some(decision_tx),
            })
            .await?;
        let decision = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(CompactionAttempt::Cancelled),
            decision = decision_rx => decision.map_err(|_| AgentError::InputChannelClosed)?,
        };
        match decision {
            CompactionBudgetDecision::Proceed => {}
            CompactionBudgetDecision::Declined(kind) => {
                tracing::debug!(?kind, "summarization deferred by the prompt-turn budget");
                return Ok(self.compaction_deferred(active, history_snapshot, budget));
            }
            CompactionBudgetDecision::StopTurn(_) => {
                return Ok(CompactionAttempt::BudgetExhausted);
            }
        }

        let provider = self
            .provider_for(self.spec().provider_id())
            .ok_or_else(|| {
                AgentError::Configuration(format!(
                    "unknown provider: {}",
                    self.spec().provider_id()
                ))
            })?;
        let compactor = ModelCompactor::new(provider, model_silence_timeout);
        self.emit(AgentEvent::ContextCompacting).await?;

        let summary_request = async {
            record_source_model_request(source_usage);
            self.publish_one_run_source_usage();
            compactor.compact(input).await
        };
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(CompactionAttempt::Cancelled),
            outcome = summary_request => outcome,
        };

        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                match self
                    .finish_compaction(reserved_tokens, None, cancel_token)
                    .await?
                {
                    CompactionContinuation::Continue => {}
                    CompactionContinuation::StopTurn => {
                        return Ok(CompactionAttempt::BudgetExhausted);
                    }
                    CompactionContinuation::Cancelled => {
                        return Ok(CompactionAttempt::Cancelled);
                    }
                }
                return Ok(self.compaction_failed(
                    session_id,
                    active,
                    history_snapshot,
                    budget,
                    CompactionFailure::Provider(error.to_string()),
                ));
            }
        };
        record_source_response(source_usage, token_ceiling, outcome.usage.as_ref());
        self.publish_one_run_source_usage();
        if let Some(usage) = &outcome.usage {
            self.emit(AgentEvent::AuxiliaryUsage {
                usage: Some(usage.clone()),
            })
            .await?;
        }
        match self
            .finish_compaction(reserved_tokens, outcome.usage.as_ref(), cancel_token)
            .await?
        {
            CompactionContinuation::Continue => {}
            CompactionContinuation::StopTurn => {
                return Ok(CompactionAttempt::BudgetExhausted);
            }
            CompactionContinuation::Cancelled => {
                return Ok(CompactionAttempt::Cancelled);
            }
        }

        // Before anything is written and before any byte count is taken: a
        // truncated summary reclaims the most of all, by saying the least.
        let summary = match outcome.validate() {
            Ok(summary) => summary.to_string(),
            Err(rejection) => {
                return Ok(self.compaction_failed(
                    session_id,
                    active,
                    history_snapshot,
                    budget,
                    CompactionFailure::Unusable(rejection.detail()),
                ));
            }
        };

        let invalidated_calls = self
            .history_store
            .covered_tool_call_ids(session_id, boundary)
            .await?;
        self.history_store
            .save_checkpoint(session_id, boundary, &summary)
            .await?;
        for call in invalidated_calls {
            self.forget_call(&call);
        }

        let after = self.history_store.load_compacted(session_id).await?;
        history_snapshot = CompactionHistorySnapshot::from(&after);
        let (messages, _) = request_messages(after, recall_result_available);
        let after_bytes: usize = messages
            .iter()
            .map(|entry| message_bytes(&entry.message))
            .sum();
        let reclaimed = active_bytes.saturating_sub(after_bytes);
        if reclaimed < required {
            // The checkpoint stays, but the growth gap prevents repeatedly
            // spending a summary request on marginal relief.
            return Ok(self.compaction_failed(
                session_id,
                messages,
                history_snapshot,
                budget,
                CompactionFailure::Ineffective {
                    reclaimed_bytes: reclaimed,
                    required_bytes: required,
                },
            ));
        }

        self.compaction_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_success();
        // The trim notice is keyed on a growing touched-count; a successful
        // compaction resets the boundary, so the next genuine trim must be able
        // to report itself again.
        self.trim_reported.store(0, Ordering::Relaxed);

        self.emit(AgentEvent::ContextCompacted {
            reclaimed_bytes: reclaimed,
            covered_entries,
        })
        .await?;

        Ok(CompactionAttempt::Prepared {
            messages,
            failure: None,
            history_snapshot,
        })
    }

    async fn finish_compaction(
        &self,
        reserved_tokens: u64,
        usage: Option<&TokenUsage>,
        cancel_token: &CancellationToken,
    ) -> Result<CompactionContinuation> {
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        self.input_tx
            .send(AgentInput::CompactionFinished {
                reserved_tokens,
                usage: usage.cloned(),
                continue_turn: Some(continue_tx),
            })
            .await?;
        await_compaction_continuation(continue_rx, cancel_token).await
    }

    /// Record a failed attempt and hand back the messages to assemble anyway.
    ///
    /// One place, so the retry bookkeeping cannot be forgotten on one of the
    /// several failure paths — which is how an attempt comes to repeat on every
    /// request.
    pub(super) fn compaction_failed(
        &self,
        session_id: &str,
        messages: Vec<IdentifiedMessage>,
        history_snapshot: CompactionHistorySnapshot,
        budget: usize,
        failure: CompactionFailure,
    ) -> CompactionAttempt {
        let mut failure = failure;
        let failure_kind = match &failure {
            CompactionFailure::Provider(_) => "provider",
            CompactionFailure::Unusable(_) => "unusable_summary",
            CompactionFailure::Ineffective { .. } => "ineffective",
            CompactionFailure::Abandoned => "abandoned",
        };
        if crate::providers::payload_logging_enabled() {
            tracing::warn!(
                session_id,
                failure_kind,
                reason = %failure.message(),
                "context summarization did not produce an effective request; trimming instead"
            );
        } else {
            tracing::warn!(
                session_id,
                failure_kind,
                "context summarization did not produce an effective request; trimming instead"
            );
        }
        let mut retry = self
            .compaction_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &failure {
            CompactionFailure::Provider(_) | CompactionFailure::Unusable(_) => {
                retry.record_failure(history_snapshot.durable_history_bytes, budget);
            }
            CompactionFailure::Ineffective { .. } => {
                retry.record_ineffective(history_snapshot.durable_history_bytes, budget);
            }
            CompactionFailure::Abandoned => retry.record_abandoned(),
        }
        if retry.take_abandoned_notice() {
            failure = CompactionFailure::Abandoned;
        }
        drop(retry);
        CompactionAttempt::Prepared {
            messages,
            failure: Some(failure),
            history_snapshot,
        }
    }

    fn compaction_deferred(
        &self,
        messages: Vec<IdentifiedMessage>,
        history_snapshot: CompactionHistorySnapshot,
        budget: usize,
    ) -> CompactionAttempt {
        self.compaction_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_deferred(history_snapshot.durable_history_bytes, budget);
        CompactionAttempt::Prepared {
            messages,
            failure: None,
            history_snapshot,
        }
    }
}
