use std::collections::HashMap;
use std::mem::discriminant;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::SystemTime;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::AgentRunner;
use super::grants::resolve_grant;
use super::selection::AgentSelection;
use super::subagent::ChildrenWaitAction;
use super::subagent::PendingFinalAnswer;
use super::tasks::LlmTaskControls;
use super::turn::preempts_budget;
use super::turn::record_source_tool_calls;
use super::turn::{LlmTask, TurnState, Wake, unresolved_calls};
use crate::agent::budget::SharedTokenCeiling;
use crate::agent::budget::{BudgetKind, PromptTurnBudgetTracker};
use crate::agent::child::ChildTerminalCause;
use crate::agent::child::OperationActivityHandle;
use crate::agent::fsm::transition;
use crate::agent::protocol::AgentPhase;
use crate::agent::protocol::CompactionBudgetDecision;
use crate::agent::protocol::SubagentSteerAck;
use crate::agent::protocol::{
    AgentEvent, AgentInput, AgentState, ApprovalCall, ApprovalDecision, LlmPhase, SteerRejection,
    ToolBatchCall, ToolStatus, WORKSPACE_GRANT_TTL,
};
use crate::agent::{AgentError, Result};
use crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE;
use crate::history::MessageId;
use crate::history::ToolCallOccurrence;
use crate::history::{InterruptionCause, Message, Role};
use crate::identity::OperationId;
use crate::providers::{StopReason, ToolCall, ToolCallId};
use crate::store::HistoryStore as _;
use crate::tools::background::MAX_NOTICE_BATCH as MAX_BACKGROUND_NOTICE_BATCH;
use crate::tools::{BackgroundCommandManager, GrantResolution, GrantScope, PermissionRule};
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Mutex;
pub(super) enum ControlDisposition {
    Handled,
    Shutdown,
    Protocol(AgentInput),
}

/// Root-only admission guard: dropping the actor future (including early error
/// returns and task abort) closes background admission and starts termination.
struct RootBackgroundGuard(Option<BackgroundCommandManager>);

impl Drop for RootBackgroundGuard {
    fn drop(&mut self) {
        if let Some(manager) = self.0.take() {
            manager.close_admission();
        }
    }
}

struct TransitionPlan {
    next: AgentState,
    approval_reasons: HashMap<ToolCallId, GrantResolution>,
    starting_llm: bool,
    steer_boundary: bool,
    budget_stop: Option<(BudgetKind, Vec<ToolCallId>)>,
}

impl AgentRunner {
    /// The core actor event loop. Long-lived: spawned once at startup and
    /// driven entirely by `input_rx`. Processes `AgentInput`s, computes pure
    /// state transitions via `transition`, persists each transition (D2), and
    /// spawns background `tokio::task`s for LLM streaming and tool execution.
    ///
    /// `allowed_tools` is enforced here rather than inside `spawn_tool_task`,
    /// and the whole batch is rejected if any one call is disallowed: the agent
    /// never enters `ExecutingTools` holding a call it may not run, so there is
    /// no partially-permitted turn to reason about.
    ///
    /// Takes `self: Arc<Self>` so it can clone the `Arc` into each spawned
    /// background task.
    ///
    /// A stale active state has no live task behind it after process restart.
    /// Reconcile it before receiving input so a prompt cannot be dropped into
    /// an `Awaiting*` state that will never advance. `History::resume` normally
    /// does this earlier for transcript restoration; this second idempotent
    /// guard protects hosts that start a runner directly.
    #[tracing::instrument(skip(self, input_rx), fields(session_id = %session_id))]
    pub async fn run_loop(
        self: Arc<Self>,
        session_id: &str,
        mut input_rx: mpsc::Receiver<AgentInput>,
    ) -> Result<()> {
        let _background_guard = RootBackgroundGuard(if self.one_run.is_none() {
            Some(self.execution_context.background_commands().clone())
        } else {
            None
        });
        tracing::info!(
            "--- BOOTING THE AGENT ACTOR LOOP ({}) ---",
            self.spec().name()
        );
        self.validate_configuration()?;
        self.bind_root_session(session_id)?;
        // Before the first prompt can be accepted, so a call in the opening
        // turn is measured against grants the user already gave.
        if self.one_run.is_none() {
            self.load_workspace_grants().await;
        }

        // The live FSM state, bootstrapped from the store.
        let persisted_state = self.history_store.get_state(session_id).await?;
        let state = match persisted_state {
            state @ (AgentState::AwaitingLlm { .. }
            | AgentState::AwaitingApproval { .. }
            | AgentState::ExecutingTools { .. }
            | AgentState::AwaitingChildren) => {
                if self.one_run.is_some() {
                    return Err(AgentError::Failure(
                        "new child session already contains an active prompt turn".to_string(),
                    ));
                }
                let unresolved = unresolved_calls(&state);
                self.finalize_interrupted_prompt_turn(
                    session_id,
                    &unresolved,
                    InterruptionCause::ProcessEnded,
                    false,
                )
                .await?;
                AgentState::Idle
            }
            state => state,
        };
        let mut turn = TurnState::new(state);

        if let Some(mode) = &self.one_run {
            turn.source_usage = Arc::clone(&mode.source_usage);
            let Some(seed) = mode.take_seed() else {
                if mode.is_closed() {
                    mode.terminal_proposal(
                        ChildTerminalCause::Cancelled,
                        mode.source_usage_snapshot(),
                        None,
                    );
                    return Ok(());
                }
                return Err(AgentError::Failure(
                    "child seed prompt was already consumed".to_string(),
                ));
            };
            mode.activity
                .transition(crate::agent::child::ChildActivityState::Working);
            self.process_protocol(
                session_id,
                &mut turn,
                AgentState::Idle,
                AgentInput::Prompt(seed),
            )
            .await?;
        }

        loop {
            if self
                .one_run
                .as_ref()
                .is_some_and(|mode| mode.has_terminal_proposal())
            {
                break;
            }
            let state = turn.snapshot();
            let input = match turn.next_wake(&mut input_rx).await {
                Wake::ChannelClosed if turn.operation_id.is_some() => {
                    let error = AgentError::InputChannelClosed;
                    self.unwind_infrastructure_failure(&mut turn, &error).await;
                    return Err(error);
                }
                Wake::ChannelClosed => break,
                Wake::Deadline => None,
                Wake::Input(input) => Some(*input),
                Wake::ChildrenChanged {
                    operation,
                    revision,
                } => Some(AgentInput::SubagentActivityChanged {
                    operation,
                    revision,
                }),
                Wake::ChildrenWatchClosed { operation } => {
                    turn.operation_children_changed = None;
                    Some(AgentInput::SubagentActivityChanged {
                        operation,
                        revision: 0,
                    })
                }
                Wake::NoticeRetry { operation } => Some(AgentInput::SubagentActivityChanged {
                    operation,
                    revision: u64::MAX,
                }),
            };

            let Some(input) = input else {
                if let Err(error) = self
                    .expire_budget(
                        session_id,
                        &mut turn,
                        &state,
                        &mut input_rx,
                        BudgetKind::ActiveTime,
                    )
                    .await
                {
                    self.unwind_infrastructure_failure(&mut turn, &error).await;
                    return Err(error);
                }
                continue;
            };
            let disposition = self
                .handle_control(session_id, &mut turn, &state, input, &mut input_rx)
                .await;
            let disposition = match disposition {
                Ok(disposition) => disposition,
                Err(error) => {
                    self.unwind_infrastructure_failure(&mut turn, &error).await;
                    return Err(error);
                }
            };
            let input = match disposition {
                ControlDisposition::Shutdown => break,
                ControlDisposition::Handled => continue,
                ControlDisposition::Protocol(input) => input,
            };

            if let Err(error) = self
                .process_protocol(session_id, &mut turn, state, input)
                .await
            {
                self.unwind_infrastructure_failure(&mut turn, &error).await;
                return Err(error);
            }
        }

        turn.abort_all();
        if self.one_run.is_none() {
            let _ = self
                .execution_context
                .background_commands()
                .drain_within(std::time::Duration::from_secs(5))
                .await;
        }
        tracing::info!("--- AGENT ACTOR LOOP SHUT DOWN ---");
        Ok(())
    }

    async fn deliver_background_command_notices(&self, session_id: &str) {
        if self.one_run.is_some() {
            return;
        }
        let manager = self.execution_context.background_commands();
        let batch = manager.prepare_notice_batch(MAX_BACKGROUND_NOTICE_BATCH);
        if batch.is_empty() {
            return;
        }
        let ids: Vec<_> = batch
            .iter()
            .map(|(id, seq, _)| (id.clone(), *seq))
            .collect();
        let messages: Vec<Message> = batch.into_iter().map(|(_, _, message)| message).collect();
        match self
            .history_store
            .save_messages(session_id, &messages)
            .await
        {
            Ok(()) => manager.complete_notice_batch(&ids, true),
            Err(error) => {
                manager.complete_notice_batch(&ids, false);
                tracing::warn!(
                    %error,
                    count = ids.len(),
                    "failed to persist background command notices; will retry at a later boundary"
                );
            }
        }
    }

