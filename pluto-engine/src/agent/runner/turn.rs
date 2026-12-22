use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::agent::budget::{BudgetKind, BudgetWarning, PromptTurnBudget, PromptTurnBudgetTracker};
use crate::agent::protocol::{
    AgentInput, AgentPhase, AgentState, ApprovalDecision, CompactionBudgetDecision,
    MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId, SteerRejection, SteerRequest,
};
use crate::agent::{AgentError, Result};
use crate::providers::{TokenUsage, ToolCall, ToolCallId};

type ToolTasks = HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>;

pub(super) struct LlmTask {
    cancel: CancellationToken,
    handle: AbortOnDropHandle<Result<()>>,
    /// Provider requests the task has made, written by the task and read by
    /// the actor when it reports a failure. Shared rather than carried on
    /// `AgentInput::LlmFailed` so the protocol, and the persisted fault text,
    /// stay as they were.
    attempts: Arc<AtomicU32>,
}

impl LlmTask {
    pub(super) fn new(
        cancel: CancellationToken,
        handle: AbortOnDropHandle<Result<()>>,
        attempts: Arc<AtomicU32>,
    ) -> Self {
        Self {
            cancel,
            handle,
            attempts,
        }
    }
}

/// Pending user steers for the active prompt turn.
///
/// The deduplication ids, byte accounting, and queue must stay in sync; keeping
/// them behind one boundary makes that an invariant rather than three fields
/// every call site has to remember to update together.
#[derive(Default)]
struct SteerQueue {
    pending: VecDeque<SteerRequest>,
    ids: HashSet<SteerId>,
    bytes: usize,
}

impl SteerQueue {
    fn clear_ids(&mut self) {
        self.ids.clear();
    }

    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    fn rejection(&self, active_turn: bool, request: &SteerRequest) -> Option<SteerRejection> {
        if !active_turn {
            Some(SteerRejection::NoActivePromptTurn)
        } else if self.ids.contains(&request.id) {
            Some(SteerRejection::DuplicateId)
        } else if self.pending.len() >= MAX_PENDING_STEERS {
            Some(SteerRejection::QueueLimit)
        } else if self.bytes.saturating_add(request.text.len()) > MAX_PENDING_STEER_BYTES {
            Some(SteerRejection::ByteLimit)
        } else {
            None
        }
    }

    fn push(&mut self, request: SteerRequest) -> SteerId {
        let id = request.id.clone();
        self.bytes += request.text.len();
        self.ids.insert(id.clone());
        self.pending.push_back(request);
        id
    }

    fn pop(&mut self) -> Option<SteerRequest> {
        let request = self.pending.pop_front()?;
        self.bytes = self.bytes.saturating_sub(request.text.len());
        Some(request)
    }

    fn iter(&self) -> impl Iterator<Item = &SteerRequest> + '_ {
        self.pending.iter()
    }
}

/// Actor-owned state. Only `ExecutingTools` owns tool tasks; persisted pending
/// IDs are a projection of that map, never a second live collection.
pub(super) struct TurnState {
    phase: AgentPhase<ToolTasks>,
    tracker: Option<PromptTurnBudgetTracker>,
    approval_decisions: HashMap<ToolCallId, ApprovalDecision>,
    llm_task: Option<LlmTask>,
    pending_agent: Option<String>,
    steers: SteerQueue,
    deferred: VecDeque<AgentInput>,
    /// Calls whose cancellation records could not be written, and which the
    /// durable state therefore still lists as pending.
    ///
    /// Non-empty means the persisted state is deliberately *not* `Faulted`:
    /// `History::resume` reconciles `ExecutingTools` and skips `Faulted`, so
    /// recording the fault before the records land is what makes an unanswered
    /// tool call permanent. Retried before this session does anything else that
    /// would overwrite the state it is relying on.
    unreconciled: Vec<ToolCallId>,
}

impl TurnState {
    pub(super) fn new(state: AgentState) -> Self {
        let mut turn = Self {
            phase: AgentPhase::Idle,
            tracker: None,
            approval_decisions: HashMap::new(),
            llm_task: None,
            pending_agent: None,
            steers: SteerQueue::default(),
            deferred: VecDeque::new(),
            unreconciled: Vec::new(),
        };
        turn.set_phase(state);
        turn
    }

