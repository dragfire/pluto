use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::AgentRunner;
use super::approval::PlannedRequirements;
use super::compaction::CompactionAttempt;
use super::frame::{HistoryBound, RequestFrame};
use super::turn::record_source_model_request;
use super::turn::record_source_response;
use crate::access::ExternalAccessMode;
use crate::agent::budget::BudgetKind;
use crate::agent::budget::SharedTokenCeiling;
use crate::agent::child::ChildTerminalCause;
use crate::agent::compaction::compaction_threshold_bytes;
use crate::agent::protocol::{
    AgentEvent, AgentInput, ContextBudgetSource, ContextSnapshot, LlmPhase, ToolStatus,
};
use crate::agent::{AgentError, Result};
use crate::config::CompactionMode;
use crate::context::{
    BYTES_PER_TOKEN, ContextAssembler, explicit_context_limit_tokens, message_bytes,
};
use crate::history::MessageId;
use crate::history::ToolCallOccurrence;
use crate::history::{History, Message, Role};
use crate::identity::OperationId;
use crate::instructions::Attachment;
use crate::providers::{ProviderError, ProviderTimeoutPhase, StreamEvent, ToolCall, ToolCallId};
use crate::store::HistoryStore as _;
use crate::tools::{FilteredToolView, TouchedFile};
use std::sync::Mutex;
/// File-producing tool calls can stream thousands of argument fragments. A
/// heartbeat keeps the frontend's volatile preparation state fresh without
/// turning each hidden JSON fragment into a terminal repaint.
const TOOL_CALL_DRAFT_HEARTBEAT: Duration = Duration::from_secs(1);