    async fn process_protocol(
        self: &Arc<Self>,
        session_id: &str,
        turn: &mut TurnState,
        state: AgentState,
        mut input: AgentInput,
    ) -> Result<()> {
        let previous = state.clone();
        // Ahead of the transition, because accepting the prompt persists a new
        // state over the `ExecutingTools` the outstanding records depend on.
        if matches!(
            input,
            AgentInput::Prompt(_) | AgentInput::ContinueSubagent { .. }
        ) && turn.has_unreconciled()
            && let Err(error) = self.settle_unreconciled(session_id, turn).await
        {
            if let AgentInput::ContinueSubagent { ack, .. } = &mut input
                && let Some(ack) = ack.take()
                && ack
                    .send(Err(AgentError::Failure(format!(
                        "cannot continue a subagent while previous tool calls remain unreconciled: {error}"
                    ))))
                    .is_err()
            {
                tracing::debug!("continuation admission receiver ended before rejection");
            }
            self.emit(AgentEvent::Error(format!(
                "cannot start a new prompt turn: the previous turn left tool calls \
                 unanswered and they still cannot be closed ({error}). Restarting \
                 pluto will reconcile them."
            )))
            .await?;
            return Ok(());
        }
        let prompt_text = match &input {
            AgentInput::Prompt(text) => Some(text.as_str()),
            AgentInput::ContinueSubagent { request, .. } => Some(request.prompt()),
            _ => None,
        };
        if let Some(text) = prompt_text
            && matches!(state, AgentState::Idle | AgentState::Faulted(_))
        {
            turn.reset_operation_children_state();
            // A prompt in Idle (or recovering in Faulted) starts a fresh
            // turn. Recorded through the same `record_prompt` path a
            // frontend without a live loop uses, so every accepted prompt
            // is persisted exactly once.
            // The budget is per-prompt-turn, not per-session: a fresh
            // tracker is built here, at the single point where a *new,
            // accepted* prompt turn begins. Deliberately not on every
            // transition into `Faulted` — only on an accepted prompt that
            // follows one. A fault that reset the budget for free, with no
            // real prompt behind it, would let a looping failure defeat
            // the limit permanently.
            //
            // The agent's budget is snapshotted now and used for the whole
            // prompt turn; a switch requested mid-prompt turn stays queued
            // until the terminal boundary.
            let budget = PromptTurnBudgetTracker::new(self.spec().prompt_turn_budget());
            let one_run = self.one_run.as_ref();
            let operation_id = match one_run {
                Some(mode) => mode.actor_operation,
                None => OperationId::generate()?,
            };
            let token_ceiling = one_run
                .and_then(|mode| mode.token_ceiling.clone())
                .or_else(|| {
                    budget
                        .budget()
                        .max_total_tokens
                        .map(SharedTokenCeiling::new)
                });
            turn.begin_prompt_turn(budget);
            turn.operation_id = Some(operation_id);
            turn.token_ceiling = token_ceiling.clone();
            turn.source_usage = one_run
                .map(|mode| Arc::clone(&mode.source_usage))
                .unwrap_or_else(|| Arc::new(Mutex::new(crate::agent::BudgetUsage::default())));
            turn.issuing_message_id = None;
            if one_run.is_none() {
                turn.completion_notice_boundary_remaining =
                    Some(usize::from(MAX_COMPLETION_NOTICE_PAGE_SIZE));
                self.deliver_pending_completion_notices(session_id, turn)
                    .await;
                self.deliver_background_command_notices(session_id).await;
            }
            self.record_prompt(session_id, text).await?;
            if one_run.is_none()
                && let Some(runtime) = self
                    .subagent_runtime
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            {
                let activity = runtime
                    .open_operation(
                        operation_id,
                        token_ceiling,
                        self.input_tx(),
                        self.event_tx.clone(),
                    )
                    .map_err(|error| AgentError::Failure(error.to_string()))?;
                activity.set_root_activity(crate::agent::subagent::RootActivityState::Working);
                turn.activity = Some(activity);
            }
        }

        if let (
            AgentState::AwaitingLlm { .. },
            AgentInput::LlmCompleted {
                calls,
                issuing_message_id,
                ..
            },
        ) = (&state, &input)
        {
            if !calls.is_empty() && issuing_message_id.is_none() {
                return Err(AgentError::Failure(
                    "tool calls completed without a persisted assistant message id".to_string(),
                ));
            }
            turn.issuing_message_id = *issuing_message_id;
        }

        if let AgentInput::LlmCompleted { calls, .. } = &input
            && let Some(call) = calls
                .iter()
                .find(|call| !self.spec().allowed_tools().is_allowed(&call.name))
        {
            let message = format!(
                "agent '{}' cannot use tool '{}'",
                self.spec().name(),
                call.name
            );
            input = AgentInput::LlmFailed(AgentError::Configuration(message));
        }

        let mut operation_wait_budget_stop = None;
        if let (AgentState::AwaitingChildren, AgentInput::SubagentActivityChanged { operation, .. }) =
            (&previous, &input)
            && turn.operation_id == Some(*operation)
        {
            match self
                .inspect_children_after_wake(session_id, turn, *operation)
                .await?
            {
                ChildrenWaitAction::Waiting { retry_at } => {
                    turn.completion_notice_retry_at = retry_at;
                }
                ChildrenWaitAction::Continue => {
                    input = AgentInput::ContinueAfterChildren {
                        operation: *operation,
                    };
                    turn.force_continuation_pending = false;
                    turn.pending_final_answer = None;
                }
                ChildrenWaitAction::Complete => {
                    input = AgentInput::CompleteAfterChildren {
                        operation: *operation,
                    };
                }
                ChildrenWaitAction::Stop(kind) => {
                    operation_wait_budget_stop = Some(kind);
                }
            }
        }
        if let AgentInput::ContinueAfterChildren { operation } = &input {
            if turn.operation_id != Some(*operation)
                || !matches!(previous, AgentState::AwaitingChildren)
            {
                return Ok(());
            }
            turn.force_continuation_pending = false;
            turn.pending_final_answer = None;
        }
        if let AgentInput::CompleteAfterChildren { operation } = &input
            && (turn.operation_id != Some(*operation)
                || !matches!(previous, AgentState::AwaitingChildren)
                || turn.pending_final_answer.is_none())
        {
            return Ok(());
        }

        // A summary request is reserved at the actor boundary, not by sending
        // a notice into this same queue. The worker cannot start the provider
        // call until it receives this explicit budget decision.
        let mut compaction_budget_stop = None;
        if let AgentInput::CompactionStarted {
            reserved_tokens,
            decision,
        } = &mut input
        {
            let active_time_exhausted = turn.active_time_exhausted();
            let shared_token_exhausted = turn
                .token_ceiling
                .as_ref()
                .is_some_and(SharedTokenCeiling::is_exhausted);
            let decision_result = if let Some(budget) = turn.tracker.as_mut() {
                if active_time_exhausted {
                    compaction_budget_stop = Some(BudgetKind::ActiveTime);
                    CompactionBudgetDecision::StopTurn(BudgetKind::ActiveTime)
                } else if shared_token_exhausted {
                    compaction_budget_stop = Some(BudgetKind::TotalTokens);
                    CompactionBudgetDecision::StopTurn(BudgetKind::TotalTokens)
                } else {
                    budget.reserve_auxiliary_request(*reserved_tokens).map_or(
                        CompactionBudgetDecision::Proceed,
                        CompactionBudgetDecision::Declined,
                    )
                }
            } else {
                compaction_budget_stop = Some(BudgetKind::ModelRequests);
                CompactionBudgetDecision::StopTurn(BudgetKind::ModelRequests)
            };
            if let Some(reply) = decision.take()
                && reply.send(decision_result).is_err()
            {
                tracing::debug!("summarization worker ended before its budget decision");
            }
        }

        let TransitionPlan {
            mut next,
            approval_reasons,
            starting_llm,
            steer_boundary,
            mut budget_stop,
        } = self.plan_transition(turn, &previous, &input).await?;

        if let Some(kind) = compaction_budget_stop {
            budget_stop = Some((kind, Vec::new()));
        }
        if budget_stop.is_none()
            && self.one_run.is_none()
            && matches!(previous, AgentState::AwaitingLlm { .. })
            && matches!(next, AgentState::Idle)
            && matches!(&input, AgentInput::LlmCompleted { calls, .. } if calls.is_empty())
            && let Some(operation) = turn.operation_id
        {
            let pending_answer = match &input {
                AgentInput::LlmCompleted {
                    response,
                    produced_text,
                    stop_reason,
                    ..
                } => Some(PendingFinalAnswer {
                    response: response.clone(),
                    produced_text: *produced_text,
                    stop_reason: *stop_reason,
                }),
                _ => None,
            };
            match self
                .inspect_children_after_final_answer(session_id, turn, operation)
                .await?
            {
                ChildrenWaitAction::Waiting { retry_at } => {
                    next = AgentState::AwaitingChildren;
                    turn.pending_final_answer = pending_answer;
                    turn.completion_notice_retry_at = retry_at;
                }
                ChildrenWaitAction::Continue => {
                    next = AgentState::AwaitingChildren;
                    turn.pending_final_answer = pending_answer;
                    turn.completion_notice_retry_at = Some(Instant::now());
                }
                ChildrenWaitAction::Complete => {}
                ChildrenWaitAction::Stop(kind) => {
                    budget_stop = Some((kind, Vec::new()));
                }
            }
        }
        if let Some(kind) = operation_wait_budget_stop {
            budget_stop = Some((kind, Vec::new()));
        }

        if let AgentInput::CompactionFinished { continue_turn, .. } = &mut input
            && let Some(reply) = continue_turn.take()
            && reply.send(budget_stop.is_none()).is_err()
        {
            tracing::debug!("summarization worker ended before its continuation decision");
        }

        if let Some((kind, unresolved)) = budget_stop {
            if matches!(previous, AgentState::AwaitingChildren) {
                self.emit(AgentEvent::ChildrenWaitEnded).await?;
            }
            self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
                .await?;
            // One exit for every dimension: whatever ran out, the prompt turn
            // closes its unresolved calls, records why it stopped, and
            // lands in `Idle` ready for a follow-up prompt.
            if compaction_budget_stop.is_some()
                || matches!(input, AgentInput::CompactionFinished { .. })
            {
                turn.cancel_pending_model_request();
            }
            if self.one_run.is_some() {
                self.finish_one_run(turn, ChildTerminalCause::BudgetExhausted(kind), false);
                turn.tracker = None;
            } else {
                let usage = self
                    .finalize_owned_operation(turn)
                    .await?
                    .map(|usage| usage.aggregate)
                    .or_else(|| {
                        turn.tracker
                            .as_ref()
                            .map(|tracker| tracker.usage(Instant::now()))
                    })
                    .unwrap_or_default();
                if let Some(spent) = turn.tracker.take() {
                    self.terminate_for_budget(session_id, kind, &spent, &unresolved, usage)
                        .await?;
                }
            }
            // When compaction spends the final permitted tokens, its worker
            // has already received `false` and will issue no primary request.
            turn.clear_llm_task();
            turn.set_phase(AgentState::Idle);
            turn.finish_prompt_turn();
            self.apply_pending_agent(session_id, turn).await?;
            return Ok(());
        }

        if steer_boundary && let Err(error) = self.apply_pending_steers(session_id, turn).await {
            self.reject_pending_steers(turn, SteerRejection::PersistenceFailed)
                .await?;
            self.emit(AgentEvent::Error(error.to_string())).await?;
            next = AgentState::Faulted(error.to_string());
        }

        let terminal_child =
            self.one_run.is_some() && matches!(&next, AgentState::Idle | AgentState::Faulted(_));
        if terminal_child {
            match &input {
                AgentInput::LlmFailed(error) => {
                    self.finish_one_run(turn, ChildTerminalCause::Failed(error.to_string()), false)
                }
                AgentInput::LlmCancelled => {
                    self.finish_one_run(turn, ChildTerminalCause::Cancelled, true)
                }
                _ => {}
            }
        }
        let terminal_root = self.one_run.is_none()
            && turn.operation_id.is_some()
            && matches!(&next, AgentState::Idle | AgentState::Faulted(_));
        if terminal_root {
            let normal_completion = matches!(
                (&input, &next),
                (AgentInput::LlmCompleted { calls, .. }, AgentState::Idle) if calls.is_empty()
            ) || matches!(
                (&input, &next),
                (AgentInput::CompleteAfterChildren { .. }, AgentState::Idle)
            );
            self.finalize_owned_operation_with_notice(turn, normal_completion)
                .await?;
        }

        if discriminant(&state) != discriminant(&next) && !terminal_child {
            self.history_store
                .update_state(session_id, next.clone())
                .await?;
        }
        if !matches!(previous, AgentState::AwaitingChildren)
            && matches!(next, AgentState::AwaitingChildren)
        {
            self.emit(AgentEvent::ChildrenWaitStarted).await?;
        } else if matches!(previous, AgentState::AwaitingChildren)
            && !matches!(next, AgentState::AwaitingChildren)
        {
            self.emit(AgentEvent::ChildrenWaitEnded).await?;
        }
        if let AgentInput::LlmFailed(message) = &input {
            // The durable trace of a fault: `emit` records `Error` at debug,
            // below the default filter, and the fault state is overwritten by
            // the next prompt. Default lines carry `kind` and `safe_detail`
            // only; the error's text can be provider-controlled, so it is
            // added behind `payload_logging_enabled`. `detail`, not `message`,
            // which tracing reserves for the event.
            let (provider, model) = self.request_identity();
            let attempts = turn.llm_attempts();
            if crate::providers::payload_logging_enabled() {
                tracing::error!(
                    session_id = %session_id,
                    provider = %provider,
                    model = %model,
                    attempts,
                    kind = %message.kind(),
                    safe_detail = %message.safe_detail(),
                    detail = %message,
                    "model request failed"
                );
            } else {
                tracing::error!(
                    session_id = %session_id,
                    provider = %provider,
                    model = %model,
                    attempts,
                    kind = %message.kind(),
                    safe_detail = %message.safe_detail(),
                    "model request failed"
                );
            }
            self.emit(AgentEvent::Error(message.to_string())).await?;
        }
        match &input {
            AgentInput::ToolCompleted { id, .. } | AgentInput::ToolFailed { id, .. } => {
                turn.remove_tool(id);
                if let Some(occurrence) = turn.tool_occurrences.remove(id)
                    && let Some(activity) = &turn.activity
                {
                    activity.set_tool_call_active(&occurrence, false);
                }
            }
            AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled => {
                turn.clear_llm_task();
            }
            // Nothing to clean up. `ShutdownRequested` and
            // `AgentSwitchRequested` never reach here — both are handled
            // above and `continue`/`break` out of the body.
            AgentInput::Prompt(_)
            | AgentInput::ContinueSubagent { .. }
            | AgentInput::Steer(_)
            | AgentInput::SubagentSteer { .. }
            | AgentInput::ContinueAfterChildren { .. }
            | AgentInput::CompleteAfterChildren { .. }
            | AgentInput::SubagentApprovalResolved { .. }
            | AgentInput::SubagentApprovalWithdrawn { .. }
            | AgentInput::SubagentActivityChanged { .. }
            | AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::ApprovalResolved { .. }
            | AgentInput::ApprovalCallResolved { .. }
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::StreamingStarted
            | AgentInput::ReasoningStarted
            | AgentInput::ToolTaskFailed { .. }
            // The stream task is still running — a summarization is a step
            // inside it — so clearing `llm_task` here would orphan the handle.
            | AgentInput::CompactionStarted { .. }
            | AgentInput::CompactionFinished { .. } => {}
        }

        turn.set_phase(next.clone());
        if let Some(activity) = &turn.activity {
            activity.set_root_activity(match &next {
                AgentState::AwaitingApproval { .. } => {
                    crate::agent::subagent::RootActivityState::WaitingApproval
                }
                AgentState::AwaitingLlm { .. } | AgentState::ExecutingTools { .. } => {
                    crate::agent::subagent::RootActivityState::Working
                }
                AgentState::AwaitingChildren => {
                    crate::agent::subagent::RootActivityState::WaitingChildren
                }
                AgentState::Idle | AgentState::Faulted(_) => {
                    crate::agent::subagent::RootActivityState::Inactive
                }
            });
        }
        if let Some(mode) = &self.one_run {
            match &next {
                AgentState::AwaitingApproval { .. } => mode
                    .activity
                    .transition(crate::agent::child::ChildActivityState::WaitingApproval),
                AgentState::AwaitingLlm { .. }
                | AgentState::AwaitingChildren
                | AgentState::ExecutingTools { .. } => mode
                    .activity
                    .transition(crate::agent::child::ChildActivityState::Working),
                AgentState::Idle | AgentState::Faulted(_) => {}
            }
        }
        let plan = TransitionPlan {
            next,
            approval_reasons,
            starting_llm,
            steer_boundary,
            budget_stop: None,
        };
        self.dispatch_transition(session_id, turn, &previous, &plan, &mut input)
            .await?;

        let state = turn.snapshot();

        // The turn boundary a queued switch was waiting for — and the end
        // of the prompt turn the budget was tracking.
        if matches!(state, AgentState::Idle | AgentState::Faulted(_)) {
            if turn.has_pending_steers() {
                self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
                    .await?;
            }
            turn.finish_prompt_turn();
            self.apply_pending_agent(session_id, turn).await?;
        }
        Ok(())
    }

