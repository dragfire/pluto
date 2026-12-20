//! Actor-owned turn state: which tasks are live, and what waits for what.
//!
//! Split out of the runner so the loop's state can be read on its own. Fields
//! are `pub(super)` because the loop owns the only instance — the point of the
//! split is a smaller file, not a narrower invariant.

use super::*;

pub(super) type ToolTasks = HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>;

pub(super) struct LlmTask {
    pub(super) cancel: CancellationToken,
    pub(super) handle: AbortOnDropHandle<Result<()>>,
    /// Provider requests the task has made, written by the task and read by
    /// the actor when it reports a failure. Shared rather than carried on
    /// `AgentInput::LlmFailed` so the protocol, and the persisted fault text,
    /// stay as they were.
    pub(super) attempts: Arc<AtomicU32>,
}

/// Actor-owned state. Only `ExecutingTools` owns tool tasks; persisted pending
/// IDs are a projection of that map, never a second live collection.
pub(super) struct TurnState {
    pub(super) phase: AgentPhase<ToolTasks>,
    pub(super) tracker: Option<PromptTurnBudgetTracker>,
    pub(super) approval_decisions: HashMap<ToolCallId, ApprovalDecision>,
    pub(super) llm_task: Option<LlmTask>,
    pub(super) pending_agent: Option<String>,
    pub(super) pending_steers: VecDeque<SteerRequest>,
    pub(super) steer_ids: HashSet<crate::agent::protocol::SteerId>,
    pub(super) pending_steer_bytes: usize,
    pub(super) deferred: VecDeque<AgentInput>,
    /// Calls whose cancellation records could not be written, and which the
    /// durable state therefore still lists as pending.
    ///
    /// Non-empty means the persisted state is deliberately *not* `Faulted`:
    /// `History::resume` reconciles `ExecutingTools` and skips `Faulted`, so
    /// recording the fault before the records land is what makes an unanswered
    /// tool call permanent. Retried before this session does anything else that
    /// would overwrite the state it is relying on.
    pub(super) unreconciled: Vec<ToolCallId>,
}

impl TurnState {
    pub(super) fn new(state: AgentState) -> Self {
        let mut turn = Self {
            phase: AgentPhase::Idle,
            tracker: None,
            approval_decisions: HashMap::new(),
            llm_task: None,
            pending_agent: None,
            pending_steers: VecDeque::new(),
            steer_ids: HashSet::new(),
            pending_steer_bytes: 0,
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

    pub(super) fn tools_mut(phase: &mut AgentPhase<ToolTasks>) -> Result<&mut ToolTasks> {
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

    pub(super) fn take_tools(&mut self) -> ToolTasks {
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
}