impl AgentRunner {
    /// Spawns a background task that streams from the active LLM provider and
    /// reports the outcome back on the input channel.
    ///
    /// The accumulated text lives in this task's locals, never in the FSM state
    /// (D10), so every exit — completion, stream error, cancellation — has to
    /// save what it has before it returns, or the partial turn is lost.
    ///
    /// The two channels are not parallel: `event_tx` carries every chunk for
    /// rendering, while `input_tx` gets a `StreamingStarted`/`ReasoningStarted`
    /// only when the phase actually switches. A chunk is not a control-flow
    /// event, and sending one per token would persist a state write per token.
    pub(super) fn spawn_llm_task(
        self: &Arc<Self>,
        session_id: &str,
        input_tx: mpsc::Sender<AgentInput>,
        cancel_token: tokio_util::sync::CancellationToken,
        controls: LlmTaskControls,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let LlmTaskControls {
            model_silence_timeout,
            attempts,
            requirements,
            token_ceiling,
            source_usage,
        } = controls;
        let this = Arc::clone(self);
        let session_id = session_id.to_string();
        self.spawn_actor_task(async move {
            let outcome: Result<()> = async {
                let provider = this
                    .provider_for(this.spec().provider_id())
                    .ok_or_else(|| {
                        AgentError::Configuration(format!(
                            "unknown provider: {}",
                            this.spec().provider_id()
                        ))
                    })?;
                let spec = this.spec();
                let plan = this.execution_context.plan_handle().for_prompt();
                let mode = this.compaction_mode();
                let RequestFrame {
                    schemas,
                    system_message,
                    system_bytes,
                    schema_bytes,
                    plan_bytes,
                    overhead_bytes,
                    bound,
                } = this.request_frame(spec.as_ref(), plan.as_deref(), mode)?;
                let (context_tokens, max_output_tokens) = spec.automatic_budget_inputs();
                let context_window_tokens = Some(context_tokens);
                let mut automatic_sizing = None;
                let mut advertised_output_tokens = None;
                let budget_source;
                let budget = match bound {
                    HistoryBound::Explicit(bytes) => {
                        budget_source = ContextBudgetSource::Explicit;
                        Some(bytes)
                    }
                    HistoryBound::Automatic(sizing) => {
                        advertised_output_tokens = max_output_tokens;
                        automatic_sizing = Some(sizing);
                        budget_source = ContextBudgetSource::Automatic;
                        Some(sizing.history_budget_bytes)
                    }
                    HistoryBound::Unbounded => {
                        advertised_output_tokens = max_output_tokens;
                        budget_source = ContextBudgetSource::Unbounded;
                        None
                    }
                };

                // Summarize before assembling, so the trim below has nothing
                // left to do in the ordinary case. Cancellation during the
                // summarization ends the turn here and issues no further
                // request: the user asked to stop, and falling through to the
                // trim path would answer Esc with more model work.
                let compaction = this
                    .attempt_compaction(
                        &session_id,
                        budget,
                        model_silence_timeout,
                        token_ceiling.as_ref(),
                        source_usage.as_ref(),
                        &cancel_token,
                    )
                    .await?;
                let (history, history_snapshot) = match compaction {
                    CompactionAttempt::Cancelled => {
                        input_tx.send(AgentInput::LlmCancelled).await?;
                        return Ok::<(), AgentError>(());
                    }
                    CompactionAttempt::BudgetExhausted => return Ok::<(), AgentError>(()),
                    CompactionAttempt::Prepared {
                        messages,
                        failure,
                        history_snapshot,
                    } => {
                        if let Some(failure) = failure {
                            this.pending_compaction_failure
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .replace(failure);
                        }
                        (messages, history_snapshot)
                    }
                };
                let active_pressure_bytes = history
                    .iter()
                    .map(message_bytes)
                    .sum::<usize>()
                    .saturating_add(overhead_bytes);
                let context_limit_tokens = automatic_sizing
                    .map(|sizing| sizing.context_limit_tokens)
                    .or_else(|| {
                        budget.and_then(|history_budget| {
                            explicit_context_limit_tokens(history_budget, overhead_bytes)
                        })
                    })
                    .or(context_window_tokens);
                let output_reserve_tokens =
                    automatic_sizing.map(|sizing| sizing.output_reserve_tokens);
                let safety_tokens = automatic_sizing.map(|sizing| sizing.safety_tokens);
                let overhead_tokens = automatic_sizing
                    .map(|sizing| sizing.overhead_tokens as u64)
                    .or_else(|| Some(overhead_bytes.div_ceil(BYTES_PER_TOKEN) as u64));
                let active_pressure_budget_bytes = budget.map(|history_budget| {
                    history_budget.saturating_add(overhead_bytes) as u64
                });
                let abandoned = this
                    .compaction_retry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .abandoned();
                let effective_mode = if abandoned && mode.summarizes() {
                    CompactionMode::Trim
                } else {
                    mode
                };
                let compaction_threshold = budget
                    .filter(|_| effective_mode.summarizes())
                    .map(compaction_threshold_bytes)
                    .map(|threshold| threshold as u64);
                this.emit(AgentEvent::ContextSnapshot(ContextSnapshot {
                    context_window_tokens,
                    advertised_output_tokens,
                    output_reserve_tokens,
                    safety_tokens,
                    context_limit_tokens,
                    system_prompt_bytes: Some(system_bytes as u64),
                    tool_schema_bytes: Some(schema_bytes as u64),
                    plan_bytes: Some(plan_bytes as u64),
                    overhead_bytes: Some(overhead_bytes as u64),
                    overhead_tokens,
                    history_budget_bytes: budget.map(|bytes| bytes as u64),
                    active_pressure_budget_bytes,
                    compaction_threshold_bytes: compaction_threshold,
                    budget_source,
                    active_pressure_bytes: active_pressure_bytes as u64,
                    archived_history_bytes: history_snapshot.durable_history_bytes as u64,
                    compaction_mode: mode,
                    summarization_abandoned: abandoned,
                    active_checkpoint_id: history_snapshot.active_checkpoint_id,
                    checkpoint_covers_through_id: history_snapshot.checkpoint_covers_through_id,
                    active_summary_covered_entries: history_snapshot
                        .active_summary_covered_entries,
                    bytes_per_token: BYTES_PER_TOKEN as u32,
                }))
                .await?;

                // Summarization keeps the exact budget; only the trim holds
                // back the plan's reserved step.
                let budget = automatic_sizing
                    .map(|sizing| sizing.trim_budget_bytes)
                    .or(budget);
                let assembler = ContextAssembler {
                    system_message: &system_message,
                    budget,
                    plan,
                };
                let prepared = if history_snapshot.protected_prefix_len == 0 {
                    assembler.assemble(history)
                } else {
                    assembler.assemble_with_protected_prefix(
                        history,
                        history_snapshot.protected_prefix_len,
                    )
                };
                let assembled_request_bytes = prepared
                    .messages
                    .iter()
                    .map(message_bytes)
                    .sum::<usize>()
                    .saturating_add(schema_bytes);
                // The elided calls are no longer in the conversation, so
                // whatever they established has to stop being answered for —
                // otherwise a stub says "re-run the call" and the re-run
                // answers from state the model can no longer see. Which calls
                // that matters for is a tools-layer question; the runner only
                // ever hands over an id.
                for call_id in &prepared.invalidated_calls {
                    this.forget_call(call_id);
                }
                // A failed summarization and the trimming that replaced it are
                // one event for the user: "compaction failed" without "and
                // this is what you lost" is half the report. Taken here, after
                // the trim has run, because the counts are the trim's.
                let pending_failure = this
                    .pending_compaction_failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(reason) = pending_failure {
                    this.event_tx
                        .send(AgentEvent::ContextCompactionFailed {
                            reason,
                            elided: prepared.elided,
                            dropped: prepared.dropped,
                        })
                        .await?;
                } else if let Some(budget) = budget
                    && prepared.touched()
                        > this.trim_reported.swap(prepared.touched(), Ordering::Relaxed)
                {
                    // Announce trimming: a silent trim looks like the model
                    // re-reading files for no reason.
                    this.event_tx
                        .send(AgentEvent::Progress(prepared.notice(budget)))
                        .await?;
                }
                let history = prepared.messages;
                let retry = this.retry;
                let mut output = LlmOutput::new(&this, &input_tx);
                let mut attempt: u32 = 0;
                loop {
                    attempt += 1;
                    attempts.store(attempt, Ordering::Relaxed);
                    let mut assistant_text = String::new();
                    let mut reasoning_text = String::new();
                    let mut calls = Vec::new();
                    let mut tool_call_drafts: HashMap<u32, (String, Instant)> = HashMap::new();
                    let mut phase = LlmPhase::Connecting;
                    // Every way this attempt can fail with a provider error
                    // leaves through here, so whether to retry is decided in
                    // one place. Everything else (cancellation, a stalled
                    // stream, a persistence error, success) still returns.
                    let failure: ProviderError = 'run: {
                        let established = tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => {
                                output.input(AgentInput::LlmCancelled).await?;
                                return Ok::<(), AgentError>(());
                            }
                            result = tokio::time::timeout(model_silence_timeout, async {
                                let admission = this.one_run.as_ref().map(|mode| {
                                    mode.try_admit(|| {
                                        if token_ceiling
                                            .as_ref()
                                            .is_some_and(SharedTokenCeiling::is_exhausted)
                                        {
                                            ModelRequestStart::TokenCeilingExhausted
                                        } else {
                                            record_source_model_request(source_usage.as_ref());
                                            this.publish_one_run_source_usage();
                                            ModelRequestStart::Started(provider.stream(
                                                &history,
                                                &schemas,
                                                this.request_options(&session_id),
                                            ))
                                        }
                                    })
                                });
                                let start = match admission {
                                    Some(None) => ModelRequestStart::AdmissionClosed,
                                    Some(Some(start)) => start,
                                    None => {
                                        record_source_model_request(source_usage.as_ref());
                                        ModelRequestStart::Started(provider.stream(
                                            &history,
                                            &schemas,
                                            this.request_options(&session_id),
                                        ))
                                    }
                                };
                                match start {
                                    ModelRequestStart::Started(request) => match request.await {
                                        Ok(stream) => ModelRequestStart::Started(stream),
                                        Err(error) => ModelRequestStart::Failed(error),
                                    },
                                    ModelRequestStart::Failed(error) => {
                                        ModelRequestStart::Failed(error)
                                    }
                                    ModelRequestStart::AdmissionClosed => {
                                        ModelRequestStart::AdmissionClosed
                                    }
                                    ModelRequestStart::TokenCeilingExhausted => {
                                        ModelRequestStart::TokenCeilingExhausted
                                    }
                                }
                            }) => match result {
                                Ok(ModelRequestStart::Started(stream)) => Ok(stream),
                                Ok(ModelRequestStart::Failed(error)) => Err(error),
                                Ok(ModelRequestStart::AdmissionClosed) => {
                                    output.input(AgentInput::LlmCancelled).await?;
                                    return Ok::<(), AgentError>(());
                                }
                                Ok(ModelRequestStart::TokenCeilingExhausted) => {
                                    if let Some(mode) = &this.one_run {
                                        this.finish_one_run_with_usage(
                                            ChildTerminalCause::BudgetExhausted(
                                                BudgetKind::TotalTokens,
                                            ),
                                            mode.source_usage_snapshot(),
                                            None,
                                        );
                                    }
                                    output.input(AgentInput::LlmCancelled).await?;
                                    return Ok::<(), AgentError>(());
                                }
                                Err(_) => Err(ProviderError::TimedOut {
                                    provider: provider.name().to_string(),
                                    phase: ProviderTimeoutPhase::InitialResponse,
                                    timeout: model_silence_timeout,
                                }),
                            },
                        };
                        let mut stream = match established {
                            Ok(stream) => stream,
                            Err(error) => break 'run error,
                        };

                        loop {
                            tokio::select! {
                                biased;
                                _ = cancel_token.cancelled() => {
                                    save_assistant_turn(
                                        this.history_store.as_ref(),
                                        &session_id,
                                        assistant_text,
                                        reasoning_text,
                                        Vec::new(),
                                    )
                                    .await?;
                                    output.input(AgentInput::LlmCancelled).await?;
                                    return Ok::<(), AgentError>(());
                                }
                                next = tokio::time::timeout(model_silence_timeout, stream.next()) => {
                                    let event = match next {
                                        Ok(event) => event,
                                        Err(_) => {
                                            save_assistant_turn(
                                                this.history_store.as_ref(),
                                                &session_id,
                                                assistant_text,
                                                reasoning_text,
                                                Vec::new(),
                                            )
                                            .await?;
                                            return Err(this.provider_error(ProviderError::TimedOut {
                                                provider: provider.name().to_string(),
                                                phase: ProviderTimeoutPhase::StreamInactivity,
                                                timeout: model_silence_timeout,
                                            }));
                                        }
                                    };
                                    let Some(event) = event else {
                                        tracing::info!(
                                            session_id,
                                            assembled_request_bytes,
                                            prompt_tokens = Option::<u64>::None,
                                            output_tokens = Option::<u64>::None,
                                            "context request usage observation"
                                        );
                                        if let Err(error) = this.validate_model_tool_calls(&calls) {
                                            save_assistant_turn(
                                                this.history_store.as_ref(),
                                                &session_id,
                                                assistant_text,
                                                reasoning_text,
                                                Vec::new(),
                                            )
                                            .await?;
                                            return Err(error);
                                        }
                                        if !this.plan_requirements(&calls, &requirements, &cancel_token).await {
                                            save_assistant_turn(
                                                this.history_store.as_ref(),
                                                &session_id,
                                                assistant_text,
                                                reasoning_text,
                                                Vec::new(),
                                            )
                                            .await?;
                                            output.input(AgentInput::LlmCancelled).await?;
                                            return Ok(());
                                        }
                                        let produced_text = !assistant_text.is_empty();
                                        let response = assistant_text.clone();
                                        let issuing_message_id = save_assistant_turn(
                                            this.history_store.as_ref(),
                                            &session_id,
                                            assistant_text,
                                            reasoning_text,
                                            calls.clone(),
                                        ).await?;
                                        tokio::select! {
                                            biased;
                                            _ = cancel_token.cancelled() => {}
                                            result = this.emit(AgentEvent::RequestUsageUnreported) => result?,
                                        }
                                        output.input(AgentInput::LlmCompleted {
                                            calls,
                                            issuing_message_id,
                                            response,
                                            stop_reason: None,
                                            produced_text,
                                            usage: None,
                                        })
                                        .await?;
                                        return Ok(());
                                    };
                                    let event = match event {
                                        Ok(event) => event,
                                        Err(error) => break 'run error,
                                    };
                                    match event {
                                        StreamEvent::TextChunk(chunk) => {
                                            if phase != LlmPhase::Streaming {
                                                output.input(AgentInput::StreamingStarted).await?;
                                                phase = LlmPhase::Streaming;
                                            }
                                            assistant_text.push_str(&chunk);
                                            if let Some(mode) = &this.one_run {
                                                mode.update_assistant_text(&chunk);
                                            }
                                            output.emit(AgentEvent::TextChunk(chunk)).await?;
                                        }
                                        StreamEvent::ReasoningChunk(chunk) => {
                                            if phase != LlmPhase::Reasoning {
                                                output.input(AgentInput::ReasoningStarted).await?;
                                                phase = LlmPhase::Reasoning;
                                            }
                                            reasoning_text.push_str(&chunk);
                                            output.emit(AgentEvent::ReasoningChunk(chunk)).await?;
                                        }
                                        StreamEvent::ToolCallDraft(draft) => {
                                            let now = Instant::now();
                                            let should_emit = tool_call_drafts
                                                .get(&draft.index)
                                                .is_none_or(|(previous_name, emitted_at)| {
                                                    previous_name != &draft.name
                                                        || now.saturating_duration_since(*emitted_at)
                                                            >= TOOL_CALL_DRAFT_HEARTBEAT
                                                });
                                            if should_emit {
                                                output.emit(AgentEvent::ToolCallPreparing {
                                                    name: draft.name.clone(),
                                                    args_bytes: draft.args_bytes,
                                                })
                                                .await?;
                                                tool_call_drafts.insert(draft.index, (draft.name, now));
                                            }
                                        }
                                        StreamEvent::ToolCalls(mut stream_calls) => {
                                            // Calls are attempt-local but already affect the next model turn.
                                            output.commit();
                                            calls.append(&mut stream_calls);
                                        }
                                        StreamEvent::Done { stop_reason, usage } => {
                                            record_source_response(
                                                source_usage.as_ref(),
                                                token_ceiling.as_ref(),
                                                usage.as_ref(),
                                            );
                                            this.publish_one_run_source_usage();
                                            tracing::info!(
                                                session_id,
                                                assembled_request_bytes,
                                                prompt_tokens = usage.as_ref().map(|usage| usage.input_tokens),
                                                output_tokens = usage.as_ref().map(|usage| usage.output_tokens),
                                                "context request usage observation"
                                            );
                                            let usage_event = this.emit(match &usage {
                                                Some(usage) => AgentEvent::StreamUsage {
                                                    input_tokens: usage.input_tokens,
                                                    output_tokens: usage.output_tokens,
                                                    cached_input_tokens: usage.cached_input_tokens,
                                                    cache_write_tokens: usage.cache_write_tokens,
                                                },
                                                None => AgentEvent::RequestUsageUnreported,
                                            });
                                            tokio::select! {
                                                biased;
                                                _ = cancel_token.cancelled() => {
                                                    save_assistant_turn(
                                                        this.history_store.as_ref(),
                                                        &session_id,
                                                        assistant_text.clone(),
                                                        reasoning_text.clone(),
                                                        calls.clone(),
                                                    )
                                                    .await?;
                                                    input_tx.send(AgentInput::LlmCancelled).await?;
                                                    return Ok::<(), AgentError>(());
                                                }
                                                result = usage_event => result?,
                                            }
                                            if let Err(error) = this.validate_model_tool_calls(&calls) {
                                                save_assistant_turn(
                                                    this.history_store.as_ref(),
                                                    &session_id,
                                                    assistant_text,
                                                    reasoning_text,
                                                    Vec::new(),
                                                )
                                                .await?;
                                                return Err(error);
                                            }
                                            if !this.plan_requirements(&calls, &requirements, &cancel_token).await {
                                                save_assistant_turn(
                                                    this.history_store.as_ref(),
                                                    &session_id,
                                                    assistant_text,
                                                    reasoning_text,
                                                    Vec::new(),
                                                )
                                                .await?;
                                                output.input(AgentInput::LlmCancelled).await?;
                                                return Ok(());
                                            }
                                            let produced_text = !assistant_text.is_empty();
                                            let response = assistant_text.clone();
                                            let issuing_message_id = save_assistant_turn(
                                                this.history_store.as_ref(),
                                                &session_id,
                                                assistant_text,
                                                reasoning_text,
                                                calls.clone(),
                                            ).await?;
                                            output.input(AgentInput::LlmCompleted {
                                                calls,
                                                issuing_message_id,
                                                response,
                                                stop_reason: Some(stop_reason),
                                                produced_text,
                                                usage,
                                            })
                                            .await?;
                                            return Ok(());
                                        }
                                        StreamEvent::Error(error) => break 'run error,
                                    }
                                }
                            }
                        }
                    };

                    // A retry is invisible only while nothing of the response
                    // has left this task: text, a phase change, a tool-call
                    // draft or an accumulated call would all be duplicated by
                    // a second request. `committed` is the type's fact, not an
                    // inference from `assistant_text`, which is empty while a
                    // tool call is being drafted.
                    let delay = (!output.committed()
                        && failure.is_retryable()
                        && attempt < retry.max_attempts())
                    .then(|| retry.backoff(attempt, rand::random_range(0.0..=1.0)));
                    let Some(delay) = delay else {
                        save_assistant_turn(
                            this.history_store.as_ref(),
                            &session_id,
                            assistant_text,
                            reasoning_text,
                            Vec::new(),
                        )
                        .await?;
                        return Err(this.provider_error(failure));
                    };

                    let (provider_name, model) = this.request_identity();
                    let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                    if crate::providers::payload_logging_enabled() {
                        tracing::warn!(
                            session_id = %session_id,
                            provider = %provider_name,
                            model = %model,
                            attempt,
                            max_attempts = retry.max_attempts(),
                            delay_ms,
                            kind = %failure.kind(),
                            safe_detail = %failure.safe_detail(),
                            detail = %failure,
                            "model request failed; retrying"
                        );
                    } else {
                        tracing::warn!(
                            session_id = %session_id,
                            provider = %provider_name,
                            model = %model,
                            attempt,
                            max_attempts = retry.max_attempts(),
                            delay_ms,
                            kind = %failure.kind(),
                            safe_detail = %failure.safe_detail(),
                            "model request failed; retrying"
                        );
                    }
                    output
                        .progress(format!(
                            "model request failed: {failure}. Retrying in {:.1}s (attempt {} of {})",
                            delay.as_secs_f64(),
                            attempt + 1,
                            retry.max_attempts()
                        ))
                        .await?;
                    // Cancellable: the user must not wait out a backoff to stop.
                    tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => {
                            output.input(AgentInput::LlmCancelled).await?;
                            return Ok(());
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
            .await;

            if let Err(error) = outcome
                && let Err(send_error) = input_tx.send(AgentInput::LlmFailed(error)).await
            {
                tracing::debug!(%send_error, "LLM task could not report its failure");
            }
            Ok::<(), AgentError>(())
        })
    }

    /// Looks up what each of `calls` needs, for the actor to decide on. Returns
    /// `false` as soon as the turn is cancelled, without waiting for a file
    /// system.
    ///
    /// Only where a tool looks up paths for this. Elsewhere the actor asks the
    /// tools itself, which takes no input or output.
    async fn plan_requirements(
        &self,
        calls: &[ToolCall],
        requirements: &PlannedRequirements,
        cancel: &CancellationToken,
    ) -> bool {
        match self.execution_context.external_access() {
            ExternalAccessMode::RejectOutsideConfiguredRoots => return true,
            ExternalAccessMode::ScopedApprovalInteractive => {}
        }
        for call in calls {
            let requirement = tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                requirement = self.tools.look_up_requirement(call, &self.execution_context) => {
                    requirement
                }
            };
            requirements.record(call.id.clone(), requirement);
        }
        true
    }