    /// Retries the cancellation records a fault could not write.
    ///
    /// Called before anything that would overwrite the persisted
    /// `ExecutingTools` state those records depend on. A successful
    /// `finalize_interruption` leaves the session `Idle`, so the caller may
    /// proceed; while it keeps failing the session takes no new work rather than
    /// building on a transcript whose assistant tool call has no reply, which is
    /// a shape providers reject outright.
    async fn settle_unreconciled(&self, session_id: &str, turn: &mut TurnState) -> Result<()> {
        let unresolved = turn.take_unreconciled();
        if let Err(error) = self
            .finalize_interrupted_prompt_turn(
                session_id,
                &unresolved,
                InterruptionCause::AgentFault,
                false,
            )
            .await
        {
            turn.restore_unreconciled(unresolved);
            return Err(error);
        }
        tracing::info!(
            session_id,
            calls = unresolved.len(),
            "closed the tool calls an earlier fault could not reconcile"
        );
        Ok(())
    }

    /// Terminates the prompt turn a tool task could not finish.
    ///
    /// A tool task that fails before reporting a result — a tool result that
    /// cannot be persisted is the case this exists for — leaves an assistant
    /// tool call with no reply and the actor waiting on a completion that will
    /// never arrive. Owning the recovery here rather than in the detached task
    /// is what makes the fault observable: the task cannot halt its siblings,
    /// write their cancellation records, or reach a frontend.
    async fn fault_prompt_turn(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        state: &AgentState,
        id: &ToolCallId,
        error: &str,
        input_rx: &mut mpsc::Receiver<AgentInput>,
    ) -> Result<()> {
        let current = matches!(
            state,
            AgentState::ExecutingTools { pending } if pending.contains(id)
        );
        if !current {
            // A task can report just after cancellation or a budget stop has
            // already reconciled the turn. Its failure belongs to that
            // finished work and must not fault a later prompt.
            tracing::debug!(
                session_id,
                tool_call_id = %id.as_str(),
                error,
                "ignored a tool task failure for a call the turn no longer owns"
            );
            return Ok(());
        }

        let child_actor = self.one_run.is_some();
        if child_actor {
            self.close_child_admission();
        } else {
            self.finalize_owned_operation(turn).await?;
        }
        // Stop every sibling before reconciling the batch, otherwise a late
        // sibling result could make the durable history look partially
        // successful while the frontend has already been told the turn
        // faulted.
        turn.halt("tool task failed").await;
        if !child_actor {
            // Aborting a tool task says nothing about the blocking worker it
            // spawned: `spawn_blocking` closures run to completion.
            self.execution_context.mutations().settle().await;
        }
        self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
            .await?;
        // The results and cancellations those tasks just produced describe a
        // prompt turn that is already over; delivering them would walk the FSM
        // back out of `Faulted`.
        let rejected = turn.drain_prompt_turn_inputs(input_rx, "tool task failure");
        self.reject_drained_prompt_inputs(rejected, SteerRejection::PromptTurnTerminated)
            .await?;
        if child_actor {
            self.finish_one_run(turn, ChildTerminalCause::Failed(error.to_string()), false);
            turn.set_phase(AgentState::Idle);
            turn.tracker = None;
            turn.clear_approval_decisions();
            return Ok(());
        }
        let unresolved = unresolved_calls(state);
        let mut message = format!("tool call {} could not complete: {error}", id.as_str());
        // Reconciliation failing is the same class of fault as the one being
        // handled — most likely the same unavailable store — so it is folded
        // into the message rather than returned. Returning would abort the
        // actor loop and leave the frontend with no terminal event at all.
        match self
            .finalize_interrupted_prompt_turn(
                session_id,
                &unresolved,
                InterruptionCause::AgentFault,
                false,
            )
            .await
        {
            Ok(()) => {
                if let Err(error) = self
                    .history_store
                    .update_state(session_id, AgentState::Faulted(message.clone()))
                    .await
                {
                    tracing::error!(
                        session_id,
                        %error,
                        "the faulted state could not be persisted; the next load will reconcile it"
                    );
                }
            }
            Err(reconciliation) => {
                message.push_str(&format!(
                    "; unable to reconcile the interrupted tool calls: {reconciliation}"
                ));
                tracing::error!(
                    session_id,
                    %reconciliation,
                    "tool task failure could not be fully reconciled; \
                     leaving the persisted state recoverable"
                );
                // Deliberately no `update_state`. The persisted state is still
                // `ExecutingTools`, which `History::resume` reconciles;
                // `Faulted` is a state it skips, so writing it here would make
                // the unanswered call permanent.
                turn.restore_unreconciled(unresolved);
            }
        }
        // `Error`, not `Notice`: this is the terminal event for the turn, and
        // every frontend routes it to a failed outcome.
        self.emit(AgentEvent::Error(message.clone())).await?;
        turn.set_phase(AgentState::Faulted(message));
        turn.finish_prompt_turn();
        self.apply_pending_agent(session_id, turn).await
    }