    pub(super) async fn next_wake(&mut self, input_rx: &mut mpsc::Receiver<AgentInput>) -> Wake {
        // Approval waiting is user time, excluded from the active-work budget.
        let active = matches!(
            self.phase,
            AgentPhase::AwaitingLlm { .. } | AgentPhase::ExecutingTools { .. }
        );
        let deadline = self.tracker.as_mut().and_then(|budget| {
            budget.set_active(active, Instant::now());
            budget.active_deadline()
        });
        let wake = match self.deferred.pop_front() {
            Some(input) => Wake::Input(Box::new(input)),
            None => next_wake(input_rx, deadline).await,
        };
        // Biased input polling must not let continuous internal traffic defer
        // an expired deadline. Only external control inputs preempt it.
        match wake {
            Wake::Input(input)
                if deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    && !preempts_budget(&input) =>
            {
                Wake::Deadline
            }
            wake => wake,
        }
    }

    pub(super) fn snapshot(&self) -> AgentState {
        match &self.phase {
            AgentPhase::Idle => AgentPhase::Idle,
            AgentPhase::Faulted(error) => AgentPhase::Faulted(error.clone()),
            AgentPhase::AwaitingLlm { phase } => AgentPhase::AwaitingLlm { phase: *phase },
            AgentPhase::AwaitingApproval {
                request_id,
                calls,
                approval_reasons,
            } => AgentPhase::AwaitingApproval {
                request_id: request_id.clone(),
                calls: calls.clone(),
                approval_reasons: approval_reasons.clone(),
            },
            AgentPhase::ExecutingTools { pending } => AgentPhase::ExecutingTools {
                pending: pending.keys().cloned().collect(),
            },
        }
    }

    pub(super) fn set_phase(&mut self, state: AgentState) {
        let mut tasks = self.take_tools();
        self.phase = match state {
            AgentPhase::Idle => AgentPhase::Idle,
            AgentPhase::Faulted(error) => AgentPhase::Faulted(error),
            AgentPhase::AwaitingLlm { phase } => AgentPhase::AwaitingLlm { phase },
            AgentPhase::AwaitingApproval {
                request_id,
                calls,
                approval_reasons,
            } => AgentPhase::AwaitingApproval {
                request_id,
                calls,
                approval_reasons,
            },
            AgentPhase::ExecutingTools { pending } => {
                tasks.retain(|id, _| pending.contains(id));
                AgentPhase::ExecutingTools { pending: tasks }
            }
        };
    }

    fn tools_mut(phase: &mut AgentPhase<ToolTasks>) -> Result<&mut ToolTasks> {
        match phase {
            AgentPhase::ExecutingTools { pending } => Ok(pending),
            AgentPhase::Idle
            | AgentPhase::Faulted(_)
            | AgentPhase::AwaitingLlm { .. }
            | AgentPhase::AwaitingApproval { .. } => Err(AgentError::Failure(
                "tool dispatch outside the executing phase".to_string(),
            )),
        }
    }

    pub(super) fn ensure_tool_phase(&self) -> Result<()> {
        if matches!(self.phase, AgentPhase::ExecutingTools { .. }) {
            Ok(())
        } else {
            Err(AgentError::Failure(
                "tool dispatch outside the executing phase".to_string(),
            ))
        }
    }

    pub(super) fn insert_tool(
        &mut self,
        id: ToolCallId,
        handle: AbortOnDropHandle<Result<()>>,
    ) -> Result<()> {
        Self::tools_mut(&mut self.phase)?.insert(id, handle);
        Ok(())
    }

    fn take_tools(&mut self) -> ToolTasks {
        match &mut self.phase {
            AgentPhase::ExecutingTools { pending } => std::mem::take(pending),
            AgentPhase::Idle
            | AgentPhase::Faulted(_)
            | AgentPhase::AwaitingLlm { .. }
            | AgentPhase::AwaitingApproval { .. } => HashMap::new(),
        }
    }

    pub(super) fn remove_tool(&mut self, id: &ToolCallId) {
        if let AgentPhase::ExecutingTools { pending } = &mut self.phase {
            pending.remove(id);
        }
    }

    pub(super) async fn halt(&mut self, reason: &str) {
        let mut tasks = self.take_tools();
        halt_background_work(&mut self.llm_task, &mut tasks, reason).await;
    }

    /// Stop every remaining background task when the actor loop exits.
    pub(super) fn abort_all(&mut self) {
        if let Some(task) = self.llm_task.take() {
            task.cancel.cancel();
            task.handle.abort();
        }
        for (_, handle) in self.take_tools() {
            handle.abort();
        }
    }