    fn provider_error(&self, error: ProviderError) -> AgentError {
        if self.compaction_mode() == CompactionMode::Off
            && !matches!(&error, ProviderError::TimedOut { .. })
        {
            AgentError::ProviderWithRetainedHistory { error }
        } else {
            AgentError::from(error)
        }
    }

    /// Spawns a background task that executes a single tool call and reports
    /// the outcome back on the input channel.
    ///
    /// `run_loop` guarantees that only allowed tool calls reach this method
    /// (filtered via `may_call` before spawning). No permission check is
    /// performed here.
    ///
    /// A failed call is not a failed turn: the error is saved as the tool
    /// message the model will read, so it can correct itself on the next turn
    /// rather than the FSM faulting the session.
    ///
    /// The calls of one turn run concurrently. `run_loop` keeps each
    /// `JoinHandle` keyed by `call.id` so `CancelRequested` can abort them
    /// without waiting for a tool that may never return.
    pub(super) fn spawn_tool_task(
        self: &Arc<Self>,
        session_id: &str,
        call: ToolCall,
        occurrence: ToolCallOccurrence,
        operation_id: OperationId,
        grant: crate::tools::ExecutionGrant,
        input_tx: mpsc::Sender<AgentInput>,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let this = Arc::clone(self);
        let session_id = session_id.to_string();
        self.spawn_actor_task(async move {
            let id = call.id.clone();
            let name = call.name.clone();
            let failure_tx = input_tx.clone();
            let result: Result<()> = async {
                this.emit(AgentEvent::ToolStarted {
                    id: id.as_str().to_string(),
                    name: name.clone(),
                    args: call.args.raw().to_string(),
                })
                .await?;

                let offered = FilteredToolView::new(&this.tools, &this.spec().allowed_tools())
                    .exposed_names()
                    .map(str::to_string)
                    .collect();
                let result = this
                    .tools
                    .execute_invocation(
                        &call,
                        &this.execution_context,
                        grant,
                        crate::tools::ToolInvocation {
                            occurrence: Some(occurrence),
                            operation_id: Some(operation_id),
                            offered: Some(offered),
                        },
                    )
                    .await;
                let mut attachment = None;
                let (output, status, input) = match result {
                    Ok(output) => {
                        attachment = this.attachment_for(&id, output.files).await;
                        // Recorded before the content is unpacked below: the
                        // artifact ledger is keyed by call id, not by anything
                        // the runner derives from `call` itself, so a tool that
                        // never sets metadata costs nothing here.
                        if let Some(metadata) = &output.metadata {
                            this.execution_context.record_artifacts(
                                id.as_str(),
                                metadata.artifact_paths.iter().cloned(),
                            );
                        }
                        (
                            output.content.clone(),
                            ToolStatus::Ok,
                            AgentInput::ToolCompleted {
                                id: id.clone(),
                                result: output.content,
                            },
                        )
                    }
                    Err(error) => {
                        if let Some(path) = error.artifact_path() {
                            this.execution_context.record_artifact(id.as_str(), path);
                        }
                        let error = error.to_string();
                        (
                            error.clone(),
                            ToolStatus::Err,
                            AgentInput::ToolFailed {
                                id: id.clone(),
                                error,
                            },
                        )
                    }
                };
                let message = Message {
                    role: Role::Tool,
                    content: output.clone(),
                    tool_call_id: Some(id.as_str().to_string()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(status.into()),
                };
                let text = attachment.as_ref().and_then(|a| a.text.as_deref());
                match text {
                    Some(text) => {
                        this.history_store
                            .save_attached_result(&session_id, message, &id, text)
                            .await
                    }
                    None => this.history_store.save_message(&session_id, message).await,
                }
                .map_err(|error| {
                    AgentError::Failure(format!(
                        "tool result for {} could not be persisted: {error}",
                        id.as_str()
                    ))
                })?;
                if let Some(attachment) = attachment {
                    attachment.claim.commit();
                }
                this.emit(AgentEvent::ToolResult {
                    id: id.as_str().to_string(),
                    name,
                    output: output.clone(),
                    status,
                })
                .await?;
                input_tx.send(input).await?;
                Ok::<(), AgentError>(())
            }
            .await;
            if let Err(error) = result {
                // Reported rather than dropped: nothing else observes this
                // task, so a silent return leaves the actor waiting in
                // `ExecutingTools` for a completion that will never come.
                failure_tx
                    .send(AgentInput::ToolTaskFailed {
                        id,
                        error: error.to_string(),
                    })
                    .await?;
            }
            Ok::<(), AgentError>(())
        })
    }

    /// Nested instructions for the files a successful call touched. A failure
    /// here costs the attachment, never the call.
    async fn attachment_for(&self, id: &ToolCallId, files: Vec<TouchedFile>) -> Option<Attachment> {
        if files.is_empty() || self.prompt_snapshot.nested_instructions.is_empty() {
            return None;
        }
        let snapshot = Arc::clone(&self.prompt_snapshot);
        let deliveries = self.instruction_deliveries.clone();
        let call_id = id.as_str().to_string();
        tokio::task::spawn_blocking(move || {
            snapshot
                .nested_instructions
                .attach(&files, &call_id, &deliveries)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, tool_call_id = %id.as_str(), "could not attach nested instructions");
            None
        })
    }
}
/// Everything the LLM task lets out of itself.
///
/// Whether a failed request may be retried depends on whether any of its
/// response has already been used, and "anything has left the task" is a fact
/// about the sends, not something to re-derive from the accumulators. Routing
/// every event and input through here means a new send site cannot forget to
/// record it. A model request that fails while this is still uncommitted has
/// had no effect, and repeating it duplicates nothing.
struct LlmOutput<'a> {
    runner: &'a AgentRunner,
    input_tx: &'a mpsc::Sender<AgentInput>,
    committed: bool,
}