    pub(super) async fn handle_control(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        state: &AgentState,
        mut input: AgentInput,
        input_rx: &mut mpsc::Receiver<AgentInput>,
    ) -> Result<ControlDisposition> {
        if let AgentInput::SubagentActivityChanged {
            operation,
            revision,
        } = &input
        {
            if turn.operation_id == Some(*operation) {
                if let Some(activity) = &turn.activity {
                    let snapshot = activity.snapshot();
                    tracing::trace!(
                        %operation,
                        revision,
                        current_revision = snapshot.revision,
                        "refreshed root operation activity after child transition"
                    );
                }
            } else {
                tracing::debug!(%operation, revision, "discarded activity wake from an old operation");
            }
            // Even an old/coalesced wake invalidates the armed deadline. Read
            // the current operation authority and apply exhaustion before
            // yielding to another queued activity wake.
            let exhausted_budget = if turn.active_time_exhausted() {
                Some(BudgetKind::ActiveTime)
            } else if turn
                .tracker
                .as_ref()
                .is_some_and(PromptTurnBudgetTracker::tokens_exhausted)
                || turn
                    .token_ceiling
                    .as_ref()
                    .is_some_and(SharedTokenCeiling::is_exhausted)
            {
                Some(BudgetKind::TotalTokens)
            } else {
                None
            };
            if let Some(kind) = exhausted_budget {
                let mut queued = Vec::new();
                while let Ok(queued_input) = input_rx.try_recv() {
                    queued.push(queued_input);
                }
                let mut prioritized = VecDeque::new();
                let mut deferred = VecDeque::new();
                for queued_input in queued {
                    if preempts_budget(&queued_input)
                        && !matches!(&queued_input, AgentInput::SubagentActivityChanged { .. })
                    {
                        prioritized.push_back(queued_input);
                    } else if !matches!(&queued_input, AgentInput::SubagentActivityChanged { .. }) {
                        deferred.push_back(queued_input);
                    }
                }
                if !prioritized.is_empty() {
                    let mut previously_deferred = std::mem::take(&mut turn.deferred);
                    while let Some(deferred_input) = previously_deferred.pop_front() {
                        if preempts_budget(&deferred_input)
                            && !matches!(
                                &deferred_input,
                                AgentInput::SubagentActivityChanged { .. }
                            )
                        {
                            prioritized.push_back(deferred_input);
                        } else if !matches!(
                            &deferred_input,
                            AgentInput::SubagentActivityChanged { .. }
                        ) {
                            deferred.push_back(deferred_input);
                        }
                    }
                    prioritized.push_back(AgentInput::SubagentActivityChanged {
                        operation: *operation,
                        revision: turn
                            .activity
                            .as_ref()
                            .map(|activity| activity.snapshot().revision)
                            .unwrap_or(*revision),
                    });
                    prioritized.append(&mut deferred);
                    turn.deferred = prioritized;
                    return Ok(ControlDisposition::Handled);
                }
                deferred.append(&mut turn.deferred);
                turn.deferred = deferred;
                self.expire_budget(session_id, turn, state, input_rx, kind)
                    .await?;
            }
            if turn.operation_id == Some(*operation)
                && matches!(state, AgentState::AwaitingChildren)
            {
                return Ok(ControlDisposition::Protocol(input));
            }
            return Ok(ControlDisposition::Handled);
        }

        if let AgentInput::ContinueSubagent { ack, .. } = &mut input {
            let rejection = if self.one_run.is_some() {
                Some(AgentError::Failure(
                    "a one-run child cannot continue a subagent".to_string(),
                ))
            } else if !matches!(state, AgentState::Idle | AgentState::Faulted(_)) {
                Some(AgentError::Failure(
                    "cannot continue a subagent while the parent turn is active".to_string(),
                ))
            } else if !self.spec().allowed_tools().is_allowed("delegate")
                || self.tools.get("delegate").is_none()
            {
                Some(AgentError::Configuration(
                    "the active agent does not expose the delegate tool required to continue a subagent"
                        .to_string(),
                ))
            } else {
                None
            };
            if let Some(error) = rejection {
                if let Some(ack) = ack.take()
                    && ack.send(Err(error)).is_err()
                {
                    tracing::debug!("continuation admission receiver ended before rejection");
                }
                return Ok(ControlDisposition::Handled);
            }
        }

        if self.one_run.is_some() && matches!(input, AgentInput::Prompt(_)) {
            tracing::warn!("rejected an external prompt sent to a one-run child actor");
            return Ok(ControlDisposition::Handled);
        }

        // Intercepted ahead of the FSM for the same reason cancellation is:
        // the recovery is a whole sequence of side effects — halt siblings,
        // reconcile history, fault the turn — and the FSM only names the
        // resulting state.
        if let AgentInput::ToolTaskFailed { id, error } = &input {
            self.fault_prompt_turn(session_id, turn, state, id, error, input_rx)
                .await?;
            return Ok(ControlDisposition::Handled);
        }

        // Intercepted ahead of the FSM: a switch is not a protocol input,
        // it changes no state, and it must not be able to interrupt a turn.
        if let AgentInput::AgentSwitchRequested { agent } = &input {
            let agent = agent.clone();
            if self.one_run.is_some() {
                self.emit(AgentEvent::AgentSwitchRejected {
                    agent,
                    reason: "a one-run child cannot switch agents".to_string(),
                })
                .await?;
                return Ok(ControlDisposition::Handled);
            }
            let target = AgentSelection::new(agent.clone(), self.selection().model);
            // Resolved now, not at the boundary. A typo'd agent name must
            // fail while the user is still looking at the keystroke that
            // caused it, rather than minutes later when a turn happens to
            // end.
            match self.resolve(&target) {
                Err(error) => {
                    self.emit(AgentEvent::AgentSwitchRejected {
                        agent,
                        reason: error.to_string(),
                    })
                    .await?;
                }
                Ok(_) if matches!(state, AgentState::Idle | AgentState::Faulted(_)) => {
                    self.apply_agent_for_session(session_id, target).await?;
                    self.emit(AgentEvent::AgentSwitchAccepted { agent }).await?;
                }
                Ok(_) => {
                    turn.queue_agent_switch(agent.clone());
                    self.emit(AgentEvent::AgentSwitchQueued { agent }).await?;
                }
            }
            return Ok(ControlDisposition::Handled);
        }

        if let AgentInput::Steer(request) = input {
            let active_turn = !matches!(state, AgentState::Idle | AgentState::Faulted(_));
            if let Some(reason) = turn.steer_rejection(active_turn, &request) {
                self.emit(AgentEvent::SteerRejected {
                    id: request.id,
                    reason,
                })
                .await?;
            } else {
                // The user has said what to do differently, which is
                // exactly the correction the no-progress limit exists to
                // prompt. `push_steer` notes that progress.
                let id = turn.push_steer(request);
                self.emit(AgentEvent::SteerQueued { id }).await?;
                if matches!(state, AgentState::AwaitingChildren)
                    && let Some(operation) = turn.operation_id
                {
                    return Ok(ControlDisposition::Protocol(
                        AgentInput::ContinueAfterChildren { operation },
                    ));
                }
            }
            return Ok(ControlDisposition::Handled);
        }

        if let AgentInput::SubagentSteer {
            operation,
            request,
            ack,
        } = input
        {
            let active_turn = !matches!(state, AgentState::Idle | AgentState::Faulted(_));
            let rejection = if self.one_run.as_ref().is_some_and(|mode| mode.is_closed()) {
                Some(SteerRejection::PromptTurnTerminated)
            } else if turn.operation_id != Some(operation) {
                Some(SteerRejection::OperationMismatch)
            } else {
                turn.steer_rejection(active_turn, &request)
            };
            if let Some(reason) = rejection {
                if ack.send(SubagentSteerAck::Rejected(reason)).is_err() {
                    tracing::debug!(%operation, ?reason, "subagent steer acknowledgement receiver ended");
                }
            } else {
                drop(turn.push_steer(request));
                if ack.send(SubagentSteerAck::Queued).is_err() {
                    tracing::debug!(%operation, "subagent steer acknowledgement receiver ended after queue admission");
                }
                if matches!(state, AgentState::AwaitingChildren) {
                    return Ok(ControlDisposition::Protocol(
                        AgentInput::ContinueAfterChildren { operation },
                    ));
                }
            }
            return Ok(ControlDisposition::Handled);
        }

        if let AgentInput::SubagentApprovalResolved {
            operation,
            request_id,
            decisions,
            ack,
        } = &mut input
        {
            let outcome =
                self.child_approval_decisions(turn, state, *operation, request_id, decisions);
            let accepted = outcome.as_ref().is_ok_and(|outcome| {
                *outcome == crate::tools::subagent::ApprovalRouteOutcome::Applied
            });
            if let Some(ack) = ack.take()
                && ack.send(outcome).is_err()
            {
                tracing::debug!(%operation, "child approval acknowledgement receiver ended");
            }
            return Ok(if accepted {
                ControlDisposition::Protocol(input)
            } else {
                ControlDisposition::Handled
            });
        }

        if let AgentInput::SubagentApprovalWithdrawn {
            operation,
            request_id,
            ack,
        } = &mut input
        {
            let outcome = self.child_approval_withdrawal(turn, state, *operation, request_id);
            let accepted = outcome.as_ref().is_ok_and(|outcome| {
                *outcome == crate::tools::subagent::ApprovalRouteOutcome::Withdrawn
            });
            if let Some(ack) = ack.take()
                && ack.send(outcome).is_err()
            {
                tracing::debug!(%operation, "child approval withdrawal acknowledgement receiver ended");
            }
            return Ok(if accepted {
                ControlDisposition::Protocol(input)
            } else {
                ControlDisposition::Handled
            });
        }

        if matches!(&input, AgentInput::ShutdownRequested) {
            if matches!(state, AgentState::AwaitingChildren) {
                self.emit(AgentEvent::ChildrenWaitEnded).await?;
            }
            if self.one_run.is_some() {
                self.close_child_admission();
            } else {
                self.execution_context
                    .background_commands()
                    .close_admission();
                self.finalize_owned_operation(turn).await?;
            }
            self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
                .await?;
            turn.halt("shutting down").await;
            if self.one_run.is_none() {
                self.execution_context.mutations().settle().await;
            }
            let rejected = turn.drain_prompt_turn_inputs(input_rx, "shutdown");
            self.reject_drained_prompt_inputs(rejected, SteerRejection::PromptTurnTerminated)
                .await?;
            // One more attempt while the process is still alive. Failing again
            // is not fatal: the persisted state is still `ExecutingTools`, so
            // the next `History::resume` reconciles it.
            if self.one_run.is_none()
                && !turn.unreconciled.is_empty()
                && let Err(error) = self.settle_unreconciled(session_id, turn).await
            {
                tracing::warn!(
                    session_id,
                    %error,
                    "shutting down with tool calls still unreconciled; \
                     the next resume will close them"
                );
            }
            if self.one_run.is_some() {
                self.finish_one_run(turn, ChildTerminalCause::Cancelled, true);
                turn.set_phase(AgentState::Idle);
                turn.tracker = None;
                turn.clear_approval_decisions();
                return Ok(ControlDisposition::Shutdown);
            }
            if matches!(
                state,
                AgentState::AwaitingLlm { .. }
                    | AgentState::AwaitingChildren
                    | AgentState::AwaitingApproval { .. }
                    | AgentState::ExecutingTools { .. }
            ) {
                let unresolved = unresolved_calls(state);
                self.finalize_interrupted_prompt_turn(
                    session_id,
                    &unresolved,
                    InterruptionCause::ProcessEnded,
                    false,
                )
                .await?;
            }
            return Ok(ControlDisposition::Shutdown);
        }

        if matches!(&input, AgentInput::CancelRequested) {
            if matches!(state, AgentState::Idle | AgentState::Faulted(_)) {
                return Ok(ControlDisposition::Handled);
            }
            if matches!(state, AgentState::AwaitingChildren) {
                self.emit(AgentEvent::ChildrenWaitEnded).await?;
            }
            if self.one_run.is_some() {
                self.close_child_admission();
            } else {
                self.finalize_owned_operation(turn).await?;
            }
            turn.halt("cancelling").await;
            // Aborting a tool task says nothing about the blocking worker it
            // spawned: `spawn_blocking` closures run to completion. Waiting
            // here is what stops the composer coming back while a rename is
            // still to happen.
            if self.one_run.is_none() {
                self.execution_context.mutations().settle().await;
            }
            self.reject_pending_steers(turn, SteerRejection::PromptTurnCancelled)
                .await?;
            // Inputs accepted while cancellation was unacknowledged belong
            // to the cancelled prompt turn. In particular, a prompt queued
            // behind CancelRequested must not spring to life after the
            // join changes the state to Idle. Shutdown and agent switches
            // are not part of that prompt turn and survive.
            let rejected = turn.drain_prompt_turn_inputs(input_rx, "cancellation");
            self.reject_drained_prompt_inputs(rejected, SteerRejection::PromptTurnCancelled)
                .await?;
            let unresolved = unresolved_calls(state);
            if self.one_run.is_some() {
                self.finish_one_run(turn, ChildTerminalCause::Cancelled, true);
                turn.set_phase(AgentState::Idle);
                turn.tracker = None;
                turn.clear_approval_decisions();
                return Ok(ControlDisposition::Shutdown);
            }
            self.finalize_interrupted_prompt_turn(
                session_id,
                &unresolved,
                InterruptionCause::UserCancellation,
                true,
            )
            .await?;
            turn.set_phase(AgentState::Idle);
            turn.finish_prompt_turn();
            self.apply_pending_agent(session_id, turn).await?;
            return Ok(ControlDisposition::Handled);
        }

        Ok(ControlDisposition::Protocol(input))
    }