    /// Start a fresh prompt turn's budget and steer-dedup scope.
    pub(super) fn begin_prompt_turn(&mut self, tracker: PromptTurnBudgetTracker) {
        self.steers.clear_ids();
        self.tracker = Some(tracker);
    }

    /// Clear the turn's budget and approval state at a terminal boundary.
    pub(super) fn finish_prompt_turn(&mut self) {
        self.tracker = None;
        self.approval_decisions.clear();
    }

    pub(super) fn take_tracker(&mut self) -> Option<PromptTurnBudgetTracker> {
        self.tracker.take()
    }

    /// Reserve an auxiliary (summarization) request against the prompt-turn
    /// budget, or report why the turn must stop.
    pub(super) fn reserve_compaction_budget(
        &mut self,
        reserved_tokens: u64,
    ) -> (Option<BudgetKind>, CompactionBudgetDecision) {
        let Some(budget) = self.tracker.as_mut() else {
            let kind = BudgetKind::ModelRequests;
            return (Some(kind), CompactionBudgetDecision::StopTurn(kind));
        };
        if budget.active_time_exhausted(Instant::now()) {
            let kind = BudgetKind::ActiveTime;
            return (Some(kind), CompactionBudgetDecision::StopTurn(kind));
        }
        (
            None,
            budget.reserve_auxiliary_request(reserved_tokens).map_or(
                CompactionBudgetDecision::Proceed,
                CompactionBudgetDecision::Declined,
            ),
        )
    }

    pub(super) fn record_tool_outcome(&mut self, id: &ToolCallId, succeeded: bool) {
        if let Some(budget) = self.tracker.as_mut() {
            budget.record_tool_outcome(id, succeeded);
        }
    }

    pub(super) fn record_auxiliary_usage(
        &mut self,
        reservation: u64,
        usage: Option<&TokenUsage>,
    ) -> Option<BudgetWarning> {
        self.tracker
            .as_mut()?
            .record_auxiliary_usage(reservation, usage)
    }

    pub(super) fn auxiliary_budget_stop(&self) -> Option<BudgetKind> {
        let budget = self.tracker.as_ref()?;
        if budget.active_time_exhausted(Instant::now()) {
            Some(BudgetKind::ActiveTime)
        } else if budget.tokens_exhausted() {
            Some(BudgetKind::TotalTokens)
        } else {
            None
        }
    }

    pub(super) fn record_model_usage(
        &mut self,
        usage: Option<&TokenUsage>,
    ) -> Option<BudgetWarning> {
        self.tracker.as_mut()?.record_usage(usage)
    }

    pub(super) fn model_budget_stop(
        &self,
        calls: &[ToolCall],
    ) -> Option<(BudgetKind, Vec<ToolCallId>)> {
        let budget = self.tracker.as_ref()?;
        let has_pending_steers = !self.steers.is_empty();
        // A response that asks for no tools is a finished answer: the
        // cap is spent, but nothing further will be spent either, so
        // the prompt turn completes normally rather than being stopped
        // one step short of the reply the user is waiting for.
        if budget.tokens_exhausted() && (!calls.is_empty() || has_pending_steers) {
            return Some((
                BudgetKind::TotalTokens,
                calls.iter().map(|call| call.id.clone()).collect(),
            ));
        }
        // Same shape as the token check, and for the same reason: a
        // response asking for no tools is a finished answer, and
        // stopping there would withhold the reply rather than prevent
        // waste. A queued steer also stays the execution — the user has
        // just supplied the correction this limit exists to ask for.
        if !calls.is_empty() && !has_pending_steers && budget.no_progress_exhausted() {
            return Some((
                BudgetKind::NoProgress,
                calls.iter().map(|call| call.id.clone()).collect(),
            ));
        }
        None
    }

    pub(super) fn no_progress_warning(&mut self) -> Option<BudgetWarning> {
        self.tracker.as_mut()?.no_progress_warning()
    }

    /// Account for a model request that is about to start, creating the
    /// prompt-turn tracker on demand.
    pub(super) fn begin_model_request(
        &mut self,
        default_budget: PromptTurnBudget,
    ) -> Option<BudgetKind> {
        // `get_or_insert_with` rather than an `if let`: entering
        // `AwaitingLlm` always happens inside a prompt turn, so a
        // missing tracker is a bug — and the safe response to that bug
        // is an enforced budget, not a silently unbounded run.
        //
        // The spec is read by the caller, not cached at boot: an agent
        // swapped in between prompt turns brings its own budget, and a
        // cached limit would run the new agent under the old one's.
        let budget = self
            .tracker
            .get_or_insert_with(|| PromptTurnBudgetTracker::new(default_budget));
        if budget.active_time_exhausted(Instant::now()) {
            Some(BudgetKind::ActiveTime)
        } else if budget.has_model_request_available() {
            budget.record_model_request();
            None
        } else {
            // Checked before the request is spawned, so the limit is a
            // promise about requests actually sent.
            Some(BudgetKind::ModelRequests)
        }
    }