impl<'a> LlmOutput<'a> {
    fn new(runner: &'a AgentRunner, input_tx: &'a mpsc::Sender<AgentInput>) -> Self {
        Self {
            runner,
            input_tx,
            committed: false,
        }
    }

    fn committed(&self) -> bool {
        self.committed
    }

    /// Record that the response now exists somewhere other than the request's
    /// own retry loop, for a case with no send to hang the flag on.
    fn commit(&mut self) {
        self.committed = true;
    }

    /// Send an event to the frontend. Marked committed before the send, so a
    /// send that fails part-way still counts.
    async fn emit(&mut self, event: AgentEvent) -> Result<()> {
        self.committed = true;
        self.runner.emit(event).await
    }

    async fn input(&mut self, input: AgentInput) -> Result<()> {
        self.committed = true;
        self.input_tx.send(input).await?;
        Ok(())
    }

    /// A notice about the request itself, not about its response. Deliberately
    /// not a commit: a retry that announced itself and thereby forbade its own
    /// next attempt would be a retry that could never happen.
    async fn progress(&self, detail: String) -> Result<()> {
        self.runner.emit(AgentEvent::Progress(detail)).await
    }
}
async fn save_assistant_turn(
    history_store: &History,
    session_id: &str,
    content: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
) -> Result<Option<MessageId>> {
    if content.is_empty() && reasoning.is_empty() && tool_calls.is_empty() {
        return Ok(None);
    }
    history_store
        .append_message_identified(
            session_id,
            Message {
                role: Role::Assistant,
                content,
                tool_call_id: None,
                tool_calls,
                // Empty is `None`, not `Some("")`: a provider that sees the
                // field at all may treat it as a thinking turn.
                reasoning: (!reasoning.is_empty()).then_some(reasoning),
                tool_status: None,
            },
        )
        .await
        .map(Some)
        .map_err(AgentError::from)
}

pub(super) struct LlmTaskControls {
    pub(super) model_silence_timeout: Duration,
    pub(super) attempts: Arc<AtomicU32>,
    pub(super) requirements: PlannedRequirements,
    pub(super) token_ceiling: Option<SharedTokenCeiling>,
    pub(super) source_usage: Arc<Mutex<crate::agent::BudgetUsage>>,
}

pub(super) enum ModelRequestStart<T> {
    Started(T),
    Failed(ProviderError),
    AdmissionClosed,
    TokenCeilingExhausted,
}

impl AgentRunner {
    fn spawn_actor_task<F, T>(&self, task: F) -> tokio::task::JoinHandle<T>
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        match &self.one_run {
            Some(mode) => mode.producers.spawn(task),
            None => tokio::spawn(task),
        }
    }
}