    fn approval_transition(
        &self,
        turn: &mut TurnState,
        state: &AgentState,
        input: &AgentInput,
    ) -> Result<(AgentState, HashMap<ToolCallId, GrantResolution>)> {
        let mut approval_reasons = HashMap::new();
        if let AgentInput::LlmCompleted { calls, .. } = input {
            // Session and workspace rules are one list at resolution time:
            // they differ in how long they live, not in what they cover,
            // and matching them separately would be two chances to forget
            // one.
            let rules = self.live_rules();
            // One clock reading for the whole batch, so two calls in one
            // response cannot land on opposite sides of a rule's expiry.
            let now = SystemTime::now();
            // A call whose arguments will not parse cannot be classified
            // for approval — but that is not a turn-ending fault, and it
            // must not become one just because the error surfaced here
            // rather than at dispatch a few states later.
            //
            // Skipping it is safe *because* the dispatch loop fails closed:
            // a call with no `approval_reasons` entry is granted
            // `ExecutionGrant::sandboxed()`, and `execute_call` parses the
            // same arguments again and fails before anything runs. The
            // model then receives `ToolFailed` carrying the parse error and
            // can reissue the call, which is the whole recovery this
            // restores. Routing it through the existing path rather than
            // reporting the failure here keeps one description of what a
            // failed call looks like.
            //
            // Per call, not per batch: one unusable entry must not discard
            // the usable ones beside it.
            for call in calls {
                let requirement = match self
                    .tools
                    .execution_requirement(call, &self.execution_context)
                {
                    Ok(requirement) => requirement,
                    Err(error) => {
                        // The error quotes the model's rejected argument, so
                        // its text follows `payload_logging_enabled`. The
                        // model still receives the full message from
                        // `execute_call`.
                        if crate::providers::payload_logging_enabled() {
                            tracing::warn!(
                                call_id = %call.id.as_str(),
                                tool = %call.name,
                                kind = %error.kind(),
                                safe_detail = %error.safe_detail(),
                                %error,
                                "tool call could not be classified for approval; \
                                 dispatching sandboxed so the failure reaches the model"
                            );
                        } else {
                            tracing::warn!(
                                call_id = %call.id.as_str(),
                                tool = %call.name,
                                kind = %error.kind(),
                                safe_detail = %error.safe_detail(),
                                "tool call could not be classified for approval; \
                                 dispatching sandboxed so the failure reaches the model"
                            );
                        }
                        continue;
                    }
                };
                if let Some(reason) = requirement.approval_reason() {
                    let key = self.tools.grant_key(call);
                    approval_reasons.insert(
                        call.id.clone(),
                        resolve_grant(
                            self.execution_context.policy(),
                            &rules,
                            now,
                            &call.name,
                            reason,
                            &key,
                        ),
                    );
                }
            }
        }

        let mut next = transition(state.clone(), input);
        if let (AgentState::AwaitingLlm { .. }, AgentInput::LlmCompleted { calls, .. }) =
            (state, input)
            && approval_reasons
                .values()
                .any(|resolution| matches!(resolution, GrantResolution::NeedsAsk(_)))
        {
            let request_id = if self.one_run.is_some() {
                let message_id = turn.issuing_message_id.ok_or_else(|| {
                    AgentError::Failure(
                        "child approval batch has no persisted assistant message id".to_string(),
                    )
                })?;
                ToolCallId::from(format!("approval-message-{}", message_id.as_i64()))
            } else {
                calls
                    .iter()
                    .find(|call| {
                        matches!(
                            approval_reasons.get(&call.id),
                            Some(GrantResolution::NeedsAsk(_))
                        )
                    })
                    .map(|call| call.id.clone())
                    .ok_or_else(|| {
                        AgentError::Failure("approval set lost its originating call".to_string())
                    })?
            };
            turn.clear_approval_decisions();
            next = AgentState::AwaitingApproval {
                request_id,
                calls: calls.clone(),
                approval_reasons: approval_reasons.clone(),
            };
        }

        if let (
            AgentState::AwaitingApproval {
                request_id: current_request_id,
                calls,
                approval_reasons,
            },
            AgentInput::ApprovalResolved {
                request_id: resolved_request_id,
                decision,
            },
        ) = (state, input)
            && current_request_id == resolved_request_id
        {
            // Legacy batch resolution: the same decision applies to every
            // call that still needed one.
            turn.clear_approval_decisions();
            for call in calls {
                if matches!(
                    approval_reasons.get(&call.id),
                    Some(GrantResolution::NeedsAsk(_))
                ) {
                    turn.set_approval_decision(call.id.clone(), *decision);
                }
            }
        }

        if let (
            AgentState::AwaitingApproval {
                request_id: current_request_id,
                calls,
                approval_reasons,
            },
            AgentInput::ApprovalCallResolved {
                request_id: resolved_request_id,
                call_id,
                decision,
            },
        ) = (state, input)
            && current_request_id == resolved_request_id
            && matches!(
                approval_reasons.get(call_id),
                Some(GrantResolution::NeedsAsk(_))
            )
        {
            turn.set_approval_decision(call_id.clone(), *decision);
            let all_decided = approval_reasons.iter().all(|(call_id, reason)| {
                !matches!(reason, GrantResolution::NeedsAsk(_))
                    || turn.has_approval_decision(call_id)
            });
            if all_decided {
                next = AgentState::ExecutingTools {
                    pending: calls.iter().map(|call| call.id.clone()).collect(),
                };
            }
        }

        if let (
            AgentState::AwaitingApproval {
                request_id: current_request_id,
                calls,
                approval_reasons,
            },
            AgentInput::SubagentApprovalResolved {
                request_id: resolved_request_id,
                ..
            }
            | AgentInput::SubagentApprovalWithdrawn {
                request_id: resolved_request_id,
                ..
            },
        ) = (state, input)
            && current_request_id == resolved_request_id
            && approval_reasons.iter().all(|(call_id, reason)| {
                !matches!(reason, GrantResolution::NeedsAsk(_))
                    || turn.approval_decisions.contains_key(call_id)
            })
        {
            next = AgentState::ExecutingTools {
                pending: calls.iter().map(|call| call.id.clone()).collect(),
            };
        }

        Ok((next, approval_reasons))
    }

    async fn dispatch_transition(
        self: &Arc<Self>,
        session_id: &str,
        turn: &mut TurnState,
        previous: &AgentState,
        plan: &TransitionPlan,
        input: &mut AgentInput,
    ) -> Result<()> {
        let TransitionPlan {
            next,
            approval_reasons,
            starting_llm,
            ..
        } = plan;
        let starting_llm = *starting_llm;
        let input_is_prompt = matches!(&*input, AgentInput::Prompt(_));
        match (previous, next, input) {
            (
                _,
                AgentState::AwaitingLlm { .. },
                AgentInput::Prompt(_)
                | AgentInput::LlmCompleted { .. }
                | AgentInput::ContinueAfterChildren { .. }
                | AgentInput::ToolCompleted { .. }
                | AgentInput::ToolFailed { .. },
            ) if starting_llm => {
                if self.one_run.is_none() {
                    if !input_is_prompt {
                        turn.completion_notice_boundary_remaining =
                            Some(usize::from(MAX_COMPLETION_NOTICE_PAGE_SIZE));
                    }
                    self.deliver_pending_completion_notices(session_id, turn)
                        .await;
                    self.deliver_background_command_notices(session_id).await;
                }
                let token = CancellationToken::new();
                let model_silence_timeout = turn.model_silence_timeout().ok_or_else(|| {
                    AgentError::Failure(
                        "model request started without a prompt-turn budget".to_string(),
                    )
                })?;
                let attempts = Arc::new(AtomicU32::new(0));
                let token_ceiling = turn.token_ceiling.clone();
                let source_usage = Arc::clone(&turn.source_usage);
                let controls = LlmTaskControls {
                    model_silence_timeout,
                    attempts: Arc::clone(&attempts),
                    token_ceiling,
                    source_usage,
                };
                let start = || {
                    AbortOnDropHandle::new(self.spawn_llm_task(
                        session_id,
                        self.input_tx(),
                        token.clone(),
                        controls,
                    ))
                };
                let handle = match &self.one_run {
                    Some(mode) => mode.try_admit(start),
                    None => Some(start()),
                };
                if let Some(handle) = handle {
                    turn.set_llm_task(LlmTask::new(token, handle, attempts));
                } else {
                    self.finish_one_run(turn, ChildTerminalCause::Cancelled, true);
                }
            }
            (_, AgentState::AwaitingLlm { .. }, AgentInput::ContinueSubagent { request, ack }) => {
                if self.one_run.is_some() {
                    return Err(AgentError::Failure(
                        "a one-run child cannot continue a subagent".to_string(),
                    ));
                }
                let operation_id = turn.operation_id.ok_or_else(|| {
                    AgentError::Failure(
                        "subagent continuation has no active parent operation id".to_string(),
                    )
                })?;
                let call = ToolCall {
                    id: ToolCallId::from(format!(
                        "continue-{}-{operation_id}",
                        request.id().as_str()
                    )),
                    name: "delegate".to_string(),
                    args: serde_json::json!({
                        "continue_from": request.id().as_str(),
                        "prompt": request.prompt(),
                    })
                    .to_string()
                    .into(),
                };
                let issuing_message_id = self
                    .history_store
                    .append_message_identified(
                        session_id,
                        Message {
                            role: Role::Assistant,
                            content: String::new(),
                            tool_call_id: None,
                            tool_calls: vec![call.clone()],
                            reasoning: None,
                            tool_status: None,
                        },
                    )
                    .await?;
                turn.issuing_message_id = Some(issuing_message_id);
                turn.owner_protocol = Some(AgentInput::LlmCompleted {
                    calls: vec![call],
                    issuing_message_id: Some(issuing_message_id),
                    response: String::new(),
                    stop_reason: Some(StopReason::ToolCalls),
                    produced_text: false,
                    usage: None,
                });
                if let Some(ack) = ack.take()
                    && ack.send(Ok(())).is_err()
                {
                    tracing::debug!(
                        "continuation admission receiver ended after tool occurrence was queued"
                    );
                }
            }
            (
                AgentState::AwaitingLlm { .. },
                AgentState::ExecutingTools { .. },
                AgentInput::LlmCompleted { calls, .. },
            ) => {
                let issuing_message_id = turn.issuing_message_id.ok_or_else(|| {
                    AgentError::Failure(
                        "tool dispatch has no persisted assistant message id".to_string(),
                    )
                })?;
                let operation_id = turn.operation_id.ok_or_else(|| {
                    AgentError::Failure("tool dispatch has no active operation id".to_string())
                })?;
                // Announce the whole batch before spawning any of it: this
                // is the only point where the roster is known ahead of the
                // tasks that would race to report themselves.
                self.emit(AgentEvent::ToolBatch {
                    issuing_message_id: turn.issuing_message_id.ok_or_else(|| {
                        AgentError::Failure(
                            "tool batch has no persisted assistant message id".to_string(),
                        )
                    })?,
                    calls: calls
                        .iter()
                        .map(|call| ToolBatchCall {
                            id: call.id.as_str().to_string(),
                            name: call.name.clone(),
                        })
                        .collect(),
                })
                .await?;
                tracing::debug!(
                    batch_size = calls.len(),
                    "dispatching tool batch concurrently"
                );
                let admit_calls = || -> Result<()> {
                    if let Some(budget) = turn.tracker.as_mut() {
                        budget.record_dispatched_calls(calls);
                    }
                    record_source_tool_calls(turn.source_usage.as_ref(), calls.len());
                    self.publish_one_run_source_usage();
                    for call in calls {
                        let grant = match approval_reasons.get(&call.id) {
                            Some(GrantResolution::AutoApproved(_)) => {
                                crate::tools::ExecutionGrant::host_approved()
                            }
                            // This arm is unreachable when the state
                            // transition is correct, but failing closed
                            // preserves the old host-approval boundary if
                            // that invariant is ever violated.
                            Some(GrantResolution::NeedsAsk(_)) | None => {
                                crate::tools::ExecutionGrant::sandboxed()
                            }
                        };
                        let occurrence = ToolCallOccurrence {
                            parent_session_id: session_id.to_string(),
                            issuing_message_id,
                            call_id: call.id.clone(),
                        };
                        if let Some(activity) = &turn.activity {
                            activity.set_tool_call_active(&occurrence, true);
                        }
                        turn.tool_occurrences
                            .insert(call.id.clone(), occurrence.clone());
                        let handle = AbortOnDropHandle::new(self.spawn_tool_task(
                            session_id,
                            call.clone(),
                            occurrence,
                            operation_id,
                            grant,
                            self.input_tx(),
                        ));
                        TurnState::tools_mut(&mut turn.phase)?.insert(call.id.clone(), handle);
                    }
                    Ok(())
                };
                let admitted = match &self.one_run {
                    Some(mode) => mode.try_admit(admit_calls),
                    None => Some(admit_calls()),
                };
                match admitted {
                    Some(result) => result?,
                    None => self.finish_one_run(turn, ChildTerminalCause::Cancelled, true),
                }
            }
            (
                AgentState::AwaitingLlm { .. },
                AgentState::AwaitingApproval {
                    request_id,
                    calls,
                    approval_reasons,
                },
                AgentInput::LlmCompleted { .. },
            ) => {
                let issuing_message_id = turn.issuing_message_id.ok_or_else(|| {
                    AgentError::Failure(
                        "approval request has no persisted assistant message id".to_string(),
                    )
                })?;
                self.emit(AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id: request_id.as_str().to_string(),
                    calls: calls
                        .iter()
                        .filter_map(|call| match approval_reasons.get(&call.id) {
                            Some(GrantResolution::NeedsAsk(reason)) => Some(ApprovalCall {
                                id: call.id.as_str().to_string(),
                                name: call.name.clone(),
                                args: call.args.raw().to_string(),
                                reason: *reason,
                            }),
                            Some(GrantResolution::AutoApproved(_)) | None => None,
                        })
                        .collect(),
                })
                .await?;
            }
            (
                AgentState::AwaitingApproval {
                    request_id,
                    calls,
                    approval_reasons,
                },
                AgentState::ExecutingTools { .. },
                AgentInput::ApprovalResolved {
                    request_id: resolved_id,
                    decision: _,
                },
            ) if request_id == resolved_id => {
                let issuing_message_id = turn.issuing_message_id.ok_or_else(|| {
                    AgentError::Failure(
                        "approved tool dispatch has no persisted assistant message id".to_string(),
                    )
                })?;
                let operation_id = turn.operation_id.ok_or_else(|| {
                    AgentError::Failure(
                        "approved tool dispatch has no active operation id".to_string(),
                    )
                })?;
                self.dispatch_tool_batch(
                    calls,
                    approval_reasons,
                    &turn.approval_decisions,
                    ToolBatchDispatchContext {
                        session_id,
                        issuing_message_id,
                        operation_id,
                        activity: turn.activity.as_ref(),
                        source_usage: turn.source_usage.as_ref(),
                        tool_occurrences: &mut turn.tool_occurrences,
                        tracker: &mut turn.tracker,
                        tool_handles: TurnState::tools_mut(&mut turn.phase)?,
                    },
                )
                .await?;
            }
            (
                AgentState::AwaitingApproval {
                    request_id,
                    calls,
                    approval_reasons,
                },
                AgentState::ExecutingTools { .. },
                AgentInput::ApprovalCallResolved {
                    request_id: resolved_id,
                    ..
                }
                | AgentInput::SubagentApprovalResolved {
                    request_id: resolved_id,
                    ..
                }
                | AgentInput::SubagentApprovalWithdrawn {
                    request_id: resolved_id,
                    ..
                },
            ) if request_id == resolved_id => {
                let issuing_message_id = turn.issuing_message_id.ok_or_else(|| {
                    AgentError::Failure(
                        "approved tool dispatch has no persisted assistant message id".to_string(),
                    )
                })?;
                let operation_id = turn.operation_id.ok_or_else(|| {
                    AgentError::Failure(
                        "approved tool dispatch has no active operation id".to_string(),
                    )
                })?;
                self.dispatch_tool_batch(
                    calls,
                    approval_reasons,
                    &turn.approval_decisions,
                    ToolBatchDispatchContext {
                        session_id,
                        issuing_message_id,
                        operation_id,
                        activity: turn.activity.as_ref(),
                        source_usage: turn.source_usage.as_ref(),
                        tool_occurrences: &mut turn.tool_occurrences,
                        tracker: &mut turn.tracker,
                        tool_handles: TurnState::tools_mut(&mut turn.phase)?,
                    },
                )
                .await?;
            }
            (
                _,
                AgentState::Idle,
                AgentInput::LlmCompleted {
                    calls,
                    issuing_message_id: _,
                    stop_reason,
                    produced_text,
                    response,
                    // Already folded into the tracker above; this arm only
                    // decides how a reply-less turn is announced.
                    usage: _,
                },
            ) if calls.is_empty() => {
                if self.one_run.is_some() {
                    let cause = if *produced_text {
                        ChildTerminalCause::Completed
                    } else {
                        ChildTerminalCause::Failed(match stop_reason {
                            None => "provider stream ended without a reply".to_string(),
                            Some(StopReason::MaxTokens) => {
                                "provider stopped before the child produced a reply".to_string()
                            }
                            Some(_) => "provider completed without a child reply".to_string(),
                        })
                    };
                    self.finish_one_run_with_usage(
                        cause,
                        turn.budget_usage().unwrap_or_default(),
                        Some(response.clone()),
                    );
                } else {
                    self.emit_root_final_answer(response, *produced_text, *stop_reason)
                        .await?;
                }
            }
            (_, AgentState::Idle, AgentInput::CompleteAfterChildren { .. }) => {
                let answer = turn.pending_final_answer.take().ok_or_else(|| {
                    AgentError::Failure(
                        "child wait completed without a cached root answer".to_string(),
                    )
                })?;
                if self.one_run.is_some() {
                    return Err(AgentError::Failure(
                        "a one-run child cannot complete a parent child wait".to_string(),
                    ));
                }
                self.emit_root_final_answer(
                    &answer.response,
                    answer.produced_text,
                    answer.stop_reason,
                )
                .await?;
            }
            _ => {}
        }

