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
use super::turn::{LlmTask, TurnState, Wake, unresolved_calls};
use crate::agent::budget::{BudgetKind, PromptTurnBudgetTracker};
use crate::agent::fsm::transition;
use crate::agent::protocol::{
    AgentEvent, AgentInput, AgentState, ApprovalCall, ApprovalDecision, LlmPhase, SteerRejection,
    ToolBatchCall, ToolStatus, WORKSPACE_GRANT_TTL,
};
use crate::agent::{AgentError, Result};
use crate::history::{InterruptionCause, Message, Role};
use crate::providers::{StopReason, ToolCall, ToolCallId};
use crate::store::HistoryStore as _;
use crate::tools::{GrantResolution, GrantScope, PermissionRule};

enum ControlDisposition {
    Handled,
    Shutdown,
    Protocol,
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
        tracing::info!(
            "--- BOOTING THE AGENT ACTOR LOOP ({}) ---",
            self.spec().name()
        );
        self.validate_configuration()?;
        // Before the first prompt can be accepted, so a call in the opening
        // turn is measured against grants the user already gave.
        self.load_workspace_grants().await;

        // The live FSM state, bootstrapped from the store.
        let persisted_state = self.history_store.get_state(session_id).await?;
        let state = match persisted_state {
            state @ (AgentState::AwaitingLlm { .. }
            | AgentState::AwaitingApproval { .. }
            | AgentState::ExecutingTools { .. }) => {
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

        loop {
            let state = turn.snapshot();
            let input = match turn.next_wake(&mut input_rx).await {
                Wake::ChannelClosed => break,
                Wake::Deadline => None,
                Wake::Input(input) => Some(*input),
            };

            let Some(input) = input else {
                self.expire_active_time(session_id, &mut turn, &state, &mut input_rx)
                    .await?;
                continue;
            };
            match self
                .handle_control(session_id, &mut turn, &state, &input, &mut input_rx)
                .await?
            {
                ControlDisposition::Shutdown => break,
                ControlDisposition::Handled => continue,
                ControlDisposition::Protocol => {}
            }

            self.process_protocol(session_id, &mut turn, state, input)
                .await?;
        }

        turn.abort_all();
        tracing::info!("--- AGENT ACTOR LOOP SHUT DOWN ---");
        Ok(())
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
        if matches!(input, AgentInput::Prompt(_))
            && turn.has_unreconciled()
            && let Err(error) = self.settle_unreconciled(session_id, turn).await
        {
            self.emit(AgentEvent::Error(format!(
                "cannot start a new prompt turn: the previous turn left tool calls \
                 unanswered and they still cannot be closed ({error}). Restarting \
                 pluto will reconcile them."
            )))
            .await?;
            return Ok(());
        }
        if let AgentInput::Prompt(text) = &input
            && matches!(state, AgentState::Idle | AgentState::Faulted(_))
        {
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
            turn.begin_prompt_turn(PromptTurnBudgetTracker::new(
                self.spec().prompt_turn_budget(),
            ));
            self.record_prompt(session_id, text).await?;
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
            self.emit(AgentEvent::Error(message.clone())).await?;
            input = AgentInput::LlmFailed(AgentError::Failure(message));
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
            let (stop, decision_result) = turn.reserve_compaction_budget(*reserved_tokens);
            compaction_budget_stop = stop;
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

        if let AgentInput::CompactionFinished { continue_turn, .. } = &mut input
            && let Some(reply) = continue_turn.take()
            && reply.send(budget_stop.is_none()).is_err()
        {
            tracing::debug!("summarization worker ended before its continuation decision");
        }

        if let Some((kind, unresolved)) = budget_stop {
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
            if let Some(spent) = turn.take_tracker() {
                self.terminate_for_budget(session_id, kind, &spent, &unresolved)
                    .await?;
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

        if discriminant(&state) != discriminant(&next) {
            self.history_store
                .update_state(session_id, next.clone())
                .await?;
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
            | AgentInput::Steer(_)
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
        let plan = TransitionPlan {
            next,
            approval_reasons,
            starting_llm,
            steer_boundary,
            budget_stop: None,
        };
        self.dispatch_transition(session_id, turn, &previous, &plan, &input)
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

        // Stop every sibling before reconciling the batch, otherwise a late
        // sibling result could make the durable history look partially
        // successful while the frontend has already been told the turn
        // faulted.
        turn.halt("tool task failed").await;
        // Aborting a tool task says nothing about the blocking worker it
        // spawned: `spawn_blocking` closures run to completion.
        self.execution_context.mutations().settle().await;
        self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
            .await?;
        // The results and cancellations those tasks just produced describe a
        // prompt turn that is already over; delivering them would walk the FSM
        // back out of `Faulted`.
        turn.drain_prompt_turn_inputs(input_rx, "tool task failure");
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

    async fn expire_active_time(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        state: &AgentState,
        input_rx: &mut mpsc::Receiver<AgentInput>,
    ) -> Result<()> {
        // Preempt whatever is running. The LLM task saves its partial
        // text during the join inside this call, so the history is
        // already coherent by the time the prompt turn is finalized
        // below.
        turn.halt("active-time budget exhausted").await;
        self.execution_context.mutations().settle().await;
        // The completion and cancellation events those tasks just
        // produced describe a prompt turn that is already over.
        // Delivering them would emit a second terminal event or walk
        // the FSM back out of `Idle`. External control inputs are a
        // different matter and are kept: a `ShutdownRequested` that
        // arrived while this cleanup was running is the host asking to
        // exit, and dropping it leaves the actor idle forever with its
        // owner waiting on a join that never completes.
        turn.drain_prompt_turn_inputs(input_rx, "the active-time deadline");
        self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
            .await?;
        let unresolved = unresolved_calls(state);
        if let Some(spent) = turn.take_tracker() {
            self.terminate_for_budget(session_id, BudgetKind::ActiveTime, &spent, &unresolved)
                .await?;
        }
        turn.set_phase(AgentState::Idle);
        turn.finish_prompt_turn();
        self.apply_pending_agent(session_id, turn).await?;
        Ok(())
    }

    async fn handle_control(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        state: &AgentState,
        input: &AgentInput,
        input_rx: &mut mpsc::Receiver<AgentInput>,
    ) -> Result<ControlDisposition> {
        // Intercepted ahead of the FSM for the same reason cancellation is:
        // the recovery is a whole sequence of side effects — halt siblings,
        // reconcile history, fault the turn — and the FSM only names the
        // resulting state.
        if let AgentInput::ToolTaskFailed { id, error } = input {
            self.fault_prompt_turn(session_id, turn, state, id, error, input_rx)
                .await?;
            return Ok(ControlDisposition::Handled);
        }

        // Intercepted ahead of the FSM: a switch is not a protocol input,
        // it changes no state, and it must not be able to interrupt a turn.
        if let AgentInput::AgentSwitchRequested { agent } = input {
            let agent = agent.clone();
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
            let request = request.clone();
            let active_turn = !matches!(state, AgentState::Idle | AgentState::Faulted(_));
            if let Some(reason) = turn.steer_rejection(active_turn, &request) {
                self.emit(AgentEvent::SteerRejected {
                    id: request.id,
                    reason,
                })
                .await?;
            } else {
                let id = turn.push_steer(request);
                self.emit(AgentEvent::SteerQueued { id }).await?;
            }
            return Ok(ControlDisposition::Handled);
        }

        if matches!(input, AgentInput::ShutdownRequested) {
            self.reject_pending_steers(turn, SteerRejection::PromptTurnTerminated)
                .await?;
            turn.halt("shutting down").await;
            self.execution_context.mutations().settle().await;
            // One more attempt while the process is still alive. Failing again
            // is not fatal: the persisted state is still `ExecutingTools`, so
            // the next `History::resume` reconciles it.
            if turn.has_unreconciled()
                && let Err(error) = self.settle_unreconciled(session_id, turn).await
            {
                tracing::warn!(
                    session_id,
                    %error,
                    "shutting down with tool calls still unreconciled; \
                     the next resume will close them"
                );
            }
            if matches!(
                state,
                AgentState::AwaitingLlm { .. }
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

        if matches!(input, AgentInput::CancelRequested) {
            if matches!(state, AgentState::Idle | AgentState::Faulted(_)) {
                return Ok(ControlDisposition::Handled);
            }
            turn.halt("cancelling").await;
            // Aborting a tool task says nothing about the blocking worker it
            // spawned: `spawn_blocking` closures run to completion. Waiting
            // here is what stops the composer coming back while a rename is
            // still to happen.
            self.execution_context.mutations().settle().await;
            self.reject_pending_steers(turn, SteerRejection::PromptTurnCancelled)
                .await?;
            // Inputs accepted while cancellation was unacknowledged belong
            // to the cancelled prompt turn. In particular, a prompt queued
            // behind CancelRequested must not spring to life after the
            // join changes the state to Idle. Shutdown and agent switches
            // are not part of that prompt turn and survive.
            turn.drain_prompt_turn_inputs(input_rx, "cancellation");
            let unresolved = unresolved_calls(state);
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

        Ok(ControlDisposition::Protocol)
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
            let request_id = calls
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
                })?;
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

        Ok((next, approval_reasons))
    }

    async fn dispatch_transition(
        self: &Arc<Self>,
        session_id: &str,
        turn: &mut TurnState,
        previous: &AgentState,
        plan: &TransitionPlan,
        input: &AgentInput,
    ) -> Result<()> {
        let TransitionPlan {
            next,
            approval_reasons,
            starting_llm,
            ..
        } = plan;
        let starting_llm = *starting_llm;
        match (previous, next, input) {
            (
                _,
                AgentState::AwaitingLlm { .. },
                AgentInput::Prompt(_)
                | AgentInput::LlmCompleted { .. }
                | AgentInput::ToolCompleted { .. }
                | AgentInput::ToolFailed { .. },
            ) if starting_llm => {
                let token = CancellationToken::new();
                let model_silence_timeout = turn.model_silence_timeout().ok_or_else(|| {
                    AgentError::Failure(
                        "model request started without a prompt-turn budget".to_string(),
                    )
                })?;
                let attempts = Arc::new(AtomicU32::new(0));
                let handle = AbortOnDropHandle::new(self.spawn_llm_task(
                    session_id,
                    self.input_tx(),
                    token.clone(),
                    model_silence_timeout,
                    Arc::clone(&attempts),
                ));
                turn.set_llm_task(LlmTask::new(token, handle, attempts));
            }
            (
                AgentState::AwaitingLlm { .. },
                AgentState::ExecutingTools { .. },
                AgentInput::LlmCompleted { calls, .. },
            ) => {
                // Announce the whole batch before spawning any of it: this
                // is the only point where the roster is known ahead of the
                // tasks that would race to report themselves.
                self.emit(AgentEvent::ToolBatch {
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
                turn.record_dispatched_calls(calls);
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
                    let handle = AbortOnDropHandle::new(self.spawn_tool_task(
                        session_id,
                        call.clone(),
                        grant,
                        self.input_tx(),
                    ));
                    turn.insert_tool(call.id.clone(), handle)?;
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
                self.emit(AgentEvent::ApprovalRequested {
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
                self.dispatch_tool_batch(session_id, calls, approval_reasons, turn)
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
                },
            ) if request_id == resolved_id => {
                self.dispatch_tool_batch(session_id, calls, approval_reasons, turn)
                    .await?;
            }
            (
                _,
                AgentState::Idle,
                AgentInput::LlmCompleted {
                    calls,
                    stop_reason,
                    produced_text,
                    response,
                    // Already folded into the tracker above; this arm only
                    // decides how a reply-less turn is announced.
                    usage: _,
                },
            ) if calls.is_empty() => {
                if *produced_text {
                    // A turn that answered is healthy and ends silently.
                    // Whether tools ran is deliberately not part of this
                    // decision: a turn that dispatched tools and then
                    // closed on reasoning alone still leaves the user
                    // without a reply, and cemented tool rails above a
                    // silent end read as a turn that is still thinking.
                    self.emit(AgentEvent::PromptTurnComplete {
                        response: response.clone(),
                    })
                    .await?;
                } else {
                    match stop_reason {
                        // The provider closed the stream without a `Done`
                        // event. An empty live region is byte-identical to
                        // a hung UI, so this is a failure, not a pass.
                        None => {
                            self.emit(AgentEvent::Error(
                                "stream ended without a reply".to_string(),
                            ))
                            .await?;
                        }
                        // The turn hit its token budget before producing
                        // text: real but not a crash.
                        Some(StopReason::MaxTokens) => {
                            self.emit(AgentEvent::Notice("reply truncated".to_string()))
                                .await?;
                        }
                        // A normal `EndTurn` (or any other terminal reason)
                        // with nothing to show — e.g. a model that streamed
                        // only reasoning and stopped. Worded as an event
                        // rather than as an absence: this notice is the
                        // only thing telling the user the turn is over, and
                        // after tool calls the alternative reading is that
                        // it is still working.
                        Some(_) => {
                            self.emit(AgentEvent::Notice(
                                "the model request ended without a reply".to_string(),
                            ))
                            .await?;
                        }
                    }
                }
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
            if let Some(warning) = turn.record_auxiliary_usage(*reserved_tokens, usage.as_ref()) {
                self.emit(AgentEvent::BudgetWarning(warning)).await?;
            }
            if let Some(kind) = turn.auxiliary_budget_stop() {
                budget_stop = Some((kind, Vec::new()));
            }
        }

        if let AgentInput::LlmCompleted { usage, calls, .. } = input {
            if let Some(warning) = turn.record_model_usage(usage.as_ref()) {
                self.emit(AgentEvent::BudgetWarning(warning)).await?;
            }
            if let Some(stop) = turn.model_budget_stop(calls) {
                budget_stop = Some(stop);
            }
            if budget_stop.is_none()
                && let Some(warning) = turn.no_progress_warning()
            {
                self.emit(AgentEvent::BudgetWarning(warning)).await?;
            }
        }

        let steer_boundary = turn.has_pending_steers()
            && (matches!((previous, &next, input),
                (AgentState::AwaitingLlm { .. }, AgentState::Idle, AgentInput::LlmCompleted { calls, .. }) if calls.is_empty())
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
        let starting_llm = entering_llm || steer_boundary;
        if starting_llm
            && budget_stop.is_none()
            && let Some(kind) = turn.begin_model_request(self.spec().prompt_turn_budget())
        {
            budget_stop = Some((kind, Vec::new()));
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
        session_id: &str,
        calls: &[ToolCall],
        approval_reasons: &HashMap<ToolCallId, GrantResolution>,
        turn: &mut TurnState,
    ) -> Result<()> {
        turn.ensure_tool_phase()?;
        for call in calls {
            let Some(GrantResolution::NeedsAsk(reason)) = approval_reasons.get(&call.id) else {
                continue;
            };
            let scope = match turn.approval_decision(&call.id) {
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
                GrantScope::Session => self
                    .session_grants
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(rule),
                GrantScope::Workspace { .. } => self.record_workspace_grant(rule).await,
            }
        }

        self.emit(AgentEvent::ToolBatch {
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
        turn.record_dispatched_calls(calls);
        for call in calls {
            let grant = match approval_reasons.get(&call.id) {
                Some(GrantResolution::AutoApproved(_)) => {
                    crate::tools::ExecutionGrant::host_approved()
                }
                Some(GrantResolution::NeedsAsk(_)) => match turn.approval_decision(&call.id) {
                    // Every allowing decision runs this call; they differ only
                    // in what was recorded above, not in what happens now.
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
            let handle = AbortOnDropHandle::new(self.spawn_tool_task(
                session_id,
                call.clone(),
                grant,
                self.input_tx(),
            ));
            turn.insert_tool(call.id.clone(), handle)?;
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
        let usage = tracker.usage(Instant::now());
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
