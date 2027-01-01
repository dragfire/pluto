use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::actor::OperationBudgetUsage;
use super::approval::{AnswerError, PendingApproval, PlannedRequirements};
use super::subagent::CompletionNoticeSweep;
use super::subagent::OperationRecordFailureKey;
use super::subagent::PendingFinalAnswer;
use crate::agent::budget::PromptTurnBudgetTracker;
use crate::agent::budget::SharedTokenCeiling;
use crate::agent::child::OperationActivityHandle;
use crate::agent::protocol::{
    AgentInput, AgentPhase, AgentState, MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId,
    SteerRejection, SteerRequest,
};
use crate::agent::{AgentError, Result};
use crate::history::MessageId;
use crate::history::NoticeId;
use crate::history::ToolCallOccurrence;
use crate::identity::OperationId;
use crate::identity::RuntimeKey;
use crate::identity::SubagentId;
use crate::providers::{TokenUsage, ToolCallId};
use crate::tools::{ExecutionRequirement, ToolError};
use std::sync::Mutex;
use tokio::sync::watch;
type ToolTasks = HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>;

pub(super) struct LlmTask {
    cancel: CancellationToken,
    handle: AbortOnDropHandle<Result<()>>,
    /// Provider requests the task has made, written by the task and read by
    /// the actor when it reports a failure. Shared rather than carried on
    /// `AgentInput::LlmFailed` so the protocol, and the persisted fault text,
    /// stay as they were.
    attempts: Arc<AtomicU32>,
    /// Written before the task reports the calls, and read when they arrive.
    requirements: PlannedRequirements,
}

impl LlmTask {
    pub(super) fn new(
        cancel: CancellationToken,
        handle: AbortOnDropHandle<Result<()>>,
        attempts: Arc<AtomicU32>,
        requirements: PlannedRequirements,
    ) -> Self {
        Self {
            cancel,
            handle,
            attempts,
            requirements,
        }
    }
}

/// Pending user steers for the active prompt turn.
///
/// The deduplication ids, byte accounting, and queue must stay in sync; keeping
/// them behind one boundary makes that an invariant rather than three fields
/// every call site has to remember to update together.
#[derive(Default)]
pub(super) struct SteerQueue {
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
    pub(super) phase: AgentPhase<ToolTasks>,
    pub(super) operation_id: Option<OperationId>,
    pub(super) issuing_message_id: Option<MessageId>,
    pub(super) tracker: Option<PromptTurnBudgetTracker>,
    /// Open from the `AwaitingApproval` transition until its batch dispatches.
    pub(super) approval: Option<PendingApproval>,
    pub(super) llm_task: Option<LlmTask>,
    pub(super) pending_agent: Option<String>,
    pub(super) steers: SteerQueue,
    pub(super) deferred: VecDeque<AgentInput>,
    /// Actor-generated protocol input that must reach the FSM before external
    /// control can overtake its durable history occurrence.
    pub(super) owner_protocol: Option<AgentInput>,
    /// Calls whose cancellation records could not be written, and which the
    /// durable state therefore still lists as pending.
    ///
    /// Non-empty means the persisted state is deliberately *not* `Faulted`:
    /// `History::resume` reconciles `ExecutingTools` and skips `Faulted`, so
    /// recording the fault before the records land is what makes an unanswered
    /// tool call permanent. Retried before this session does anything else that
    /// would overwrite the state it is relying on.
    pub(super) unreconciled: Vec<ToolCallId>,
    /// Shared operation accounting for the root, absent on standalone runners.
    pub(super) activity: Option<OperationActivityHandle>,
    /// Synchronous operation-wide token admission shared with owned children.
    pub(super) token_ceiling: Option<SharedTokenCeiling>,
    pub(super) source_usage: Arc<Mutex<crate::agent::BudgetUsage>>,
    pub(super) tool_occurrences: HashMap<ToolCallId, ToolCallOccurrence>,
    pub(super) completion_notice_sweep: CompletionNoticeSweep,
    pub(super) completion_notice_boundary_remaining: Option<usize>,
    pub(super) operation_children_changed: Option<watch::Receiver<u64>>,
    pub(super) operation_runtime_key: Option<RuntimeKey>,
    pub(super) operation_owned_notice_ids: HashSet<NoticeId>,
    pub(super) completion_notice_attempts: HashMap<NoticeId, u8>,
    pub(super) reported_notice_failures: HashSet<NoticeId>,
    pub(super) reported_persistence_failures: HashSet<SubagentId>,
    pub(super) operation_snapshot_attempts: u8,
    pub(super) reported_operation_query_failure: bool,
    pub(super) reported_operation_record_failures: HashSet<OperationRecordFailureKey>,
    pub(super) completion_notice_retry_at: Option<Instant>,
    pub(super) pending_final_answer: Option<PendingFinalAnswer>,
    pub(super) force_continuation_pending: bool,
}