    pub(super) fn cancel_pending_model_request(&mut self) {
        if let Some(budget) = self.tracker.as_mut() {
            budget.cancel_pending_model_request();
        }
    }

    pub(super) fn model_silence_timeout(&self) -> Option<Duration> {
        self.tracker
            .as_ref()
            .map(|budget| budget.budget().max_model_silence_duration())
    }

    pub(super) fn record_dispatched_calls(&mut self, calls: &[ToolCall]) {
        if let Some(budget) = self.tracker.as_mut() {
            budget.record_dispatched_calls(calls);
        }
    }

    pub(super) fn llm_attempts(&self) -> u32 {
        self.llm_task
            .as_ref()
            .map_or(0, |task| task.attempts.load(Ordering::Relaxed))
    }

    pub(super) fn set_llm_task(&mut self, task: LlmTask) {
        self.llm_task = Some(task);
    }

    pub(super) fn clear_llm_task(&mut self) {
        self.llm_task = None;
    }

    pub(super) fn queue_agent_switch(&mut self, agent: String) {
        self.pending_agent = Some(agent);
    }

    pub(super) fn take_pending_agent(&mut self) -> Option<String> {
        self.pending_agent.take()
    }

    pub(super) fn clear_approval_decisions(&mut self) {
        self.approval_decisions.clear();
    }

    pub(super) fn set_approval_decision(&mut self, id: ToolCallId, decision: ApprovalDecision) {
        self.approval_decisions.insert(id, decision);
    }

    pub(super) fn approval_decision(&self, id: &ToolCallId) -> Option<ApprovalDecision> {
        self.approval_decisions.get(id).copied()
    }

    pub(super) fn has_approval_decision(&self, id: &ToolCallId) -> bool {
        self.approval_decisions.contains_key(id)
    }

    pub(super) fn steer_rejection(
        &self,
        active_turn: bool,
        request: &SteerRequest,
    ) -> Option<SteerRejection> {
        self.steers.rejection(active_turn, request)
    }

    pub(super) fn push_steer(&mut self, request: SteerRequest) -> SteerId {
        // The user has said what to do differently, which is
        // exactly the correction the no-progress limit exists to
        // prompt. Stopping the run moments later would throw it
        // away. Spend dimensions are untouched: direction is not a
        // fresh allowance.
        if let Some(budget) = self.tracker.as_mut() {
            budget.note_progress();
        }
        self.steers.push(request)
    }

    pub(super) fn has_pending_steers(&self) -> bool {
        !self.steers.is_empty()
    }

    pub(super) fn pending_steers(&self) -> impl Iterator<Item = &SteerRequest> + '_ {
        self.steers.iter()
    }

    pub(super) fn pop_pending_steer(&mut self) -> Option<SteerRequest> {
        self.steers.pop()
    }

    pub(super) fn drain_prompt_turn_inputs(
        &mut self,
        input_rx: &mut mpsc::Receiver<AgentInput>,
        reason: &str,
    ) {
        drain_prompt_turn_inputs(input_rx, &mut self.deferred, reason);
    }

    pub(super) fn has_unreconciled(&self) -> bool {
        !self.unreconciled.is_empty()
    }

    pub(super) fn take_unreconciled(&mut self) -> Vec<ToolCallId> {
        std::mem::take(&mut self.unreconciled)
    }

    pub(super) fn restore_unreconciled(&mut self, unresolved: Vec<ToolCallId>) {
        self.unreconciled = unresolved;
    }
}

/// Why `run_loop` woke up.
///
/// The actor has exactly two sources of work — an input, or the prompt turn
/// running out of active time — and collapsing them into one type keeps the
/// `select!` out of the loop body, where transition, persistence, and dispatch
/// already live.
#[derive(Debug)]
pub(super) enum Wake {
    Input(Box<AgentInput>),
    /// The prompt turn's active-time budget expired while the FSM was in a state
    /// that consumes it.
    Deadline,
    /// Every sender is gone; the actor is done.
    ChannelClosed,
}