        Ok(())
    }

    async fn plan_transition(
        &self,
        turn: &mut TurnState,
        previous: &AgentState,
        input: &AgentInput,
    ) -> Result<TransitionPlan> {
        let (mut next, approval_reasons) = self.approval_transition(turn, previous, input)?;
        // The dimension that ran out, plus the calls that must be closed as
        // cancelled so the persisted assistant tool-call message keeps a
        // reply for every call it made. Resolved before any side effect of
        // this iteration runs, because stopping means *not* performing them.
        let mut budget_stop: Option<(BudgetKind, Vec<ToolCallId>)> = None;

        // Progress is judged from tool outcomes, so it is folded in before
        // any stop decision below. A failure resolves the fingerprint
        // without counting — the call was made and did not work, which is
        // the case this dimension exists to notice.
        match input {
            AgentInput::ToolCompleted { id, .. } => turn.record_tool_outcome(id, true),
            AgentInput::ToolFailed { id, .. } => turn.record_tool_outcome(id, false),
            _ => {}
        }

        if let AgentInput::CompactionFinished {
            reserved_tokens,
            usage,
            ..
        } = input
        {
            let shared_exhausted = turn
                .token_ceiling
                .as_ref()
                .is_some_and(SharedTokenCeiling::is_exhausted);
            let external_token_cap = turn.token_ceiling.is_some();
            let active_elapsed = turn.active_elapsed();
            if let Some(budget) = turn.tracker.as_mut() {
                if let Some(warning) = budget.record_auxiliary_usage(
                    *reserved_tokens,
                    usage.as_ref(),
                    external_token_cap,
                ) {
                    self.emit(AgentEvent::BudgetWarning(warning)).await?;
                }
                if budget.active_time_exhausted_at(active_elapsed) {
                    budget_stop = Some((BudgetKind::ActiveTime, Vec::new()));
                } else if budget.tokens_exhausted() || shared_exhausted {
                    budget_stop = Some((BudgetKind::TotalTokens, Vec::new()));
                }
            }
        }

        if let AgentInput::LlmCompleted { usage, calls, .. } = input {
            let shared_exhausted = turn
                .token_ceiling
                .as_ref()
                .is_some_and(SharedTokenCeiling::is_exhausted);
            let external_token_cap = turn.token_ceiling.is_some();
            let has_pending_steers = turn.has_pending_steers();
            if let Some(budget) = turn.tracker.as_mut() {
                if let Some(warning) =
                    budget.record_usage_with_external_cap(usage.as_ref(), external_token_cap)
                {
                    self.emit(AgentEvent::BudgetWarning(warning)).await?;
                }
                // A response that asks for no tools is a finished answer: the
                // cap is spent, but nothing further will be spent either, so
                // the prompt turn completes normally rather than being stopped
                // one step short of the reply the user is waiting for.
                if (budget.tokens_exhausted() || shared_exhausted)
                    && (!calls.is_empty() || has_pending_steers)
                {
                    budget_stop = Some((
                        BudgetKind::TotalTokens,
                        calls.iter().map(|call| call.id.clone()).collect(),
                    ));
                }
                // Same shape as the token check, and for the same reason: a
                // response asking for no tools is a finished answer, and
                // stopping there would withhold the reply rather than prevent
                // waste. A queued steer also stays the execution — the user has
                // just supplied the correction this limit exists to ask for.
                if budget_stop.is_none()
                    && !calls.is_empty()
                    && !has_pending_steers
                    && budget.no_progress_exhausted()
                {
                    budget_stop = Some((
                        BudgetKind::NoProgress,
                        calls.iter().map(|call| call.id.clone()).collect(),
                    ));
                }
                if budget_stop.is_none()
                    && let Some(warning) = budget.no_progress_warning()
                {
                    self.emit(AgentEvent::BudgetWarning(warning)).await?;
                }
            }
        }

        let steer_boundary = turn.has_pending_steers()
            && (matches!((previous, &next, input),
                (AgentState::AwaitingLlm { .. }, AgentState::Idle, AgentInput::LlmCompleted { calls, .. }) if calls.is_empty())
                || matches!(
                    (previous, &next, input),
                    (
                        AgentState::AwaitingChildren,
                        AgentState::AwaitingLlm { .. },
                        AgentInput::ContinueAfterChildren { .. }
                    )
                )
                || matches!(
                    (previous, &next, input),
                    (
                        AgentState::ExecutingTools { .. },
                        AgentState::AwaitingLlm { .. },
                        AgentInput::ToolCompleted { .. } | AgentInput::ToolFailed { .. }
                    )
                ));
        if steer_boundary && matches!(next, AgentState::Idle) {
            next = AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            };
        }

        let entering_llm = !matches!(previous, AgentState::AwaitingLlm { .. })
            && matches!(next, AgentState::AwaitingLlm { .. });
        let starting_llm = (entering_llm && !matches!(input, AgentInput::ContinueSubagent { .. }))
            || steer_boundary;
        if starting_llm && budget_stop.is_none() {
            // `get_or_insert_with` rather than an `if let`: entering
            // `AwaitingLlm` always happens inside a prompt turn, so a
            // missing tracker is a bug — and the safe response to that bug
            // is an enforced budget, not a silently unbounded run.
            //
            // The spec is read here, not cached at boot: an agent swapped
            // in between prompt turns brings its own budget, and a cached
            // limit would run the new agent under the old one's.
            let active_time_exhausted = turn.active_time_exhausted();
            let budget = turn.tracker.get_or_insert_with(|| {
                PromptTurnBudgetTracker::new(self.spec().prompt_turn_budget())
            });
            if active_time_exhausted {
                budget_stop = Some((BudgetKind::ActiveTime, Vec::new()));
            } else if turn
                .token_ceiling
                .as_ref()
                .is_some_and(SharedTokenCeiling::is_exhausted)
            {
                budget_stop = Some((BudgetKind::TotalTokens, Vec::new()));
            } else if budget.has_model_request_available() {
                budget.record_model_request();
            } else {
                // Checked before the request is spawned, so the limit is a
                // promise about requests actually sent.
                budget_stop = Some((BudgetKind::ModelRequests, Vec::new()));
            }
        }

        Ok(TransitionPlan {
            next,
            approval_reasons,
            starting_llm,
            steer_boundary,
            budget_stop,
        })
    }

    async fn apply_pending_steers(&self, session_id: &str, turn: &mut TurnState) -> Result<()> {
        let messages = turn
            .pending_steers()
            .map(|request| Message {
                role: Role::User,
                content: request.text.clone(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            })
            .collect::<Vec<_>>();
        self.history_store
            .save_messages(session_id, &messages)
            .await?;
        while let Some(request) = turn.pop_pending_steer() {
            self.emit(AgentEvent::SteerApplied { id: request.id })
                .await?;
        }
        Ok(())
    }

    async fn reject_pending_steers(
        &self,
        turn: &mut TurnState,
        reason: SteerRejection,
    ) -> Result<()> {
        while let Some(request) = turn.pop_pending_steer() {
            self.emit(AgentEvent::SteerRejected {
                id: request.id,
                reason,
            })
            .await?;
        }
        Ok(())
    }

    /// Apply an agent switch that was queued while a turn was in flight.
    ///
    /// Re-resolved rather than replayed from the resolve done at queue time:
    /// the model may have been switched in between, and a stale spec would run
    /// the new agent against the old model's provider and history budget.
    async fn apply_pending_agent(&self, session_id: &str, turn: &mut TurnState) -> Result<()> {
        let Some(agent) = turn.take_pending_agent() else {
            return Ok(());
        };
        let target = AgentSelection::new(agent.clone(), self.selection().model);
        let event = match self.apply_agent_for_session(session_id, target).await {
            Ok(()) => AgentEvent::AgentSwitchAccepted { agent },
            Err(error) => AgentEvent::AgentSwitchRejected {
                agent,
                reason: error.to_string(),
            },
        };
        self.emit(event).await
    }

    /// Emit the batch roster and spawn one tool task per call with its own
    /// resolved grant.
    ///
    /// Shared by batch-wide and per-call approval resolution. The turn must
    /// hold a decision for every call whose `approval_reasons` entry is
    /// `NeedsAsk`; the caller enforces that before synthesizing the
    /// `ExecutingTools` transition.
    async fn dispatch_tool_batch(
        self: &Arc<Self>,
        calls: &[ToolCall],
        approval_reasons: &HashMap<ToolCallId, GrantResolution>,
        decisions: &HashMap<ToolCallId, ApprovalDecision>,
        context: ToolBatchDispatchContext<'_>,
    ) -> Result<()> {
        let ToolBatchDispatchContext {
            session_id,
            issuing_message_id,
            operation_id,
            activity,
            source_usage,
            tool_occurrences,
            tracker,
            tool_handles,
        } = context;
        for call in calls {
            let Some(GrantResolution::NeedsAsk(reason)) = approval_reasons.get(&call.id) else {
                continue;
            };
            let scope = match decisions.get(&call.id) {
                Some(ApprovalDecision::AllowSession) => GrantScope::Session,
                Some(ApprovalDecision::AllowWorkspace) => GrantScope::Workspace {
                    expires_at: SystemTime::now() + WORKSPACE_GRANT_TTL,
                },
                Some(ApprovalDecision::AllowOnce | ApprovalDecision::Deny) | None => continue,
            };

            // The call still runs — the user approved it — but nothing is
            // recorded, so the next one asks again. That is the point: a call
            // the tool cannot describe has no family that can safely be
            // approved along with it.
            let Some(rule) = PermissionRule::from_call(
                call.name.clone(),
                *reason,
                self.tools.grant_key(call),
                scope,
            ) else {
                tracing::info!(
                    tool = %call.name,
                    "approved beyond this call, but the call cannot be described reusably; \
                     later calls will ask again"
                );
                continue;
            };

            match scope {
                GrantScope::Session => self.grants.add_session(rule),
                GrantScope::Workspace { .. } => self.record_workspace_grant(rule).await,
            }
        }

        self.emit(AgentEvent::ToolBatch {
            issuing_message_id,
            calls: calls
                .iter()
                .map(|call| ToolBatchCall {
                    id: call.id.as_str().to_string(),
                    name: call.name.clone(),
                })
                .collect(),
        })
        .await?;
        tracing::debug!(
            batch_size = calls.len(),
            "dispatching tool batch concurrently"
        );
        let mut spawn_calls = || -> Result<()> {
            if let Some(tracker) = tracker.as_mut() {
                tracker.record_dispatched_calls(calls);
            }
            record_source_tool_calls(source_usage, calls.len());
            self.publish_one_run_source_usage();
            for call in calls {
                let grant = match approval_reasons.get(&call.id) {
                    Some(GrantResolution::AutoApproved(_)) => {
                        crate::tools::ExecutionGrant::host_approved()
                    }
                    Some(GrantResolution::NeedsAsk(_)) => match decisions.get(&call.id) {
                        Some(
                            ApprovalDecision::AllowOnce
                            | ApprovalDecision::AllowSession
                            | ApprovalDecision::AllowWorkspace,
                        ) => crate::tools::ExecutionGrant::host_approved(),
                        Some(ApprovalDecision::Deny) | None => {
                            crate::tools::ExecutionGrant::host_denied()
                        }
                    },
                    None => crate::tools::ExecutionGrant::sandboxed(),
                };
                let occurrence = ToolCallOccurrence {
                    parent_session_id: session_id.to_string(),
                    issuing_message_id,
                    call_id: call.id.clone(),
                };
                if let Some(activity) = activity {
                    activity.set_tool_call_active(&occurrence, true);
                }
                tool_occurrences.insert(call.id.clone(), occurrence.clone());
                let handle = AbortOnDropHandle::new(self.spawn_tool_task(
                    session_id,
                    call.clone(),
                    occurrence,
                    operation_id,
                    grant,
                    self.input_tx(),
                ));
                tool_handles.insert(call.id.clone(), handle);
            }
            Ok(())
        };
        let admitted = match &self.one_run {
            Some(mode) => mode.try_admit(spawn_calls),
            None => Some(spawn_calls()),
        };
        match admitted {
            Some(result) => result?,
            None => {
                let usage = tracker
                    .as_ref()
                    .map(|tracker| {
                        tracker.usage_with_active_elapsed(
                            activity
                                .map(OperationActivityHandle::active_elapsed)
                                .unwrap_or_else(|| tracker.active_elapsed(Instant::now())),
                        )
                    })
                    .unwrap_or_default();
                self.finish_one_run_with_usage(ChildTerminalCause::Cancelled, usage, None);
            }
        }
        Ok(())
    }

    /// The single exit for an exhausted budget, shared by every dimension.
    ///
    /// Not an error and not a fault: the prompt turn is over, but the session is
    /// healthy. Unresolved calls are closed as cancelled so the persisted
    /// assistant message keeps a reply for every call it made, a typed
    /// interruption entry records *why* the work stopped (which the model reads
    /// as context on the next turn), and the session lands in `Idle` where a
    /// follow-up prompt starts a fresh budget.
    ///
    /// Ordering matters to frontends: the cancelled `ToolResult`s come first,
    /// so nothing is still rendering as running when `BudgetExhausted` arrives.
    async fn terminate_for_budget(
        &self,
        session_id: &str,
        kind: BudgetKind,
        tracker: &PromptTurnBudgetTracker,
        unresolved: &[ToolCallId],
        usage: crate::agent::BudgetUsage,
    ) -> Result<()> {
        self.finalize_interrupted_prompt_turn(
            session_id,
            unresolved,
            InterruptionCause::BudgetExhausted(kind),
            false,
        )
        .await?;
        self.history_store
            .update_state(session_id, AgentState::Idle)
            .await?;
        tracing::info!(
            budget = kind.as_str(),
            limit = tracker.budget().limit_for(kind),
            model_requests = usage.model_requests,
            tool_calls = usage.tool_calls,
            active_millis = usage.active_millis,
            calls_per_model_request = usage.calls_per_model_request(),
            "prompt turn stopped: budget exhausted"
        );
        self.emit(AgentEvent::BudgetExhausted {
            kind,
            limit: tracker.budget().limit_for(kind),
            usage,
        })
        .await
    }

    async fn finalize_interrupted_prompt_turn(
        &self,
        session_id: &str,
        unresolved: &[ToolCallId],
        cause: InterruptionCause,
        emit_terminal: bool,
    ) -> Result<()> {
        let history = self.history_store.load_history(session_id).await?;
        let names = history
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .map(|call| (call.id.clone(), call.name.clone()))
            .collect::<HashMap<_, _>>();
        let cancelled = self
            .history_store
            .finalize_interruption(session_id, unresolved, cause)
            .await?;
        for id in cancelled {
            self.emit(AgentEvent::ToolResult {
                name: names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string()),
                output: cause.tool_result().to_string(),
                id: id.as_str().to_string(),
                status: ToolStatus::Cancelled,
            })
            .await?;
        }
        if emit_terminal {
            self.emit(AgentEvent::PromptTurnCancelled).await?;
        }
        Ok(())
    }
}