impl TurnState {
    pub(super) fn new(state: AgentState) -> Self {
        let mut turn = Self {
            phase: AgentPhase::Idle,
            operation_id: None,
            issuing_message_id: None,
            tracker: None,
            approval: None,
            llm_task: None,
            pending_agent: None,
            steers: SteerQueue::default(),
            deferred: VecDeque::new(),
            owner_protocol: None,
            unreconciled: Vec::new(),
            activity: None,
            token_ceiling: None,
            source_usage: Arc::new(Mutex::new(crate::agent::BudgetUsage::default())),
            tool_occurrences: HashMap::new(),
            completion_notice_sweep: CompletionNoticeSweep::default(),
            completion_notice_boundary_remaining: None,
            operation_children_changed: None,
            operation_runtime_key: None,
            operation_owned_notice_ids: HashSet::new(),
            completion_notice_attempts: HashMap::new(),
            reported_notice_failures: HashSet::new(),
            reported_persistence_failures: HashSet::new(),
            operation_snapshot_attempts: 0,
            reported_operation_query_failure: false,
            reported_operation_record_failures: HashSet::new(),
            completion_notice_retry_at: None,
            pending_final_answer: None,
            force_continuation_pending: false,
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
        let now = Instant::now();
        if let Some(budget) = self.tracker.as_mut() {
            budget.set_active(active, now);
        }
        let deadline = self.tracker.as_ref().and_then(|budget| {
            self.activity
                .as_ref()
                .map(|activity| activity.active_deadline(budget.max_active_duration()))
                .unwrap_or_else(|| budget.active_deadline())
        });
        if let Some(input) = self.owner_protocol.take() {
            return Wake::Input(Box::new(input));
        }
        let wake = match self.deferred.pop_front() {
            Some(input) => Wake::Input(Box::new(input)),
            None => {
                next_wake(
                    input_rx,
                    deadline,
                    self.operation_id,
                    self.operation_children_changed.as_mut(),
                    self.completion_notice_retry_at,
                )
                .await
            }
        };
        self.normalize_wake(deadline, wake)
    }

    pub(super) fn snapshot(&self) -> AgentState {
        match &self.phase {
            AgentPhase::Idle => AgentPhase::Idle,
            AgentPhase::Faulted(error) => AgentPhase::Faulted(error.clone()),
            AgentPhase::AwaitingLlm { phase } => AgentPhase::AwaitingLlm { phase: *phase },
            AgentPhase::AwaitingChildren => AgentPhase::AwaitingChildren,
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
        if !matches!(state, AgentPhase::AwaitingChildren) {
            self.operation_children_changed = None;
            self.operation_runtime_key = None;
            self.completion_notice_retry_at = None;
        }
        if matches!(state, AgentPhase::Idle | AgentPhase::Faulted(_)) {
            self.operation_id = None;
            self.issuing_message_id = None;
        }
        // `ExecutingTools` keeps it: dispatch takes the answers after this.
        if !matches!(
            state,
            AgentPhase::AwaitingApproval { .. } | AgentPhase::ExecutingTools { .. }
        ) {
            self.approval = None;
        }
        self.phase = match state {
            AgentPhase::Idle => AgentPhase::Idle,
            AgentPhase::Faulted(error) => AgentPhase::Faulted(error),
            AgentPhase::AwaitingLlm { phase } => AgentPhase::AwaitingLlm { phase },
            AgentPhase::AwaitingChildren => AgentPhase::AwaitingChildren,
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

    pub(super) fn tools_mut(phase: &mut AgentPhase<ToolTasks>) -> Result<&mut ToolTasks> {
        match phase {
            AgentPhase::ExecutingTools { pending } => Ok(pending),
            AgentPhase::Idle
            | AgentPhase::Faulted(_)
            | AgentPhase::AwaitingLlm { .. }
            | AgentPhase::AwaitingChildren
            | AgentPhase::AwaitingApproval { .. } => Err(AgentError::Failure(
                "tool dispatch outside the executing phase".to_string(),
            )),
        }
    }

    pub(super) fn take_tools(&mut self) -> ToolTasks {
        match &mut self.phase {
            AgentPhase::ExecutingTools { pending } => std::mem::take(pending),
            AgentPhase::Idle
            | AgentPhase::Faulted(_)
            | AgentPhase::AwaitingLlm { .. }
            | AgentPhase::AwaitingChildren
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
        self.approval = None;
    }

    pub(super) fn record_tool_outcome(&mut self, id: &ToolCallId, succeeded: bool) {
        if let Some(budget) = self.tracker.as_mut() {
            budget.record_tool_outcome(id, succeeded);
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

    pub(super) fn llm_attempts(&self) -> u32 {
        self.llm_task
            .as_ref()
            .map_or(0, |task| task.attempts.load(Ordering::Relaxed))
    }

    /// What the model task found that the call `id` needs. An error if it
    /// found nothing.
    pub(super) fn take_requirement(
        &self,
        id: &ToolCallId,
    ) -> std::result::Result<ExecutionRequirement, ToolError> {
        match &self.llm_task {
            Some(task) => task.requirements.take(id),
            None => PlannedRequirements::default().take(id),
        }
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

    pub(super) fn open_approval(
        &mut self,
    ) -> std::result::Result<&mut PendingApproval, AnswerError> {
        self.approval.as_mut().ok_or(AnswerError::NoOpenRequest)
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
    ) -> Vec<AgentInput> {
        drain_prompt_turn_inputs(input_rx, &mut self.deferred, reason)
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

    pub(super) fn normalize_wake(&self, deadline: Option<Instant>, wake: Wake) -> Wake {
        // Biased polling must not let internal completion traffic defer an
        // expired deadline. Recheck the source clock because a child transition
        // may have paused active work after this deadline snapshot was armed.
        match wake {
            Wake::Input(input)
                if deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    && self.active_time_exhausted()
                    && !preempts_budget(&input) =>
            {
                Wake::Deadline
            }
            Wake::ChildrenChanged { .. } | Wake::NoticeRetry { .. }
                if deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    && self.active_time_exhausted() =>
            {
                Wake::Deadline
            }
            wake => wake,
        }
    }

    pub(super) fn active_elapsed(&self) -> Duration {
        self.activity
            .as_ref()
            .map(OperationActivityHandle::active_elapsed)
            .or_else(|| {
                self.tracker
                    .as_ref()
                    .map(|tracker| tracker.active_elapsed(Instant::now()))
            })
            .unwrap_or_default()
    }

    pub(super) fn active_time_exhausted(&self) -> bool {
        self.tracker
            .as_ref()
            .is_some_and(|tracker| tracker.active_time_exhausted_at(self.active_elapsed()))
    }

    pub(super) fn budget_usage(&self) -> Option<crate::agent::BudgetUsage> {
        self.operation_budget_usage()
            .map(|snapshot| snapshot.aggregate)
    }

    pub(super) fn source_usage_snapshot(&self) -> crate::agent::BudgetUsage {
        *self
            .source_usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn operation_budget_usage(&self) -> Option<OperationBudgetUsage> {
        let root_source = self.source_usage_snapshot();
        let mut usage = self
            .tracker
            .as_ref()
            .map(|tracker| tracker.usage_with_active_elapsed(self.active_elapsed()))
            .unwrap_or_default();
        merge_source_usage(&mut usage, root_source);
        if let Some(activity) = &self.activity {
            let child = activity.snapshot().child_usage;
            // Children share the operation's token ceiling, but their model
            // requests and active intervals are not root round trips/time.
            usage.tool_calls = usage.tool_calls.saturating_add(child.tool_calls);
            usage.reported_input_tokens = usage
                .reported_input_tokens
                .saturating_add(child.reported_input_tokens);
            usage.reported_output_tokens = usage
                .reported_output_tokens
                .saturating_add(child.reported_output_tokens);
            usage.cached_input_tokens = usage
                .cached_input_tokens
                .saturating_add(child.cached_input_tokens);
            usage.cache_write_tokens = usage
                .cache_write_tokens
                .saturating_add(child.cache_write_tokens);
        }
        (self.tracker.is_some() || root_source != crate::agent::BudgetUsage::default()).then_some(
            OperationBudgetUsage {
                aggregate: usage,
                root_source,
            },
        )
    }

    pub(super) fn reset_operation_children_state(&mut self) {
        self.operation_children_changed = None;
        self.operation_runtime_key = None;
        self.operation_owned_notice_ids.clear();
        self.completion_notice_attempts.clear();
        self.reported_notice_failures.clear();
        self.reported_persistence_failures.clear();
        self.operation_snapshot_attempts = 0;
        self.reported_operation_query_failure = false;
        self.reported_operation_record_failures.clear();
        self.completion_notice_retry_at = None;
        self.pending_final_answer = None;
        self.force_continuation_pending = false;
    }
}
/// Why `run_loop` woke up.
///
/// Inputs, child-lifecycle changes, bounded persistence retries, and active-time
/// expiry share one wake type so transitions stay in the actor loop.
#[derive(Debug)]
pub(super) enum Wake {
    Input(Box<AgentInput>),
    /// The prompt turn's active-time budget expired while the FSM was in a state
    /// that consumes it.
    Deadline,
    /// Every sender is gone; the actor is done.
    ChannelClosed,
    /// A subscribed child lifecycle changed or the subscription closed.
    ChildrenChanged {
        operation: OperationId,
        revision: u64,
    },
    ChildrenWatchClosed {
        operation: OperationId,
    },
    /// A bounded retry for a pending completion notice or operation snapshot.
    NoticeRetry {
        operation: OperationId,
    },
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
pub(super) async fn next_wake(
    input_rx: &mut mpsc::Receiver<AgentInput>,
    deadline: Option<Instant>,
    operation: Option<OperationId>,
    children_changed: Option<&mut watch::Receiver<u64>>,
    retry_at: Option<Instant>,
) -> Wake {
    let Some(operation) = operation else {
        return match input_rx.recv().await {
            Some(input) => Wake::Input(Box::new(input)),
            None => Wake::ChannelClosed,
        };
    };
    let mut children_changed = children_changed;
    let children_wake = async {
        match children_changed.as_deref_mut() {
            Some(receiver) => match receiver.changed().await {
                Ok(()) => Ok(*receiver.borrow_and_update()),
                Err(_) => Err(()),
            },
            None => std::future::pending().await,
        }
    };
    let retry_wake = async {
        match retry_at {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    let deadline_wake = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        input = input_rx.recv() => match input {
            Some(input) => Wake::Input(Box::new(input)),
            None => Wake::ChannelClosed,
        },
        result = children_wake => match result {
            Ok(revision) => Wake::ChildrenChanged { operation, revision },
            Err(()) => Wake::ChildrenWatchClosed { operation },
        },
        () = retry_wake => Wake::NoticeRetry { operation },
        () = deadline_wake => Wake::Deadline,
    }
}

/// Whether an input outranks an expired budget.
///
/// Cancellation and shutdown must be handled regardless of what the engine
/// decided a microsecond earlier. Switches and steers also change upcoming
/// work, so they must be routed before an expired deadline is applied. Reports
/// from completed background work do not outrank the deadline.
pub(super) fn preempts_budget(input: &AgentInput) -> bool {
    match input {
        AgentInput::CancelRequested
        | AgentInput::ShutdownRequested
        | AgentInput::AgentSwitchRequested { .. }
        | AgentInput::Steer(_)
        | AgentInput::SubagentSteer { .. }
        | AgentInput::SubagentApprovalResolved { .. }
        | AgentInput::SubagentApprovalWithdrawn { .. }
        | AgentInput::SubagentActivityChanged { .. } => true,
        AgentInput::Prompt(_)
        | AgentInput::ContinueSubagent { .. }
        | AgentInput::ApprovalResolved { .. }
        | AgentInput::ApprovalCallResolved { .. }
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
        | AgentInput::ToolTaskFailed { .. } => false,
    }
}

/// Drain inputs that belong to the prompt turn being finalized.
///
/// Control inputs survive cleanup, while messages are returned so the actor can
/// resolve them as rejected instead of admitting them into a later operation.
pub(super) fn drain_prompt_turn_inputs(
    input_rx: &mut mpsc::Receiver<AgentInput>,
    deferred: &mut VecDeque<AgentInput>,
    reason: &str,
) -> Vec<AgentInput> {
    let mut rejected_messages = Vec::new();
    while let Ok(input) = input_rx.try_recv() {
        if survives_cleanup(&input) {
            let input_kind: &'static str = (&input).into();
            tracing::debug!(
                input_kind,
                reason,
                "preserving control input across cleanup"
            );
            deferred.push_back(input);
        } else {
            let input_kind: &'static str = (&input).into();
            match input {
                message @ (AgentInput::Steer(_)
                | AgentInput::SubagentSteer { .. }
                | AgentInput::SubagentApprovalResolved { .. }
                | AgentInput::SubagentApprovalWithdrawn { .. }) => {
                    tracing::debug!(
                        input_kind,
                        reason,
                        "rejecting message queued during cleanup"
                    );
                    rejected_messages.push(message);
                }
                _ => tracing::debug!(input_kind, reason, "dropping input queued during cleanup"),
            }
        }
    }
    rejected_messages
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
        AgentState::Idle
        | AgentState::AwaitingLlm { .. }
        | AgentState::AwaitingChildren
        | AgentState::Faulted(_) => Vec::new(),
    }
}

pub(super) fn merge_source_usage(
    usage: &mut crate::agent::BudgetUsage,
    source: crate::agent::BudgetUsage,
) {
    // These counters are committed at source boundaries; the tracker may have
    // reserved a model request that admission later refused to start.
    usage.model_requests = source.model_requests;
    usage.tool_calls = source.tool_calls;
    usage.reported_input_tokens = source.reported_input_tokens;
    usage.reported_output_tokens = source.reported_output_tokens;
    usage.cached_input_tokens = source.cached_input_tokens;
    usage.cache_write_tokens = source.cache_write_tokens;
}

pub(super) fn record_source_model_request(source: &Mutex<crate::agent::BudgetUsage>) {
    let mut usage = source
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    usage.model_requests = usage.model_requests.saturating_add(1);
}

pub(super) fn record_source_tool_calls(source: &Mutex<crate::agent::BudgetUsage>, count: usize) {
    let mut usage = source
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    usage.tool_calls = usage.tool_calls.saturating_add(count);
}

pub(super) fn record_source_response(
    source: &Mutex<crate::agent::BudgetUsage>,
    ceiling: Option<&SharedTokenCeiling>,
    reported: Option<&TokenUsage>,
) {
    if let Some(ceiling) = ceiling {
        ceiling.charge(reported);
    }
    let Some(reported) = reported else {
        return;
    };
    let mut usage = source
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    usage.reported_input_tokens = usage
        .reported_input_tokens
        .saturating_add(reported.input_tokens);
    usage.reported_output_tokens = usage
        .reported_output_tokens
        .saturating_add(reported.output_tokens);
    usage.cached_input_tokens = usage
        .cached_input_tokens
        .saturating_add(reported.cached_input_tokens.unwrap_or(0));
    usage.cache_write_tokens = usage
        .cache_write_tokens
        .saturating_add(reported.cache_write_tokens);
}

/// Whether an input remains valid after the current prompt operation ends.
pub(super) fn survives_cleanup(input: &AgentInput) -> bool {
    match input {
        AgentInput::CancelRequested
        | AgentInput::ShutdownRequested
        | AgentInput::AgentSwitchRequested { .. } => true,
        AgentInput::Prompt(_)
        | AgentInput::ContinueSubagent { .. }
        | AgentInput::ApprovalResolved { .. }
        | AgentInput::ApprovalCallResolved { .. }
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
        | AgentInput::CompactionStarted { .. }
        | AgentInput::CompactionFinished { .. }
        | AgentInput::LlmFailed(_)
        | AgentInput::LlmCancelled
        | AgentInput::ToolCompleted { .. }
        | AgentInput::ToolFailed { .. }
        | AgentInput::ToolTaskFailed { .. } => false,
    }
}