/// Wait for the next input, or for the active-time deadline, whichever lands
/// first.
///
/// `deadline` is `None` whenever the prompt turn is not consuming active time
/// (`Idle`, `Faulted`, `AwaitingApproval`, or no prompt turn at all), which is
/// what excludes approval latency from the budget: there is simply no timer
/// while the user is deciding.
///
/// The `select!` is `biased` so a queued input wins a tie with an expiring
/// deadline. That matters for exactly one case: a cancellation that arrives in
/// the same poll as the deadline must be handled as a cancellation, because the
/// user asked for it and cancellation is what they will be told happened.
async fn next_wake(input_rx: &mut mpsc::Receiver<AgentInput>, deadline: Option<Instant>) -> Wake {
    let Some(deadline) = deadline else {
        return match input_rx.recv().await {
            Some(input) => Wake::Input(Box::new(input)),
            None => Wake::ChannelClosed,
        };
    };
    tokio::select! {
        biased;
        input = input_rx.recv() => match input {
            Some(input) => Wake::Input(Box::new(input)),
            None => Wake::ChannelClosed,
        },
        () = tokio::time::sleep_until(deadline) => Wake::Deadline,
    }
}

/// Whether an input outranks an expired budget.
///
/// Deliberately tiny. Cancellation and shutdown are the user and the host
/// asking for something they must get regardless of what the engine decided a
/// microsecond earlier, and an agent switch changes no state at all — it is
/// intercepted before the FSM and queued to the next boundary. Every other
/// input is a background task reporting on work the budget has already ended.
pub(super) fn preempts_budget(input: &AgentInput) -> bool {
    matches!(
        input,
        AgentInput::CancelRequested
            | AgentInput::ShutdownRequested
            | AgentInput::AgentSwitchRequested { .. }
            | AgentInput::Steer(_)
    )
}

/// Drop the queued inputs belonging to a prompt turn that just ended, keeping
/// the control inputs that outlive it.
///
/// The input channel carries two very different kinds of traffic: reports from
/// this prompt turn's background tasks, and external requests from the frontend.
/// Ending a prompt turn invalidates the first — delivering a `ToolCompleted` for
/// a call that was just cancelled would walk the FSM back out of `Idle` — but
/// says nothing about the second. A `ShutdownRequested` swallowed here leaves
/// the actor running with nobody left to ask it to stop.
pub(super) fn drain_prompt_turn_inputs(
    input_rx: &mut mpsc::Receiver<AgentInput>,
    deferred: &mut VecDeque<AgentInput>,
    reason: &str,
) {
    while let Ok(input) = input_rx.try_recv() {
        if preempts_budget(&input) {
            let input_kind: &'static str = (&input).into();
            tracing::debug!(
                input_kind,
                reason,
                "preserving control input across cleanup"
            );
            deferred.push_back(input);
        } else {
            let input_kind: &'static str = (&input).into();
            tracing::debug!(input_kind, reason, "dropping input queued during cleanup");
        }
    }
}

/// Stop every background task belonging to the current prompt turn and wait for
/// it to finish.
///
/// The LLM task is *cancelled* rather than aborted so it reaches its own
/// cleanup and saves the partial assistant text it has accumulated; the join
/// that follows is what makes that saving ordered before the caller persists
/// anything else. Tool tasks have no such text to keep, so they are aborted and
/// joined for descendant-process cleanup.
async fn halt_background_work(
    llm_task: &mut Option<LlmTask>,
    tool_handles: &mut HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>,
    reason: &str,
) {
    if let Some(mut task) = llm_task.take() {
        task.cancel.cancel();
        if let Err(error) = (&mut task.handle).await
            && !error.is_cancelled()
        {
            tracing::warn!(%error, reason, "LLM task failed while stopping");
        }
    }
    for (id, handle) in tool_handles.drain() {
        handle.abort();
        if let Err(error) = handle.await
            && !error.is_cancelled()
        {
            tracing::warn!(tool_call_id = %id.as_str(), %error, reason, "tool task failed while stopping");
        }
    }
}

pub(super) fn unresolved_calls(state: &AgentState) -> Vec<ToolCallId> {
    match state {
        AgentState::AwaitingApproval { calls, .. } => {
            calls.iter().map(|call| call.id.clone()).collect()
        }
        AgentState::ExecutingTools { pending } => pending.iter().cloned().collect(),
        AgentState::Idle | AgentState::AwaitingLlm { .. } | AgentState::Faulted(_) => Vec::new(),
    }
}