struct ToolBatchDispatchContext<'a> {
    session_id: &'a str,
    issuing_message_id: MessageId,
    operation_id: OperationId,
    activity: Option<&'a OperationActivityHandle>,
    source_usage: &'a Mutex<crate::agent::BudgetUsage>,
    tool_occurrences: &'a mut HashMap<ToolCallId, ToolCallOccurrence>,
    tracker: &'a mut Option<PromptTurnBudgetTracker>,
    tool_handles: &'a mut HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>,
}

#[derive(Clone, Copy)]
pub(super) struct OperationBudgetUsage {
    pub(super) aggregate: crate::agent::BudgetUsage,
    pub(super) root_source: crate::agent::BudgetUsage,
}

impl OperationBudgetUsage {
    fn include_root_source_after(mut self, final_source: crate::agent::BudgetUsage) -> Self {
        self.aggregate.model_requests = self.aggregate.model_requests.saturating_add(
            final_source
                .model_requests
                .saturating_sub(self.root_source.model_requests),
        );
        self.aggregate.tool_calls = self.aggregate.tool_calls.saturating_add(
            final_source
                .tool_calls
                .saturating_sub(self.root_source.tool_calls),
        );
        self.aggregate.reported_input_tokens = self.aggregate.reported_input_tokens.saturating_add(
            final_source
                .reported_input_tokens
                .saturating_sub(self.root_source.reported_input_tokens),
        );
        self.aggregate.reported_output_tokens =
            self.aggregate.reported_output_tokens.saturating_add(
                final_source
                    .reported_output_tokens
                    .saturating_sub(self.root_source.reported_output_tokens),
            );
        self.aggregate.cached_input_tokens = self.aggregate.cached_input_tokens.saturating_add(
            final_source
                .cached_input_tokens
                .saturating_sub(self.root_source.cached_input_tokens),
        );
        self.aggregate.cache_write_tokens = self.aggregate.cache_write_tokens.saturating_add(
            final_source
                .cache_write_tokens
                .saturating_sub(self.root_source.cache_write_tokens),
        );
        self
    }
}

impl AgentRunner {
    async fn unwind_infrastructure_failure(&self, turn: &mut TurnState, error: &AgentError) {
        if matches!(turn.phase, AgentPhase::AwaitingChildren)
            && let Err(event_error) = self.emit(AgentEvent::ChildrenWaitEnded).await
        {
            tracing::warn!(%event_error, "could not publish child-wait end after runner failure");
        }
        if self.one_run.is_some() {
            self.close_child_admission();
        } else if let Err(cleanup_error) = self.finalize_owned_operation(turn).await {
            tracing::error!(
                %cleanup_error,
                error = %error,
                "owned operation cleanup failed after runner infrastructure error"
            );
        }
        turn.halt("runner infrastructure failed").await;
        if self.one_run.is_none() {
            self.execution_context.mutations().settle().await;
        }
    }

    async fn expire_budget(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        state: &AgentState,
        input_rx: &mut mpsc::Receiver<AgentInput>,
        kind: BudgetKind,
    ) -> Result<()> {
        let exhausted = match kind {
            BudgetKind::ActiveTime => turn.active_time_exhausted(),
            BudgetKind::TotalTokens => turn
                .token_ceiling
                .as_ref()
                .is_some_and(SharedTokenCeiling::is_exhausted),
            BudgetKind::ModelRequests | BudgetKind::NoProgress => false,
        };
        if !exhausted {
            return Ok(());
        }
        if matches!(state, AgentState::AwaitingChildren) {
            self.emit(AgentEvent::ChildrenWaitEnded).await?;
        }
        let operation_usage = if self.one_run.is_none() {
            self.finalize_owned_operation(turn).await?
        } else {
            None
        };
        if self.one_run.is_some() {
            self.close_child_admission();
        }
        // Preempt whatever is running. The LLM task saves its partial
        // text during the join inside this call, so the history is
        // already coherent by the time the prompt turn is finalized
        // below.
        let reason = match kind {
            BudgetKind::ActiveTime => "active-time budget exhausted",
            BudgetKind::TotalTokens => "shared token budget exhausted",
            BudgetKind::ModelRequests | BudgetKind::NoProgress => "prompt-turn budget exhausted",
        };
        turn.halt(reason).await;
        if self.one_run.is_none() {
            self.execution_context.mutations().settle().await;
        }
        // The completion and cancellation events those tasks just
        // produced describe a prompt turn that is already over.
        // Delivering them would emit a second terminal event or walk
        // the FSM back out of `Idle`. External control inputs are a
        // different matter and are kept: a `ShutdownRequested` that
        // arrived while this cleanup was running is the host asking to
        // exit, and dropping it leaves the actor idle forever with its
        // owner waiting on a join that never completes.
        let rejected = turn.drain_prompt_turn_inputs(input_rx, reason);
        self.reject_drained_prompt_inputs(rejected, SteerRejection::PromptTurnTerminated)
            .await?;
        self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
            .await?;
        let unresolved = unresolved_calls(state);
        if self.one_run.is_some() {
            self.finish_one_run(turn, ChildTerminalCause::BudgetExhausted(kind), true);
            turn.tracker = None;
        } else if let Some(spent) = turn.tracker.take() {
            let usage = operation_usage
                .map(|snapshot| {
                    snapshot
                        .include_root_source_after(turn.source_usage_snapshot())
                        .aggregate
                })
                .unwrap_or_else(|| spent.usage(Instant::now()));
            self.terminate_for_budget(session_id, kind, &spent, &unresolved, usage)
                .await?;
        }
        turn.set_phase(AgentState::Idle);
        turn.clear_approval_decisions();
        self.apply_pending_agent(session_id, turn).await?;
        Ok(())
    }

    fn child_approval_decisions(
        &self,
        turn: &mut TurnState,
        state: &AgentState,
        operation: OperationId,
        request_id: &ToolCallId,
        decisions: &[(ToolCallId, ApprovalDecision)],
    ) -> Result<crate::tools::subagent::ApprovalRouteOutcome> {
        use crate::tools::subagent::ApprovalRouteOutcome;

        let live_child = self
            .one_run
            .as_ref()
            .is_some_and(|mode| mode.actor_operation == operation && !mode.is_closed());
        let AgentState::AwaitingApproval {
            request_id: active_request,
            approval_reasons,
            ..
        } = state
        else {
            return Ok(ApprovalRouteOutcome::AlreadyResolved);
        };
        if !live_child || turn.operation_id != Some(operation) || active_request != request_id {
            return Ok(ApprovalRouteOutcome::AlreadyResolved);
        }

        let required = approval_reasons
            .iter()
            .filter_map(|(id, reason)| {
                matches!(reason, GrantResolution::NeedsAsk(_)).then_some(id.clone())
            })
            .collect::<HashSet<_>>();
        let provided = decisions
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<HashSet<_>>();
        if decisions.len() != provided.len() || provided != required {
            return Err(AgentError::Failure(
                "child approval decisions must match every pending call exactly".to_string(),
            ));
        }
        turn.clear_approval_decisions();
        turn.approval_decisions.extend(decisions.iter().cloned());
        Ok(ApprovalRouteOutcome::Applied)
    }

    fn child_approval_withdrawal(
        &self,
        turn: &mut TurnState,
        state: &AgentState,
        operation: OperationId,
        request_id: &ToolCallId,
    ) -> Result<crate::tools::subagent::ApprovalRouteOutcome> {
        use crate::tools::subagent::ApprovalRouteOutcome;

        let live_child = self
            .one_run
            .as_ref()
            .is_some_and(|mode| mode.actor_operation == operation && !mode.is_closed());
        let AgentState::AwaitingApproval {
            request_id: active_request,
            calls,
            approval_reasons,
        } = state
        else {
            return Ok(ApprovalRouteOutcome::AlreadyResolved);
        };
        if !live_child || turn.operation_id != Some(operation) || active_request != request_id {
            return Ok(ApprovalRouteOutcome::AlreadyResolved);
        }
        turn.clear_approval_decisions();
        for call in calls {
            if matches!(
                approval_reasons.get(&call.id),
                Some(GrantResolution::NeedsAsk(_))
            ) {
                turn.approval_decisions
                    .insert(call.id.clone(), ApprovalDecision::Deny);
            }
        }
        Ok(ApprovalRouteOutcome::Withdrawn)
    }

    pub(super) async fn reject_drained_prompt_inputs(
        &self,
        inputs: Vec<AgentInput>,
        reason: SteerRejection,
    ) -> Result<()> {
        for input in inputs {
            match input {
                AgentInput::Steer(request) => {
                    self.emit(AgentEvent::SteerRejected {
                        id: request.id,
                        reason,
                    })
                    .await?;
                }
                AgentInput::SubagentSteer { operation, ack, .. } => {
                    if ack.send(SubagentSteerAck::Rejected(reason)).is_err() {
                        tracing::debug!(%operation, ?reason, "subagent steer acknowledgement receiver ended during cleanup");
                    }
                }
                AgentInput::ContinueSubagent { request, mut ack } => {
                    let error = AgentError::Failure(format!(
                        "cannot continue subagent {} because the parent turn ended",
                        request.id().as_str()
                    ));
                    if let Some(ack) = ack.take()
                        && ack.send(Err(error)).is_err()
                    {
                        tracing::debug!(subagent_id = %request.id().as_str(), "continuation admission receiver ended during cleanup");
                    }
                }
                AgentInput::SubagentApprovalResolved { operation, ack, .. }
                | AgentInput::SubagentApprovalWithdrawn { operation, ack, .. } => {
                    if let Some(ack) = ack
                        && ack
                            .send(Ok(
                                crate::tools::subagent::ApprovalRouteOutcome::AlreadyResolved,
                            ))
                            .is_err()
                    {
                        tracing::debug!(%operation, "child approval acknowledgement receiver ended during cleanup");
                    }
                }
                AgentInput::SubagentActivityChanged {
                    operation,
                    revision,
                } => {
                    tracing::debug!(%operation, revision, "discarded stale activity wake during operation cleanup");
                }
                AgentInput::Prompt(_)
                | AgentInput::CancelRequested
                | AgentInput::ShutdownRequested
                | AgentInput::ApprovalResolved { .. }
                | AgentInput::ApprovalCallResolved { .. }
                | AgentInput::AgentSwitchRequested { .. }
                | AgentInput::StreamingStarted
                | AgentInput::ReasoningStarted
                | AgentInput::LlmCompleted { .. }
                | AgentInput::ContinueAfterChildren { .. }
                | AgentInput::CompleteAfterChildren { .. }
                | AgentInput::CompactionStarted { .. }
                | AgentInput::CompactionFinished { .. }
                | AgentInput::LlmFailed(_)
                | AgentInput::LlmCancelled
                | AgentInput::ToolCompleted { .. }
                | AgentInput::ToolFailed { .. }
                | AgentInput::ToolTaskFailed { .. } => {
                    tracing::error!("cleanup rejection received a non-message input");
                    return Err(AgentError::Failure(
                        "cleanup rejection received a non-message input".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }

    async fn emit_root_final_answer(
        &self,
        response: &str,
        produced_text: bool,
        stop_reason: Option<StopReason>,
    ) -> Result<()> {
        if produced_text {
            self.emit(AgentEvent::PromptTurnComplete {
                response: response.to_string(),
            })
            .await?;
            return Ok(());
        }
        match stop_reason {
            None => {
                self.emit(AgentEvent::Error(
                    "stream ended without a reply".to_string(),
                ))
                .await?;
            }
            Some(StopReason::MaxTokens) => {
                self.emit(AgentEvent::Notice("reply truncated".to_string()))
                    .await?;
            }
            Some(_) => {
                self.emit(AgentEvent::Notice(
                    "the model request ended without a reply".to_string(),
                ))
                .await?;
            }
        }
        Ok(())
    }

    async fn finalize_owned_operation(
        &self,
        turn: &TurnState,
    ) -> Result<Option<OperationBudgetUsage>> {
        self.finalize_owned_operation_with_notice(turn, false).await
    }

    async fn finalize_owned_operation_with_notice(
        &self,
        turn: &TurnState,
        normal_completion: bool,
    ) -> Result<Option<OperationBudgetUsage>> {
        if self.one_run.is_some() {
            return Ok(turn.operation_budget_usage());
        }
        let Some(operation) = turn.operation_id else {
            return Ok(turn.operation_budget_usage());
        };
        let runtime = self
            .subagent_runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(runtime) = runtime {
            let report = runtime.cleanup().close_and_cancel(operation).await;
            let usage = turn.operation_budget_usage();
            if let Some(activity) = &turn.activity {
                activity.finish();
            }
            runtime.finish_operation(operation);
            if normal_completion {
                let finalized = report
                    .children
                    .iter()
                    .filter(|child| {
                        matches!(
                            &child.outcome,
                            crate::tools::subagent::ChildCleanupOutcome::Finalized
                        )
                    })
                    .count();
                if finalized > 0
                    && let Err(error) = self
                        .emit(AgentEvent::Progress(format!(
                            "Stopped {finalized} remaining {} as this turn ended.",
                            if finalized == 1 {
                                "subagent"
                            } else {
                                "subagents"
                            }
                        )))
                        .await
                {
                    tracing::warn!(%error, finalized, "could not publish normal child cleanup status");
                }
            }
            for child in report.children.iter().filter(|child| {
                !matches!(
                    &child.outcome,
                    crate::tools::subagent::ChildCleanupOutcome::Finalized
                )
            }) {
                if let Err(error) = self
                    .emit(AgentEvent::Progress(format!(
                        "delegated child {} cleanup is incomplete",
                        child.id
                    )))
                    .await
                {
                    tracing::warn!(%error, child = %child.id, "could not publish child cleanup status");
                }
            }
            return Ok(usage);
        }
        let usage = turn.operation_budget_usage();
        if let Some(activity) = &turn.activity {
            activity.finish();
        }
        Ok(usage)
    }
}
