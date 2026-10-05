use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::discriminant;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::budget::{BudgetKind, PromptTurnBudgetTracker};
use super::compaction::{
    CompactionRequest, CompactionRetry, KEEP_RECENT_ENTRIES, MIN_BUDGET_FOR_SUMMARY_BYTES,
    ModelCompactor, SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_SYSTEM_PROMPT, compaction_threshold_bytes,
    min_reclaim_bytes,
};
use super::fsm::transition;
use super::protocol::{
    AgentCapabilitySnapshot, AgentEvent, AgentInput, AgentPhase, AgentState, AgentTransition,
    ApprovalCall, ApprovalDecision, CompactionBudgetDecision, CompactionFailure,
    ContextBudgetSource, ContextSnapshot, LlmPhase, MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS,
    SteerRejection, SteerRequest, ToolBatchCall, ToolStatus, WORKSPACE_GRANT_TTL,
};
use super::spec::{Agent, ToolFilter};
use super::{AgentError, Result};
use crate::config::{CompactionMode, ReasoningEffort};
use crate::context::{
    BYTES_PER_TOKEN, ContextAssembler, ResolvedHistoryBudget, explicit_context_limit_tokens,
    message_bytes, plain_message_bytes, system_message,
};
use crate::history::{History, HistoryEntry, InterruptionCause, Message, MessageId, Role};
use crate::providers::{
    LlmProviderRegistry, LlmRequestOptions, ProviderError, ProviderTimeoutPhase, StopReason,
    StreamEvent, TokenUsage, ToolCall, ToolCallId,
};
use crate::store::{CompactedHistory, HistoryStore as _, WorkspaceKey};
use crate::tools::{
    ApprovalPolicy, ExecutionContext, ExecutionPolicy, GrantKey, GrantResolution, GrantScope,
    PermissionRule, ToolRegistry,
};

/// Smallest history budget an agent may declare.
///
/// 4 KiB is ~1365 tokens at [`crate::context::BYTES_PER_TOKEN`] — about what a
/// system prompt plus one real user message costs. Below that, the two messages
/// `trim_history` pins (the opening prompt and the newest one) already exceed
/// the budget on the very first turn, so every subsequent turn is served a
/// context that was trimmed to nothing useful. There is no error at request
/// time either: trimming succeeds, the model just answers from an empty
/// conversation. Rejecting at startup turns that silent uselessness into a
/// message naming the agent and the number its author wrote.
///
/// Deliberately a floor only: a large explicit budget is the author's decision,
/// and `MAX_DERIVED_HISTORY_BYTES` already caps the budgets this crate derives.
const MIN_HISTORY_BYTES: usize = 4 * 1024;

/// File-producing tool calls can stream thousands of argument fragments. A
/// heartbeat keeps the frontend's volatile preparation state fresh without
/// turning each hidden JSON fragment into a terminal repaint.
const TOOL_CALL_DRAFT_HEARTBEAT: Duration = Duration::from_secs(1);

/// Decide whether a call that needs host approval already has it.
///
/// `rules` are consulted, never mutated: a rule that has outlived its scope is
/// skipped here rather than being removed, so resolution stays a pure function
/// of (policy, rules, call) and can be tested without a clock the caller
/// controls indirectly.
fn resolve_grant(
    policy: &ExecutionPolicy,
    rules: &[PermissionRule],
    now: SystemTime,
    tool_name: &str,
    reason: crate::tools::ApprovalReason,
    key: &GrantKey,
) -> GrantResolution {
    if policy.approval() == ApprovalPolicy::AutoApprove {
        return GrantResolution::AutoApproved(reason);
    }
    let covered = rules
        .iter()
        .filter(|rule| !rule.is_expired(now))
        .any(|rule| rule.matches(tool_name, reason, key));
    if covered {
        GrantResolution::AutoApproved(reason)
    } else {
        GrantResolution::NeedsAsk(reason)
    }
}

// ---------------------------------------------------------------------------
// AgentRunner (the engine — infrastructure)
// ---------------------------------------------------------------------------

/// The live behavior identity: which agent definition, running on which model.
///
/// One type rather than two fields so the pair cannot drift. Resolving an agent
/// needs the model (an agent that pinned no provider inherits the active one)
/// and resolving a model needs the agent (the prompt and tool filter come from
/// it), so a swap of either is a re-resolve of both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSelection {
    pub agent: String,
    pub model: String,
}

impl AgentSelection {
    pub fn new(agent: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            model: model.into(),
        }
    }
}

/// Re-derives an `Arc<dyn Agent>` for a complete selection, enabling live agent
/// and model switching. The CLI builds it from its agent catalog and model
/// catalog; engine tests leave it unset to disable switching.
pub type SpecResolver = Arc<dyn Fn(&AgentSelection) -> Result<Arc<dyn Agent>> + Send + Sync>;

/// What the runner is currently running, held together under one lock so a
/// reader can never observe an agent paired with the model it was not resolved
/// against.
#[derive(Debug)]
struct Active {
    selection: AgentSelection,
    spec: Arc<dyn Agent>,
    // Catalog publication must not change the active transport or its limits.
    provider: Option<Arc<dyn crate::providers::LlmProvider>>,
}

/// Registry and resolver share a generation. Readers retain the snapshot while
/// resolving, without holding a lock across an application-supplied callback.
struct ProviderSnapshot {
    registry: LlmProviderRegistry,
    resolver: Option<SpecResolver>,
}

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

/// What the pre-assembly compaction attempt settled on.
enum CompactionAttempt {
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

enum CompactionContinuation {
    Continue,
    StopTurn,
    Cancelled,
}

async fn await_compaction_continuation(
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
struct CompactionHistorySnapshot {
    durable_history_bytes: usize,
    protected_prefix_len: usize,
    active_checkpoint_id: Option<MessageId>,
    checkpoint_covers_through_id: Option<MessageId>,
    active_summary_covered_entries: Option<u64>,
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
        | HistoryEntry::Summary { .. } => {}
    }
}

fn entry_is_user(entry: &HistoryEntry) -> bool {
    matches!(entry, HistoryEntry::Message(message) if message.role == Role::User)
}

fn selected_user_prompts_are_pinned(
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

type ToolTasks = HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>;

struct LlmTask {
    cancel: CancellationToken,
    handle: AbortOnDropHandle<Result<()>>,
}

/// Actor-owned state. Only `ExecutingTools` owns tool tasks; persisted pending
/// IDs are a projection of that map, never a second live collection.
struct TurnState {
    phase: AgentPhase<ToolTasks>,
    tracker: Option<PromptTurnBudgetTracker>,
    approval_decisions: HashMap<ToolCallId, ApprovalDecision>,
    llm_task: Option<LlmTask>,
    pending_agent: Option<String>,
    pending_steers: VecDeque<SteerRequest>,
    steer_ids: HashSet<super::protocol::SteerId>,
    pending_steer_bytes: usize,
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
    fn new(state: AgentState) -> Self {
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

    async fn next_wake(&mut self, input_rx: &mut mpsc::Receiver<AgentInput>) -> Wake {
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

    fn snapshot(&self) -> AgentState {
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

    fn set_phase(&mut self, state: AgentState) {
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

    fn take_tools(&mut self) -> ToolTasks {
        match &mut self.phase {
            AgentPhase::ExecutingTools { pending } => std::mem::take(pending),
            AgentPhase::Idle
            | AgentPhase::Faulted(_)
            | AgentPhase::AwaitingLlm { .. }
            | AgentPhase::AwaitingApproval { .. } => HashMap::new(),
        }
    }

    fn remove_tool(&mut self, id: &ToolCallId) {
        if let AgentPhase::ExecutingTools { pending } = &mut self.phase {
            pending.remove(id);
        }
    }

    async fn halt(&mut self, reason: &str) {
        let mut tasks = self.take_tools();
        halt_background_work(&mut self.llm_task, &mut tasks, reason).await;
    }
}

pub struct AgentRunner {
    history_store: Arc<History>,
    providers: RwLock<Arc<ProviderSnapshot>>,
    tools: ToolRegistry,
    execution_context: ExecutionContext,
    event_tx: mpsc::Sender<AgentEvent>,
    input_tx: mpsc::Sender<AgentInput>,
    /// The behavior definition — which LLM, system prompt, tools, prompt turn
    /// budget — and the selection it was resolved from.
    ///
    /// Behind an `RwLock` so a frontend can hot-swap the agent or the model live
    /// without disturbing the actor loop. `run_loop` reads it at LLM-call spawn
    /// time and when it snapshots a budget for a newly accepted prompt, so a
    /// swap lands on the next turn and carries the new agent's budget with it.
    active: RwLock<Active>,
    /// Per-request thinking level selected by the model picker. This is kept
    /// outside the model identity so a session-only effort change does not
    /// rebuild providers or alter persisted model selection.
    reasoning_effort: RwLock<Option<ReasoningEffort>>,
    /// Host-execution grants that live for this runner only.
    ///
    /// A `Vec` rather than a set because matching is not equality: a rule
    /// covers a *family* of calls (an argv prefix), so every rule has to be
    /// offered the call. The list is one entry per approval the user gave, so
    /// it stays small enough that a linear scan per call is the right shape.
    session_grants: RwLock<Vec<PermissionRule>>,
    /// Persisted grants for this workspace, mirrored in memory.
    ///
    /// Read from the store once at `run_loop` entry and updated on write, so
    /// resolving a call never waits on the database. The mirror can only go
    /// stale against another process editing the same workspace's grants,
    /// which costs at most one extra prompt — resolution failing closed is
    /// what makes a cache safe here at all.
    workspace_grants: RwLock<Vec<PermissionRule>>,
    /// Where this runner's grants are scoped, derived once from the execution
    /// context so the store key and the confinement root cannot drift apart.
    workspace: WorkspaceKey,
    /// Messages the last trim dropped, so the user is told once per boundary
    /// move rather than once per turn. History is re-trimmed from scratch on
    /// every call, so the same drop reports itself again and again; only a
    /// growing count means more of the conversation just went away.
    trim_reported: AtomicUsize,
    compaction_mode: RwLock<CompactionMode>,
    /// Suppression state, so a failed or barely-effective summarization is not
    /// retried on every request. Without it, a failure leaves history above the
    /// threshold, trimming does nothing below 100% of the budget, and the next
    /// assembly attempts summarization again immediately.
    compaction_retry: Mutex<CompactionRetry>,
    /// A failure waiting to be reported together with what trimming then did.
    ///
    /// Two-step because the counts belong to the trim, which runs after the
    /// attempt: reporting the failure when it happens would say what went wrong
    /// without saying what it cost.
    pending_compaction_failure: Mutex<Option<CompactionFailure>>,
}

/// Hand-written because `resolver` is a boxed closure, which has no `Debug`
/// and cannot be given one, and because the two channel halves say nothing a
/// reader can use. What is reported is the state a stuck session is diagnosed
/// from: which agent and model are live, and how much of the budget is spent.
impl std::fmt::Debug for AgentRunner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentRunner")
            .field("tools", &self.tools)
            .field("execution_context", &self.execution_context)
            .field("active", &self.active)
            .field(
                "resolver",
                &match self.providers.read() {
                    Ok(snapshot) if snapshot.resolver.is_some() => "present",
                    Ok(_) => "unset",
                    Err(_) => "poisoned",
                },
            )
            .field("reasoning_effort", &self.reasoning_effort)
            .field("session_grants", &self.session_grants)
            .field("trim_reported", &self.trim_reported)
            .field("compaction_mode", &self.compaction_mode)
            .field("compaction_retry", &self.compaction_retry)
            .finish_non_exhaustive()
    }
}

impl AgentRunner {
    pub fn new(
        history_store: Arc<History>,
        llm_providers: LlmProviderRegistry,
        tools: ToolRegistry,
        execution_context: ExecutionContext,
        event_tx: mpsc::Sender<AgentEvent>,
        input_tx: mpsc::Sender<AgentInput>,
        spec: Arc<dyn Agent>,
    ) -> Self {
        let selection = AgentSelection::new(spec.name(), spec.provider_id());
        let workspace = WorkspaceKey::new(execution_context.workspace_root());
        let provider = llm_providers.get(spec.provider_id());
        Self {
            history_store,
            providers: RwLock::new(Arc::new(ProviderSnapshot {
                registry: llm_providers,
                resolver: None,
            })),
            tools,
            execution_context,
            event_tx,
            input_tx,
            active: RwLock::new(Active {
                selection,
                spec,
                provider,
            }),
            reasoning_effort: RwLock::new(None),
            session_grants: RwLock::new(Vec::new()),
            workspace_grants: RwLock::new(Vec::new()),
            workspace,
            trim_reported: AtomicUsize::new(0),
            compaction_mode: RwLock::new(CompactionMode::default()),
            compaction_retry: Mutex::new(CompactionRetry::default()),
            pending_compaction_failure: Mutex::new(None),
        }
    }

    /// Enable live agent and model switching: give the runner a resolver that
    /// rebuilds an `Arc<dyn Agent>` from an [`AgentSelection`].
    ///
    /// The CLI wires this from its agent catalog; engine unit tests and headless
    /// clients that never swap leave it unset, which makes `set_model` and
    /// `set_agent` fail with "switching disabled" rather than silently no-op.
    pub fn with_spec_resolver(mut self, resolver: SpecResolver) -> Self {
        let snapshot = self
            .providers
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *snapshot = Arc::new(ProviderSnapshot {
            registry: snapshot.registry.clone(),
            resolver: Some(resolver),
        });
        self
    }

    /// The context tools run in, for callers that need to observe or invalidate
    /// what a completed call established — the history trim reaches the read
    /// ledger through here.
    pub fn execution_context(&self) -> &ExecutionContext {
        &self.execution_context
    }

    /// The workspace this runner's persisted grants belong to.
    pub fn workspace(&self) -> &WorkspaceKey {
        &self.workspace
    }

    /// Every rule that could authorize a call right now, both scopes together.
    ///
    /// Copied out rather than held under the locks, because resolution runs
    /// per call inside a loop that also touches the store; holding two read
    /// guards across it would put the approval path in the way of every write.
    fn live_rules(&self) -> Vec<PermissionRule> {
        let session = self
            .session_grants
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let workspace = self
            .workspace_grants
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        session.iter().chain(workspace.iter()).cloned().collect()
    }

    /// Load this workspace's persisted grants into the in-memory mirror.
    ///
    /// A failure here is logged, not fatal: grants are an optimization over
    /// asking, so a session that cannot read them prompts more than it should
    /// rather than refusing to start. Silence would be worse than either —
    /// the user would see re-prompts with nothing to explain them.
    async fn load_workspace_grants(&self) {
        match self
            .history_store
            .load_grants(&self.workspace, SystemTime::now())
            .await
        {
            Ok(stored) => {
                let rules: Vec<_> = stored.into_iter().map(|grant| grant.rule).collect();
                tracing::debug!(
                    count = rules.len(),
                    workspace = %self.workspace,
                    "loaded persisted permission grants"
                );
                *self
                    .workspace_grants
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = rules;
            }
            Err(error) => tracing::warn!(
                %error,
                workspace = %self.workspace,
                "could not load persisted permission grants; this session will ask again"
            ),
        }
    }

    /// Persist a workspace grant and mirror it, or explain why it did not stick.
    ///
    /// The mirror is only updated after the write succeeds, so a session can
    /// never act on a grant the user believes is saved but is not.
    async fn record_workspace_grant(&self, rule: PermissionRule) {
        match self.history_store.save_grant(&self.workspace, &rule).await {
            Ok(_) => self
                .workspace_grants
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(rule),
            Err(error) => tracing::warn!(
                %error,
                workspace = %self.workspace,
                "could not persist a workspace grant; it will not survive this session"
            ),
        }
    }

    /// Publish one registry/resolver generation. In-flight resolutions retain
    /// their snapshot, and live requests retain their provider `Arc`.
    /// The frontend selects the active model through the ordinary switch path.
    ///
    /// `credential_environment` is the exclusion list the *new* registry
    /// implies, and it is applied before the registry is swapped in. Publishing
    /// the two separately leaves a provider added mid-session authenticating with
    /// a variable that a tool policy computed at launch still lets `bash` read.
    pub fn reload_providers(
        &self,
        providers: LlmProviderRegistry,
        resolver: SpecResolver,
        credential_environment: Vec<String>,
    ) {
        self.execution_context
            .policy()
            .exclude_environment(credential_environment);
        *self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(ProviderSnapshot {
            registry: providers,
            resolver: Some(resolver),
        });
        tracing::info!("provider registry reloaded");
    }

    /// The registry, under a read lock. Cloned `Arc`s outlive the guard, so a
    /// live request is never holding the lock while it streams.
    fn provider_for(&self, id: &str) -> Option<Arc<dyn crate::providers::LlmProvider>> {
        let active = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.spec.provider_id() == id {
            return active.provider.clone();
        }
        self.providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .registry
            .get(id)
    }

    /// Read the current agent spec. Cheap: clones the `Arc` under a read lock.
    fn spec(&self) -> Arc<dyn Agent> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spec
            .clone()
    }

    /// The live agent/model pair.
    pub fn selection(&self) -> AgentSelection {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .selection
            .clone()
    }

    /// Resolve a selection without applying it.
    ///
    /// Separate from [`apply`] so a caller can reject a bad target at the moment
    /// the user asks, rather than at some later boundary where the error has no
    /// obvious cause.
    fn resolve(&self, selection: &AgentSelection) -> Result<Active> {
        let snapshot = self
            .providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let resolver = snapshot.resolver.as_ref().ok_or(AgentError::Configuration(
            "agent switching disabled".to_string(),
        ))?;
        let spec = resolver(selection)?;
        let provider = snapshot.registry.get(spec.provider_id()).ok_or_else(|| {
            AgentError::Configuration(format!(
                "unknown provider for model '{}': {}",
                selection.model,
                spec.provider_id()
            ))
        })?;
        Ok(Active {
            selection: selection.clone(),
            spec,
            provider: Some(provider),
        })
    }

    /// Hot-swap the live selection, taking effect on the next LLM call.
    ///
    /// The single write path for the active spec: `set_model` and `set_agent`
    /// both funnel here so validation, logging, and the paired update of
    /// selection and spec cannot diverge between the two.
    async fn apply(&self, selection: AgentSelection) -> Result<()> {
        let active = self.resolve(&selection)?;
        tracing::info!(
            agent = %selection.agent,
            model = %selection.model,
            "switched active selection"
        );
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = active;
        Ok(())
    }

    fn capability_snapshot(&self, spec: &dyn Agent) -> AgentCapabilitySnapshot {
        AgentCapabilitySnapshot::new(
            spec.name(),
            self.tools
                .exposed_tool_names(|name| spec.allowed_tools().is_allowed(name)),
        )
    }

    /// Persist the transition before publishing the new active behavior. A
    /// failed write therefore leaves both runtime state and durable history on
    /// the old agent.
    async fn apply_agent_for_session(
        &self,
        session_id: &str,
        selection: AgentSelection,
    ) -> Result<()> {
        let target = self.resolve(&selection)?;
        let before = {
            let active = self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.capability_snapshot(active.spec.as_ref())
        };
        let after = self.capability_snapshot(target.spec.as_ref());
        if before.agent != after.agent {
            self.history_store
                .save_agent_transition(session_id, AgentTransition::new(before, after))
                .await?;
        }
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = target;
        Ok(())
    }

    /// Hot-swap the live model, keeping the current agent.
    pub async fn set_model(&self, id: &str) -> Result<()> {
        let mut selection = self.selection();
        selection.model = id.to_string();
        self.apply(selection).await
    }

    /// Hot-swap the live agent, keeping the current model.
    ///
    /// Direct application, so it is only correct between turns. Frontends
    /// driving a live `run_loop` should use [`request_agent_switch`], which
    /// defers to the turn boundary; this is the path for the mock drivers and
    /// headless clients that own their own loop.
    pub async fn set_agent(&self, name: &str) -> Result<()> {
        let mut selection = self.selection();
        selection.agent = name.to_string();
        self.apply(selection).await
    }

    /// Change the reasoning level used for subsequent provider requests.
    /// `None` disables optional thinking; models marked always-thinking should
    /// be passed their configured default by the caller instead.
    pub fn set_reasoning_effort(&self, effort: Option<ReasoningEffort>) {
        *self
            .reasoning_effort
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = effort;
    }

    pub fn compaction_mode(&self) -> CompactionMode {
        *self
            .compaction_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_compaction_mode(&self, mode: CompactionMode) {
        *self
            .compaction_mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// Change host-approval resolution for subsequent tool calls. Existing
    /// calls keep the grant decision made when their LLM response arrived;
    /// changing the policy never rewrites an approval request already shown to
    /// the user.
    pub fn set_approval_policy(&self, policy: ApprovalPolicy) {
        self.execution_context.policy().set_approval(policy);
    }

    fn request_options(&self) -> LlmRequestOptions {
        LlmRequestOptions {
            reasoning_effort: *self
                .reasoning_effort
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            // A turn's completion is deliberately unbounded; see
            // `LlmRequestOptions::max_output_tokens`.
            max_output_tokens: None,
        }
    }

    /// Validate and apply a requested model switch, then announce the result
    /// through the agent event channel. A validation failure is an ordinary
    /// rejection for frontends; only failure to announce the result is
    /// returned to the caller.
    pub async fn request_model_switch(&self, id: &str) -> Result<()> {
        self.request_model_switch_with_options(id, None).await
    }

    pub async fn request_model_switch_with_options(
        &self,
        id: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<()> {
        let result = self.set_model(id).await;
        if result.is_ok() {
            self.set_reasoning_effort(reasoning_effort);
        }
        let event = match result {
            Ok(()) => AgentEvent::ModelSwitchAccepted {
                id: id.to_string(),
                reasoning_effort,
                context_tokens: self.spec().context_window_tokens().unwrap_or(0),
            },
            Err(error) => AgentEvent::ModelSwitchRejected {
                id: id.to_string(),
                reason: error.to_string(),
            },
        };
        self.emit(event).await
    }

    /// Ask the actor loop to switch the active agent.
    ///
    /// Goes through the input channel rather than calling [`set_agent`] because
    /// only `run_loop` knows whether a turn is in flight. A switch applied mid
    /// turn would change the tool allowlist and system prompt underneath tool
    /// calls the model issued under the old ones, so the loop defers it to the
    /// next `Idle` and reports `AgentSwitchQueued` in the meantime.
    ///
    /// Clients without a live `run_loop` (the mock drivers, headless) must call
    /// [`set_agent`] instead — nothing would ever drain the request here.
    pub async fn request_agent_switch(&self, agent: &str) -> Result<()> {
        self.input_tx
            .send(AgentInput::AgentSwitchRequested {
                agent: agent.to_string(),
            })
            .await?;
        Ok(())
    }

    /// Clones the drive-channel sender so a background task can report back.
    fn input_tx(&self) -> mpsc::Sender<AgentInput> {
        self.input_tx.clone()
    }

    // -----------------------------------------------------------------------
    // Public API for frontends (D9)
    // -----------------------------------------------------------------------

    /// Send a prompt from any source (CLI, CI, web, test). Sends
    /// `AgentInput::Prompt(text)` on the internal channel. The engine doesn't
    /// know about "users" — a prompt is a neutral input.
    ///
    /// Persistence is separate from submission: who records the prompt depends
    /// on who accepts it. With a live actor loop, `run_loop` records a prompt
    /// that actually begins a turn. A frontend that submits without a live loop
    /// behind it (the mock drivers replace the loop) calls [`record_prompt`]
    /// itself. A frontend must record each prompt exactly once.
    pub async fn prompt(&self, text: String) -> Result<()> {
        self.input_tx.send(AgentInput::Prompt(text)).await?;
        Ok(())
    }

    /// Queue a user message for the active prompt turn's next model request.
    pub async fn steer(&self, request: SteerRequest) -> Result<()> {
        self.input_tx.send(AgentInput::Steer(request)).await?;
        Ok(())
    }

    /// Persist a user prompt in the session's history.
    ///
    /// The companion to [`prompt`] for callers that submitted without a live
    /// actor loop (the mock drivers), or that need to replay a prompt into a
    /// session without handing it to the FSM.
    ///
    /// This is the single *writer* of a user message, not a single policy for
    /// when to write one — the two callers gate it differently, and the
    /// difference is visible in a session's history. `run_loop` records only a
    /// prompt the FSM actually accepts, so one arriving mid-turn is dropped
    /// unrecorded. A loop-less frontend has no FSM to consult and records what
    /// it submitted. A replayed fixture can therefore contain prompts a live
    /// run would have discarded.
    pub async fn record_prompt(&self, session_id: &str, text: &str) -> Result<()> {
        self.history_store
            .save_message(
                session_id,
                Message {
                    role: Role::User,
                    content: text.to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .map_err(AgentError::from)
    }

    /// Request cancellation of the current prompt turn. Sends
    /// `AgentInput::CancelRequested` on the internal channel.
    pub async fn cancel(&self) -> Result<()> {
        self.input_tx.send(AgentInput::CancelRequested).await?;
        Ok(())
    }

    /// Request cancellation of in-flight work and termination of the actor.
    pub async fn shutdown(&self) -> Result<()> {
        self.input_tx.send(AgentInput::ShutdownRequested).await?;
        Ok(())
    }

    pub async fn resolve_approval(
        &self,
        request_id: impl Into<ToolCallId>,
        decision: ApprovalDecision,
    ) -> Result<()> {
        self.input_tx
            .send(AgentInput::ApprovalResolved {
                request_id: request_id.into(),
                decision,
            })
            .await?;
        Ok(())
    }

    /// Resolve one call inside a pending approval batch.
    ///
    /// Frontends that present one prompt per tool call (ACP) use this instead
    /// of [`resolve_approval`], which applies a single decision to every call
    /// that still needs one. The actor waits until every call in the batch has
    /// a decision and then dispatches each call with its own grant.
    pub async fn resolve_approval_call(
        &self,
        request_id: impl Into<ToolCallId>,
        call_id: impl Into<ToolCallId>,
        decision: ApprovalDecision,
    ) -> Result<()> {
        self.input_tx
            .send(AgentInput::ApprovalCallResolved {
                request_id: request_id.into(),
                call_id: call_id.into(),
                decision,
            })
            .await?;
        Ok(())
    }

    /// Emit an event to the frontend, recording it for diagnostics.
    ///
    /// Three variants log their payload; everything else logs only its kind.
    /// That asymmetry is the point. `TextChunk` and `ReasoningChunk` are ~96%
    /// of all events, and their payload is the model's output — spraying it
    /// into a file on disk is exactly what a debug log should not do. But a
    /// `Notice`/`Error` recorded as a bare `event_kind="notice"` cannot be told
    /// apart from any other notice afterwards, which left "the model request
    /// ended without a reply" uncountable across a 199 MB log; and `usage` is
    /// what distinguishes a provider that returned nothing from a model that
    /// spent its whole output budget in the reasoning channel and had the
    /// truncation reported as `stop`.
    pub async fn emit(&self, event: AgentEvent) -> Result<()> {
        let event_kind: &'static str = (&event).into();
        match &event {
            // `detail`, not `message`: tracing reserves `message` for the
            // event's own text, so recording it under that name replaces
            // "emitting agent event" instead of adding a greppable field.
            AgentEvent::Notice(detail)
            | AgentEvent::Progress(detail)
            | AgentEvent::Error(detail) => {
                tracing::debug!(event_kind, detail = %detail, "emitting agent event");
            }
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cache_write_tokens,
            } => {
                tracing::debug!(
                    event_kind,
                    input_tokens,
                    output_tokens,
                    cached_input_tokens,
                    cache_write_tokens,
                    "emitting agent event"
                );
            }
            // A catch-all, deliberately, against the repo's usual rule. The
            // default here is the privacy-preserving one: a variant added later
            // logs its kind and withholds its payload until someone decides
            // that payload is safe and useful on disk. Failing closed is right
            // for a log; an exhaustive match would force the opposite default.
            _ => tracing::debug!(event_kind, "emitting agent event"),
        }
        self.event_tx.send(event).await?;
        Ok(())
    }

    /// Returns the persisted FSM state for diagnostics and orchestration.
    pub async fn state(&self, session_id: &str) -> Result<AgentState> {
        self.history_store
            .get_state(session_id)
            .await
            .map_err(AgentError::from)
    }

    /// Returns the persisted conversation history for diagnostics and export.
    pub async fn history(&self, session_id: &str) -> Result<Vec<Message>> {
        self.history_store
            .load_history(session_id)
            .await
            .map_err(AgentError::from)
    }

    /// Stored sessions, most recently active first, for a frontend's resume
    /// picker.
    ///
    /// The runner owns the history store, so this is the one boundary a
    /// frontend can list sessions through — it keeps the effect executor (and
    /// hence the UI) from naming a store directly, exactly as prompt
    /// submission does. An empty result means there is nothing to resume,
    /// which is a legitimate state: the UI shows the picker with no rows
    /// rather than treating it as an error.
    pub async fn list_sessions(
        &self,
    ) -> crate::history::Result<Vec<crate::history::SessionSummary>> {
        self.history_store.list_sessions().await
    }

    /// This workspace's live persisted grants, for `/permissions`.
    ///
    /// Reads the store rather than the in-memory mirror, so the list a user is
    /// about to revoke from reflects what is actually saved — including grants
    /// another process added since this session started.
    pub async fn list_grants(&self) -> crate::history::Result<Vec<crate::history::StoredGrant>> {
        self.history_store
            .load_grants(&self.workspace, SystemTime::now())
            .await
    }

    /// Revoke one persisted grant and drop it from the in-memory mirror.
    ///
    /// The mirror is only updated after the delete succeeds, so a revocation
    /// the store refused cannot leave the session behaving as though it
    /// worked. Re-reading is how the mirror is rebuilt: filtering it locally
    /// would need the rule the id refers to, which the caller does not have.
    pub async fn revoke_grant(&self, id: crate::history::GrantId) -> crate::history::Result<()> {
        self.history_store.revoke_grant(id).await?;
        self.load_workspace_grants().await;
        Ok(())
    }

    /// Render `/`: the cumulative workspace changes this session's tracked
    /// tools made, optionally narrowed to one path.
    ///
    /// The engine owns capture and composition; this is the one surface a
    /// frontend calls. The filesystem reads run under `spawn_blocking` so the
    /// async caller never stalls on disk while the actor loop is live. A path
    /// that resolves to nothing the session touched yields a `NotTracked`
    /// outcome rather than an empty view.
    pub async fn workspace_diff(
        &self,
        path: Option<&str>,
    ) -> Result<Vec<crate::tools::DiffOutcome>> {
        let handle = self.execution_context.change_handle();
        // Resolve here, where the `ExecutionContext` is: the ledger module has
        // no business owning a second copy of the workspace confinement rules.
        let selected =
            path.map(|raw| (raw.to_string(), self.execution_context.resolve_lookup(raw)));
        let outcomes = tokio::task::spawn_blocking(move || match selected {
            Some((raw, key)) => {
                let outcome = crate::tools::session_changes::render_change(handle, &raw, key);
                vec![outcome]
            }
            None => crate::tools::session_changes::render_changes(handle),
        })
        .await
        .map_err(AgentError::WorkspaceDiff)?;
        Ok(outcomes)
    }

    fn validate_configuration(&self) -> Result<()> {
        // No budget check here: every `PromptTurnBudget` limit is a `NonZero`,
        // so "this agent may not do anything" fails at deserialization rather
        // than at the first provider call. That is the point of the type.
        if self.spec().max_history_bytes() < MIN_HISTORY_BYTES {
            return Err(AgentError::Configuration(format!(
                "agent '{}' sets max_history_bytes = {} which is below the {MIN_HISTORY_BYTES}-byte \
                 minimum needed to assemble a request",
                self.spec().name(),
                self.spec().max_history_bytes()
            )));
        }
        if self.provider_for(self.spec().provider_id()).is_none() {
            return Err(AgentError::Configuration(format!(
                "unknown provider: {}",
                self.spec().provider_id()
            )));
        }
        if let ToolFilter::Subset(names) = self.spec().allowed_tools() {
            for name in names {
                if self.tools.get(&name).is_none() {
                    return Err(AgentError::Configuration(format!(
                        "agent '{}' allows unregistered tool '{}'",
                        self.spec().name(),
                        name
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_model_tool_calls(&self, calls: &[ToolCall]) -> Result<()> {
        let mut ids = HashSet::with_capacity(calls.len());
        for call in calls {
            if call.id.as_str().is_empty() {
                return Err(AgentError::Configuration(
                    "provider returned a tool call with an empty id".to_string(),
                ));
            }
            if !ids.insert(call.id.clone()) {
                return Err(AgentError::Configuration(format!(
                    "provider returned duplicate tool call id '{}'",
                    call.id.as_str()
                )));
            }
            if !self.spec().allowed_tools().is_allowed(&call.name) {
                return Err(AgentError::Configuration(format!(
                    "agent '{}' cannot use tool '{}'",
                    self.spec().name(),
                    call.name
                )));
            }
        }
        Ok(())
    }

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

        if let Some(task) = turn.llm_task.take() {
            task.cancel.cancel();
            task.handle.abort();
        }
        for (_, handle) in turn.take_tools() {
            handle.abort();
        }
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
            && !turn.unreconciled.is_empty()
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
            turn.steer_ids.clear();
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
            turn.tracker = Some(PromptTurnBudgetTracker::new(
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
            let decision_result = if let Some(budget) = turn.tracker.as_mut() {
                if budget.active_time_exhausted(Instant::now()) {
                    compaction_budget_stop = Some(BudgetKind::ActiveTime);
                    CompactionBudgetDecision::StopTurn(BudgetKind::ActiveTime)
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

        if let AgentInput::CompactionFinished { continue_turn, .. } = &mut input
            && let Some(reply) = continue_turn.take()
            && reply.send(budget_stop.is_none()).is_err()
        {
            tracing::debug!("summarization worker ended before its continuation decision");
        }

        if let Some((kind, unresolved)) = budget_stop {
            self.reject_pending_steers(
                &mut turn.pending_steers,
                &mut turn.pending_steer_bytes,
                SteerRejection::PromptTurnTerminated,
            )
            .await?;
            // One exit for every dimension: whatever ran out, the prompt turn
            // closes its unresolved calls, records why it stopped, and
            // lands in `Idle` ready for a follow-up prompt.
            if (compaction_budget_stop.is_some()
                || matches!(input, AgentInput::CompactionFinished { .. }))
                && let Some(budget) = turn.tracker.as_mut()
            {
                budget.cancel_pending_model_request();
            }
            if let Some(spent) = turn.tracker.take() {
                self.terminate_for_budget(session_id, kind, &spent, &unresolved)
                    .await?;
            }
            // When compaction spends the final permitted tokens, its worker
            // has already received `false` and will issue no primary request.
            turn.llm_task = None;
            turn.set_phase(AgentState::Idle);
            turn.approval_decisions.clear();
            self.apply_pending_agent(session_id, &mut turn.pending_agent)
                .await?;
            return Ok(());
        }

        if steer_boundary
            && let Err(error) = self
                .apply_pending_steers(
                    session_id,
                    &mut turn.pending_steers,
                    &mut turn.pending_steer_bytes,
                )
                .await
        {
            self.reject_pending_steers(
                &mut turn.pending_steers,
                &mut turn.pending_steer_bytes,
                SteerRejection::PersistenceFailed,
            )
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
            self.emit(AgentEvent::Error(message.to_string())).await?;
        }

        match &input {
            AgentInput::ToolCompleted { id, .. } | AgentInput::ToolFailed { id, .. } => {
                turn.remove_tool(id);
            }
            AgentInput::LlmCompleted { .. }
            | AgentInput::LlmFailed(_)
            | AgentInput::LlmCancelled => {
                turn.llm_task = None;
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
            if !turn.pending_steers.is_empty() {
                self.reject_pending_steers(
                    &mut turn.pending_steers,
                    &mut turn.pending_steer_bytes,
                    SteerRejection::PromptTurnTerminated,
                )
                .await?;
            }
            turn.tracker = None;
            turn.approval_decisions.clear();
            self.apply_pending_agent(session_id, &mut turn.pending_agent)
                .await?;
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
        let unresolved = std::mem::take(&mut turn.unreconciled);
        if let Err(error) = self
            .finalize_interrupted_prompt_turn(
                session_id,
                &unresolved,
                InterruptionCause::AgentFault,
                false,
            )
            .await
        {
            turn.unreconciled = unresolved;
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
        self.reject_pending_steers(
            &mut turn.pending_steers,
            &mut turn.pending_steer_bytes,
            SteerRejection::PromptTurnTerminated,
        )
        .await?;
        // The results and cancellations those tasks just produced describe a
        // prompt turn that is already over; delivering them would walk the FSM
        // back out of `Faulted`.
        drain_prompt_turn_inputs(input_rx, &mut turn.deferred, "tool task failure");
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
                turn.unreconciled = unresolved;
            }
        }
        // `Error`, not `Notice`: this is the terminal event for the turn, and
        // every frontend routes it to a failed outcome.
        self.emit(AgentEvent::Error(message.clone())).await?;
        turn.set_phase(AgentState::Faulted(message));
        turn.tracker = None;
        turn.approval_decisions.clear();
        self.apply_pending_agent(session_id, &mut turn.pending_agent)
            .await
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
        drain_prompt_turn_inputs(input_rx, &mut turn.deferred, "the active-time deadline");
        self.reject_pending_steers(
            &mut turn.pending_steers,
            &mut turn.pending_steer_bytes,
            SteerRejection::PromptTurnTerminated,
        )
        .await?;
        let unresolved = unresolved_calls(state);
        if let Some(spent) = turn.tracker.take() {
            self.terminate_for_budget(session_id, BudgetKind::ActiveTime, &spent, &unresolved)
                .await?;
        }
        turn.set_phase(AgentState::Idle);
        turn.approval_decisions.clear();
        self.apply_pending_agent(session_id, &mut turn.pending_agent)
            .await?;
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
                    turn.pending_agent = Some(agent.clone());
                    self.emit(AgentEvent::AgentSwitchQueued { agent }).await?;
                }
            }
            return Ok(ControlDisposition::Handled);
        }

        if let AgentInput::Steer(request) = input {
            let request = request.clone();
            let rejection = if matches!(state, AgentState::Idle | AgentState::Faulted(_)) {
                Some(SteerRejection::NoActivePromptTurn)
            } else if turn.steer_ids.contains(&request.id) {
                Some(SteerRejection::DuplicateId)
            } else if turn.pending_steers.len() >= MAX_PENDING_STEERS {
                Some(SteerRejection::QueueLimit)
            } else if turn.pending_steer_bytes.saturating_add(request.text.len())
                > MAX_PENDING_STEER_BYTES
            {
                Some(SteerRejection::ByteLimit)
            } else {
                None
            };
            if let Some(reason) = rejection {
                self.emit(AgentEvent::SteerRejected {
                    id: request.id,
                    reason,
                })
                .await?;
            } else {
                turn.pending_steer_bytes += request.text.len();
                turn.steer_ids.insert(request.id.clone());
                // The user has said what to do differently, which is
                // exactly the correction the no-progress limit exists to
                // prompt. Stopping the run moments later would throw it
                // away. Spend dimensions are untouched: direction is not a
                // fresh allowance.
                if let Some(budget) = turn.tracker.as_mut() {
                    budget.note_progress();
                }
                self.emit(AgentEvent::SteerQueued {
                    id: request.id.clone(),
                })
                .await?;
                turn.pending_steers.push_back(request);
            }
            return Ok(ControlDisposition::Handled);
        }

        if matches!(input, AgentInput::ShutdownRequested) {
            self.reject_pending_steers(
                &mut turn.pending_steers,
                &mut turn.pending_steer_bytes,
                SteerRejection::PromptTurnTerminated,
            )
            .await?;
            turn.halt("shutting down").await;
            self.execution_context.mutations().settle().await;
            // One more attempt while the process is still alive. Failing again
            // is not fatal: the persisted state is still `ExecutingTools`, so
            // the next `History::resume` reconciles it.
            if !turn.unreconciled.is_empty()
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
            self.reject_pending_steers(
                &mut turn.pending_steers,
                &mut turn.pending_steer_bytes,
                SteerRejection::PromptTurnCancelled,
            )
            .await?;
            // Inputs accepted while cancellation was unacknowledged belong
            // to the cancelled prompt turn. In particular, a prompt queued
            // behind CancelRequested must not spring to life after the
            // join changes the state to Idle. Shutdown and agent switches
            // are not part of that prompt turn and survive.
            drain_prompt_turn_inputs(input_rx, &mut turn.deferred, "cancellation");
            let unresolved = unresolved_calls(state);
            self.finalize_interrupted_prompt_turn(
                session_id,
                &unresolved,
                InterruptionCause::UserCancellation,
                true,
            )
            .await?;
            turn.set_phase(AgentState::Idle);
            turn.tracker = None;
            turn.approval_decisions.clear();
            self.apply_pending_agent(session_id, &mut turn.pending_agent)
                .await?;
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
                        tracing::warn!(
                            call_id = %call.id.as_str(),
                            tool = %call.name,
                            %error,
                            "tool call could not be classified for approval; \
                             dispatching sandboxed so the failure reaches the model"
                        );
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
            turn.approval_decisions.clear();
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
            turn.approval_decisions.clear();
            for call in calls {
                if matches!(
                    approval_reasons.get(&call.id),
                    Some(GrantResolution::NeedsAsk(_))
                ) {
                    turn.approval_decisions.insert(call.id.clone(), *decision);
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
            turn.approval_decisions.insert(call_id.clone(), *decision);
            let all_decided = approval_reasons.iter().all(|(call_id, reason)| {
                !matches!(reason, GrantResolution::NeedsAsk(_))
                    || turn.approval_decisions.contains_key(call_id)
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
                let model_silence_timeout = turn
                    .tracker
                    .as_ref()
                    .map(|budget| budget.budget().max_model_silence_duration())
                    .ok_or_else(|| {
                        AgentError::Failure(
                            "model request started without a prompt-turn budget".to_string(),
                        )
                    })?;
                let handle = AbortOnDropHandle::new(self.spawn_llm_task(
                    session_id,
                    self.input_tx(),
                    token.clone(),
                    model_silence_timeout,
                ));
                turn.llm_task = Some(LlmTask {
                    cancel: token,
                    handle,
                });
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
                if let Some(budget) = turn.tracker.as_mut() {
                    budget.record_dispatched_calls(calls);
                }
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
                    TurnState::tools_mut(&mut turn.phase)?.insert(call.id.clone(), handle);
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
                                args: call.args.clone(),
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
                self.dispatch_tool_batch(
                    session_id,
                    calls,
                    approval_reasons,
                    &turn.approval_decisions,
                    &mut turn.tracker,
                    TurnState::tools_mut(&mut turn.phase)?,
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
                },
            ) if request_id == resolved_id => {
                self.dispatch_tool_batch(
                    session_id,
                    calls,
                    approval_reasons,
                    &turn.approval_decisions,
                    &mut turn.tracker,
                    TurnState::tools_mut(&mut turn.phase)?,
                )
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
            AgentInput::ToolCompleted { id, .. } => {
                if let Some(budget) = turn.tracker.as_mut() {
                    budget.record_tool_outcome(id, true);
                }
            }
            AgentInput::ToolFailed { id, .. } => {
                if let Some(budget) = turn.tracker.as_mut() {
                    budget.record_tool_outcome(id, false);
                }
            }
            _ => {}
        }

        if let AgentInput::CompactionFinished {
            reserved_tokens,
            usage,
            ..
        } = input
            && let Some(budget) = turn.tracker.as_mut()
        {
            if let Some(warning) = budget.record_auxiliary_usage(*reserved_tokens, usage.as_ref()) {
                self.emit(AgentEvent::BudgetWarning(warning)).await?;
            }
            if budget.active_time_exhausted(Instant::now()) {
                budget_stop = Some((BudgetKind::ActiveTime, Vec::new()));
            } else if budget.tokens_exhausted() {
                budget_stop = Some((BudgetKind::TotalTokens, Vec::new()));
            }
        }

        if let AgentInput::LlmCompleted { usage, calls, .. } = input
            && let Some(budget) = turn.tracker.as_mut()
        {
            if let Some(warning) = budget.record_usage(usage.as_ref()) {
                self.emit(AgentEvent::BudgetWarning(warning)).await?;
            }
            // A response that asks for no tools is a finished answer: the
            // cap is spent, but nothing further will be spent either, so
            // the prompt turn completes normally rather than being stopped
            // one step short of the reply the user is waiting for.
            if budget.tokens_exhausted() && (!calls.is_empty() || !turn.pending_steers.is_empty()) {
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
                && turn.pending_steers.is_empty()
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

        let steer_boundary = !turn.pending_steers.is_empty()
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
        if starting_llm && budget_stop.is_none() {
            // `get_or_insert_with` rather than an `if let`: entering
            // `AwaitingLlm` always happens inside a prompt turn, so a
            // missing tracker is a bug — and the safe response to that bug
            // is an enforced budget, not a silently unbounded run.
            //
            // The spec is read here, not cached at boot: an agent swapped
            // in between prompt turns brings its own budget, and a cached
            // limit would run the new agent under the old one's.
            let budget = turn.tracker.get_or_insert_with(|| {
                PromptTurnBudgetTracker::new(self.spec().prompt_turn_budget())
            });
            if budget.active_time_exhausted(Instant::now()) {
                budget_stop = Some((BudgetKind::ActiveTime, Vec::new()));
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

    async fn apply_pending_steers(
        &self,
        session_id: &str,
        pending: &mut VecDeque<SteerRequest>,
        pending_bytes: &mut usize,
    ) -> Result<()> {
        let messages = pending
            .iter()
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
        while let Some(request) = pending.pop_front() {
            self.emit(AgentEvent::SteerApplied { id: request.id })
                .await?;
        }
        *pending_bytes = 0;
        Ok(())
    }

    async fn reject_pending_steers(
        &self,
        pending: &mut VecDeque<SteerRequest>,
        pending_bytes: &mut usize,
        reason: SteerRejection,
    ) -> Result<()> {
        while let Some(request) = pending.pop_front() {
            self.emit(AgentEvent::SteerRejected {
                id: request.id,
                reason,
            })
            .await?;
        }
        *pending_bytes = 0;
        Ok(())
    }

    /// Apply an agent switch that was queued while a turn was in flight.
    ///
    /// Re-resolved rather than replayed from the resolve done at queue time:
    /// the model may have been switched in between, and a stale spec would run
    /// the new agent against the old model's provider and history budget.
    async fn apply_pending_agent(
        &self,
        session_id: &str,
        pending: &mut Option<String>,
    ) -> Result<()> {
        let Some(agent) = pending.take() else {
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
    /// Shared by batch-wide and per-call approval resolution. `decisions` must
    /// contain an entry for every call whose `approval_reasons` entry is
    /// `NeedsAsk`; the caller enforces that before synthesizing the
    /// `ExecutingTools` transition.
    async fn dispatch_tool_batch(
        self: &Arc<Self>,
        session_id: &str,
        calls: &[ToolCall],
        approval_reasons: &HashMap<ToolCallId, GrantResolution>,
        decisions: &HashMap<ToolCallId, ApprovalDecision>,
        tracker: &mut Option<PromptTurnBudgetTracker>,
        tool_handles: &mut HashMap<ToolCallId, AbortOnDropHandle<Result<()>>>,
    ) -> Result<()> {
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
        if let Some(tracker) = tracker.as_mut() {
            tracker.record_dispatched_calls(calls);
        }
        for call in calls {
            let grant = match approval_reasons.get(&call.id) {
                Some(GrantResolution::AutoApproved(_)) => {
                    crate::tools::ExecutionGrant::host_approved()
                }
                Some(GrantResolution::NeedsAsk(_)) => match decisions.get(&call.id) {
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
            tool_handles.insert(call.id.clone(), handle);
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

    // -----------------------------------------------------------------------
    // Background task wrappers
    // -----------------------------------------------------------------------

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
    async fn attempt_compaction(
        &self,
        session_id: &str,
        budget: Option<usize>,
        model_silence_timeout: Duration,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> Result<CompactionAttempt> {
        let mode = self.compaction_mode();
        let compacted = self.history_store.load_compacted(session_id).await?;
        let mut history_snapshot = CompactionHistorySnapshot::from(&compacted);
        let active = compacted.clone().into_messages();
        let active_bytes: usize = active.iter().map(message_bytes).sum();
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
        let mut used_bytes = compacted.pinned.iter().map(message_bytes).sum::<usize>();
        used_bytes = used_bytes.saturating_add(prior_checkpoint.as_ref().map_or(0, message_bytes));
        let mut pending_calls = HashSet::new();
        let mut safe_len = 0;
        for (index, identified) in span.iter().enumerate() {
            let message = identified.entry.clone().into_message();
            let message_size = message_bytes(&message);
            if used_bytes.saturating_add(message_size) > summary_input_limit {
                break;
            }
            used_bytes = used_bytes.saturating_add(message_size);
            track_compaction_group(&identified.entry, &mut pending_calls);
            if pending_calls.is_empty() {
                safe_len = index + 1;
            }
        }
        if safe_len == 0 {
            return Ok(self.compaction_deferred(active, history_snapshot, budget));
        }
        let selected = &span[..safe_len];
        let newer_user_in_tail = span[safe_len..]
            .iter()
            .any(|entry| entry_is_user(&entry.entry))
            || compacted.tail.iter().skip(span.len()).any(entry_is_user);
        if selected_user_prompts_are_pinned(&compacted, selected, newer_user_in_tail) {
            return Ok(self.compaction_deferred(active, history_snapshot, budget));
        }
        let boundary = selected.last().map(|entry| entry.id).ok_or_else(|| {
            AgentError::Failure("bounded compaction span lost its boundary".to_string())
        })?;
        let covered_entries = selected.len();
        let mut covered = Vec::with_capacity(
            covered_entries + compacted.pinned.len() + usize::from(prior_checkpoint.is_some()),
        );
        covered.extend(compacted.pinned.iter().cloned());
        if let Some(checkpoint) = prior_checkpoint {
            covered.push(checkpoint);
        }
        covered.extend(
            selected
                .iter()
                .map(|identified| identified.entry.clone().into_message()),
        );
        let summary_request_bytes = message_bytes(&summary_system)
            .saturating_add(covered.iter().map(message_bytes).sum::<usize>());
        let reserved_tokens = u64::try_from(summary_request_bytes.div_ceil(BYTES_PER_TOKEN))
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(SUMMARY_MAX_OUTPUT_TOKENS));
        let input = CompactionRequest { covered };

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

        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Ok(CompactionAttempt::Cancelled),
            outcome = compactor.compact(input) => outcome,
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
            self.execution_context.forget_call(&call);
        }

        let after = self.history_store.load_compacted(session_id).await?;
        history_snapshot = CompactionHistorySnapshot::from(&after);
        let messages = after.clone().into_messages();
        let after_bytes: usize = messages.iter().map(message_bytes).sum();
        let reclaimed = active_bytes.saturating_sub(after_bytes);
        let required = min_reclaim_bytes(budget);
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
        cancel_token: &tokio_util::sync::CancellationToken,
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
    fn compaction_failed(
        &self,
        session_id: &str,
        messages: Vec<Message>,
        history_snapshot: CompactionHistorySnapshot,
        budget: usize,
        failure: CompactionFailure,
    ) -> CompactionAttempt {
        let mut failure = failure;
        tracing::warn!(
            session_id,
            reason = %failure.message(),
            "context summarization did not produce an effective request; trimming instead"
        );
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
        messages: Vec<Message>,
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

    fn spawn_llm_task(
        self: &Arc<Self>,
        session_id: &str,
        input_tx: mpsc::Sender<AgentInput>,
        cancel_token: tokio_util::sync::CancellationToken,
        model_silence_timeout: Duration,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let this = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let outcome = async {
                let provider = this
                    .provider_for(this.spec().provider_id())
                    .ok_or_else(|| {
                        AgentError::Configuration(format!(
                            "unknown provider: {}",
                            this.spec().provider_id()
                        ))
                    })?;
                let spec = this.spec();
                let allowed_tools = spec.allowed_tools();
                let schemas = this
                    .tools
                    .schemas_matching(|name| allowed_tools.is_allowed(name));
                let capabilities = this.capability_snapshot(spec.as_ref());
                let plan = this.execution_context.plan_handle().for_prompt();
                let system_bytes = plain_message_bytes(&system_message(
                    spec.system_prompt(),
                    this.execution_context.workspace_root(),
                    &capabilities,
                ));
                let schema_bytes = serde_json::to_vec(&schemas)
                    .map_err(|error| {
                        AgentError::Configuration(format!(
                            "unable to size tool schemas: {error}"
                        ))
                    })?
                    .len();
                let plan_bytes = plan
                    .as_ref()
                    .map_or(0, |plan| plain_message_bytes(plan));
                let overhead_bytes = system_bytes
                    .saturating_add(schema_bytes)
                    .saturating_add(plan_bytes);
                let mode = this.compaction_mode();
                let resolved = spec.resolved_history_budget();
                let mut automatic_sizing = None;
                let mut context_window_tokens = spec.context_window_tokens();
                let mut advertised_output_tokens = None;
                let budget_source;
                let budget = match resolved {
                    ResolvedHistoryBudget::Explicit(bytes) => {
                        budget_source = ContextBudgetSource::Explicit;
                        Some(bytes)
                    }
                    ResolvedHistoryBudget::Automatic {
                        context_tokens,
                        max_output_tokens,
                    } => {
                        context_window_tokens = Some(context_tokens);
                        advertised_output_tokens = max_output_tokens;
                        if mode.bounds_history() {
                            let sizing = ResolvedHistoryBudget::automatic_sizing(
                                context_tokens,
                                max_output_tokens,
                                system_bytes,
                                schema_bytes,
                                plan_bytes,
                            )
                            .ok_or_else(|| {
                                AgentError::Configuration(format!(
                                    "model context window ({context_tokens} tokens) is too small after output and request overhead"
                                ))
                            })?;
                            automatic_sizing = Some(sizing);
                            budget_source = ContextBudgetSource::Automatic;
                            Some(sizing.history_budget_bytes)
                        } else {
                            budget_source = ContextBudgetSource::Unbounded;
                            None
                        }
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

                let assembler = ContextAssembler {
                    system_prompt: spec.system_prompt(),
                    workspace_root: this.execution_context.workspace_root(),
                    capabilities: &capabilities,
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
                    this.execution_context.forget_call(call_id);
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
                    // Silent trimming is what made a runaway session look like a
                    // model problem: the agent kept re-reading files it had
                    // already read, because the evidence had been dropped out
                    // from under it and nothing said so.
                    this.event_tx
                        .send(AgentEvent::Progress(prepared.notice(budget)))
                        .await?;
                }
                let history = prepared.messages;
                let mut assistant_text = String::new();
                let mut reasoning_text = String::new();
                let mut calls = Vec::new();
                let mut tool_call_drafts: HashMap<u32, (String, Instant)> = HashMap::new();
                let mut phase = LlmPhase::Connecting;
                let mut stream = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        input_tx.send(AgentInput::LlmCancelled).await?;
                        return Ok::<(), AgentError>(());
                    }
                    result = tokio::time::timeout(
                        model_silence_timeout,
                        provider.stream(&history, &schemas, this.request_options()),
                    ) => {
                        match result {
                            Ok(stream) => stream.map_err(|error| this.provider_error(error))?,
                            Err(_) => return Err(this.provider_error(ProviderError::TimedOut {
                                provider: provider.name().to_string(),
                                phase: ProviderTimeoutPhase::InitialResponse,
                                timeout: model_silence_timeout,
                            })),
                        }
                    },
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
                            input_tx.send(AgentInput::LlmCancelled).await?;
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
                                // Computed before the move: `assistant_text`
                                // is consumed by the save below.
                                let produced_text = !assistant_text.is_empty();
                                let response = assistant_text.clone();
                                save_assistant_turn(
                                    this.history_store.as_ref(),
                                    &session_id,
                                    assistant_text,
                                    reasoning_text,
                                    calls.clone(),
                                )
                                .await?;
                                input_tx.send(AgentInput::LlmCompleted {
                                    calls,
                                    response,
                                    // The stream closed without ever saying
                                    // why (no `Done` event).
                                    stop_reason: None,
                                    produced_text,
                                    // Usage rides on `Done`, which never
                                    // arrived. This request contributes
                                    // nothing to the token budget — the
                                    // alternative, refusing to continue, would
                                    // turn a provider quirk into a failure.
                                    usage: None,
                                })
                                .await?;
                                return Ok(());
                            };
                            let event = match event {
                                Ok(event) => event,
                                Err(error) => {
                                    save_assistant_turn(
                                        this.history_store.as_ref(),
                                        &session_id,
                                        assistant_text,
                                        reasoning_text,
                                        Vec::new(),
                                    )
                                    .await?;
                                    return Err(this.provider_error(error));
                                }
                            };
                            match event {
                                StreamEvent::TextChunk(chunk) => {
                                    if phase != LlmPhase::Streaming {
                                        input_tx.send(AgentInput::StreamingStarted).await?;
                                        phase = LlmPhase::Streaming;
                                    }
                                    assistant_text.push_str(&chunk);
                                    this.emit(AgentEvent::TextChunk(chunk)).await?;
                                }
                                StreamEvent::ReasoningChunk(chunk) => {
                                    if phase != LlmPhase::Reasoning {
                                        input_tx.send(AgentInput::ReasoningStarted).await?;
                                        phase = LlmPhase::Reasoning;
                                    }
                                    reasoning_text.push_str(&chunk);
                                    this.emit(AgentEvent::ReasoningChunk(chunk)).await?;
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
                                        this.emit(AgentEvent::ToolCallPreparing {
                                            name: draft.name.clone(),
                                            args_bytes: draft.args_bytes,
                                        })
                                        .await?;
                                        tool_call_drafts.insert(draft.index, (draft.name, now));
                                    }
                                }
                                StreamEvent::ToolCalls(mut stream_calls) => calls.append(&mut stream_calls),
                                StreamEvent::Done { stop_reason, usage } => {
                                    tracing::info!(
                                        session_id,
                                        assembled_request_bytes,
                                        prompt_tokens = usage.as_ref().map(|usage| usage.input_tokens),
                                        output_tokens = usage.as_ref().map(|usage| usage.output_tokens),
                                        "context request usage observation"
                                    );
                                    if let Some(usage) = &usage {
                                        this.emit(AgentEvent::StreamUsage {
                                            input_tokens: usage.input_tokens,
                                            output_tokens: usage.output_tokens,
                                            cached_input_tokens: usage.cached_input_tokens,
                                            cache_write_tokens: usage.cache_write_tokens,
                                        }).await?;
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
                                    let produced_text = !assistant_text.is_empty();
                                    let response = assistant_text.clone();
                                    save_assistant_turn(
                                        this.history_store.as_ref(),
                                        &session_id,
                                        assistant_text,
                                        reasoning_text,
                                        calls.clone(),
                                    )
                                    .await?;
                                    input_tx.send(AgentInput::LlmCompleted {
                                        calls,
                                        response,
                                        stop_reason: Some(stop_reason),
                                        produced_text,
                                        usage,
                                    })
                                    .await?;
                                    return Ok(());
                                }
                                StreamEvent::Error(error) => {
                                    save_assistant_turn(
                                        this.history_store.as_ref(),
                                        &session_id,
                                        assistant_text,
                                        reasoning_text,
                                        Vec::new(),
                                    )
                                    .await?;
                                    return Err(this.provider_error(error));
                                }
                            }
                        }
                    }
                }
            }
            .await;

            if let Err(error) = outcome
                && let Err(send_error) = input_tx.send(AgentInput::LlmFailed(error)).await
            {
                tracing::debug!(%send_error, "LLM task could not report its failure");
            }
            Ok(())
        })
    }

    fn provider_error(&self, error: crate::providers::ProviderError) -> AgentError {
        if self.compaction_mode() == CompactionMode::Off
            && !matches!(&error, ProviderError::TimedOut { .. })
        {
            AgentError::Failure(format!(
                "{error}. Automatic context bounds are disabled; use `/compact summarize` to enable summarization and a history budget"
            ))
        } else {
            AgentError::from(error)
        }
    }

    /// Spawns a background task that executes a single tool call and reports
    /// the outcome back on the input channel.
    ///
    /// `run_loop` guarantees that only allowed tool calls reach this method
    /// (filtered via `self.spec().allowed_tools().is_allowed(name)` before
    /// spawning). No permission check is performed here.
    ///
    /// A failed call is not a failed turn: the error is saved as the tool
    /// message the model will read, so it can correct itself on the next turn
    /// rather than the FSM faulting the session.
    ///
    /// The calls of one turn run concurrently. `run_loop` keeps each
    /// `JoinHandle` keyed by `call.id` so `CancelRequested` can abort them
    /// without waiting for a tool that may never return.
    fn spawn_tool_task(
        self: &Arc<Self>,
        session_id: &str,
        call: ToolCall,
        grant: crate::tools::ExecutionGrant,
        input_tx: mpsc::Sender<AgentInput>,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let this = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let id = call.id.clone();
            let name = call.name.clone();
            let failure_tx = input_tx.clone();
            let result: Result<()> = async {
                this.emit(AgentEvent::ToolStarted {
                    id: id.as_str().to_string(),
                    name: name.clone(),
                    args: call.args.clone(),
                })
                .await?;

                let result = this
                    .tools
                    .execute_call(&call, &this.execution_context, grant)
                    .await;
                let (output, status, input) = match result {
                    Ok(output) => {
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
                this.history_store
                    .save_message(
                        &session_id,
                        Message {
                            role: Role::Tool,
                            content: output.clone(),
                            tool_call_id: Some(id.as_str().to_string()),
                            tool_calls: Vec::new(),
                            reasoning: None,
                            tool_status: Some(status.into()),
                        },
                    )
                    .await
                    .map_err(|error| {
                        AgentError::Failure(format!(
                            "tool result for {} could not be persisted: {error}",
                            id.as_str()
                        ))
                    })?;
                this.emit(AgentEvent::ToolResult {
                    id: id.as_str().to_string(),
                    name,
                    output: output.clone(),
                    status,
                })
                .await?;
                input_tx.send(input).await?;
                Ok(())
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
            Ok(())
        })
    }
}

/// Tool calls dispatched per LLM model-request, or 0.0 before the first turn.
///
/// The headline number for whether a run is using its turn budget well. One
/// call per turn means independent work is being serialized — the system
/// message tells the model that a response's calls run concurrently (see
/// [`system_message`]), and this is how you find out whether it listened.
/// Why `run_loop` woke up.
///
/// The actor has exactly two sources of work — an input, or the prompt turn
/// running out of active time — and collapsing them into one type keeps the
/// `select!` out of the loop body, where transition, persistence, and dispatch
/// already live.
#[derive(Debug)]
enum Wake {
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
fn preempts_budget(input: &AgentInput) -> bool {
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
fn drain_prompt_turn_inputs(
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

async fn save_assistant_turn(
    history_store: &History,
    session_id: &str,
    content: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
) -> Result<()> {
    if content.is_empty() && reasoning.is_empty() && tool_calls.is_empty() {
        return Ok(());
    }
    history_store
        .save_message(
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
        .map_err(AgentError::from)
}

fn unresolved_calls(state: &AgentState) -> Vec<ToolCallId> {
    match state {
        AgentState::AwaitingApproval { calls, .. } => {
            calls.iter().map(|call| call.id.clone()).collect()
        }
        AgentState::ExecutingTools { pending } => pending.iter().cloned().collect(),
        AgentState::Idle | AgentState::AwaitingLlm { .. } | AgentState::Faulted(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentEvent, AgentInput, CompactionContinuation, CompactionFailure,
        CompactionHistorySnapshot, SystemTime, VecDeque, await_compaction_continuation,
        drain_prompt_turn_inputs, preempts_budget, resolve_grant, selected_user_prompts_are_pinned,
    };
    use crate::providers::ToolCallId;
    use crate::store::HistoryStore;
    use crate::tools::{
        ApprovalPolicy, ApprovalReason, ExecutionPolicy, GrantKey, GrantResolution, GrantScope,
        PermissionRule,
    };
    use async_stream::stream;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[derive(Debug, Clone)]
    struct ProbeRequest {
        history: Vec<crate::history::Message>,
        options: crate::providers::LlmRequestOptions,
    }

    #[derive(Debug, Default)]
    struct CompactionProbe {
        requests: std::sync::Mutex<Vec<ProbeRequest>>,
    }

    impl crate::registry::Named for CompactionProbe {
        fn name(&self) -> &'static str {
            "compaction-probe"
        }
    }

    #[async_trait]
    impl crate::providers::LlmProvider for CompactionProbe {
        async fn stream(
            &self,
            history: &[crate::history::Message],
            _tools: &[serde_json::Value],
            options: crate::providers::LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError>
        {
            let is_summary = history
                .first()
                .is_some_and(|message| message.content == super::SUMMARY_SYSTEM_PROMPT);
            self.requests.lock().unwrap().push(ProbeRequest {
                history: history.to_vec(),
                options,
            });
            let response = if is_summary {
                format!(
                    "## Task and constraints\n{}",
                    "The repeated prompt is active work; preserve decisions and next steps. "
                        .repeat(8)
                )
            } else {
                "Continued from the current context.".to_string()
            };
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::TextChunk(response));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            }))
        }
    }

    #[derive(Debug, Default)]
    struct BlockingSummaryProbe {
        calls: std::sync::atomic::AtomicUsize,
        summary_started: tokio::sync::Notify,
    }

    impl crate::registry::Named for BlockingSummaryProbe {
        fn name(&self) -> &'static str {
            "blocking-summary-probe"
        }
    }

    #[async_trait]
    impl crate::providers::LlmProvider for BlockingSummaryProbe {
        async fn stream(
            &self,
            history: &[crate::history::Message],
            _tools: &[serde_json::Value],
            _options: crate::providers::LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError>
        {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let is_summary = history
                .first()
                .is_some_and(|message| message.content == super::SUMMARY_SYSTEM_PROMPT);
            if is_summary {
                self.summary_started.notify_one();
            }
            Ok(Box::pin(stream! {
                if is_summary {
                    std::future::pending::<()>().await;
                } else {
                    yield Ok(crate::providers::StreamEvent::TextChunk(
                        "unexpected ordinary request".to_string(),
                    ));
                    yield Ok(crate::providers::StreamEvent::Done {
                        stop_reason: crate::providers::StopReason::EndTurn,
                        usage: None,
                    });
                }
            }))
        }
    }

    fn probe_message(
        role: crate::history::Role,
        content: impl Into<String>,
    ) -> crate::history::Message {
        crate::history::Message {
            role,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }
    }

    async fn run_probe_turn(
        session_id: &'static str,
        store: Arc<crate::history::History>,
        provider: Arc<CompactionProbe>,
    ) -> (Vec<ProbeRequest>, Vec<super::ContextSnapshot>) {
        let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
        providers.register("compaction-probe", provider.clone());
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(super::AgentRunner::new(
            store,
            providers,
            crate::registry::Registry::new(),
            crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "compaction-probe".to_string(),
                system_prompt: "You are a test agent.".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        ));
        let running = runner.clone();
        let loop_task = tokio::spawn(async move { running.run_loop(session_id, input_rx).await });
        input_tx
            .send(AgentInput::Prompt("new turn".to_string()))
            .await
            .unwrap();
        let mut snapshots = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event_rx.recv().await {
                    Some(AgentEvent::ContextSnapshot(snapshot)) => snapshots.push(snapshot),
                    Some(AgentEvent::PromptTurnComplete { .. }) => break,
                    Some(_) => {}
                    None => break,
                }
            }
        })
        .await
        .expect("the probe turn should complete");
        runner.shutdown().await.unwrap();
        loop_task.await.unwrap().unwrap();
        (provider.requests.lock().unwrap().clone(), snapshots)
    }

    fn selected_user(id: i64, text: &str) -> crate::store::IdentifiedHistoryEntry {
        crate::store::IdentifiedHistoryEntry {
            id: crate::history::MessageId::from(id),
            entry: crate::history::HistoryEntry::Message(crate::history::Message {
                role: crate::history::Role::User,
                content: text.to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            }),
        }
    }

    fn checkpointed_history() -> crate::store::CompactedHistory {
        crate::store::CompactedHistory {
            checkpoint: Some(crate::store::Checkpoint {
                id: crate::history::MessageId::from(10),
                covers_through_id: crate::history::MessageId::from(8),
                content: "checkpoint".to_string(),
            }),
            pinned: vec![selected_user(1, "same text").entry.into_message()],
            ..crate::store::CompactedHistory::default()
        }
    }

    #[test]
    fn pinned_prompt_deferral_tracks_which_rows_reconstruction_will_keep() {
        let no_checkpoint = crate::store::CompactedHistory::default();
        let one = [selected_user(1, "opening")];
        let two = [selected_user(1, "opening"), selected_user(2, "followup")];
        let three = [
            selected_user(1, "opening"),
            selected_user(2, "followup"),
            selected_user(3, "latest"),
        ];

        assert!(selected_user_prompts_are_pinned(
            &no_checkpoint,
            &one,
            false
        ));
        assert!(selected_user_prompts_are_pinned(
            &no_checkpoint,
            &two,
            false
        ));
        assert!(!selected_user_prompts_are_pinned(
            &no_checkpoint,
            &three,
            false
        ));
        assert!(selected_user_prompts_are_pinned(&no_checkpoint, &one, true));

        let checkpointed = checkpointed_history();
        assert!(selected_user_prompts_are_pinned(&checkpointed, &one, false));
        let duplicate_prompt_after_coverage = [selected_user(9, "same text")];
        assert!(
            !selected_user_prompts_are_pinned(
                &checkpointed,
                &duplicate_prompt_after_coverage,
                true
            ),
            "a selected row after the old coverage boundary is not the pinned opening row"
        );
        assert!(!selected_user_prompts_are_pinned(
            &checkpointed,
            &two,
            false
        ));
    }

    #[tokio::test]
    async fn prompt_only_deferral_uses_store_boundaries_and_allows_new_covered_rows() {
        let pinned_only = Arc::new(crate::history::History::in_memory().await.unwrap());
        pinned_only
            .save_message(
                "pinned-only",
                probe_message(crate::history::Role::User, "opening task"),
            )
            .await
            .unwrap();
        pinned_only
            .save_message(
                "pinned-only",
                probe_message(crate::history::Role::User, "newer tail task"),
            )
            .await
            .unwrap();
        for _ in 0..10 {
            pinned_only
                .save_message(
                    "pinned-only",
                    probe_message(
                        crate::history::Role::Assistant,
                        "recent work ".repeat(4_500),
                    ),
                )
                .await
                .unwrap();
        }
        let pinned_only_provider = Arc::new(CompactionProbe::default());
        let (requests, snapshots) =
            run_probe_turn("pinned-only", pinned_only, pinned_only_provider).await;
        assert_eq!(requests.len(), 1);
        assert_ne!(requests[0].history[0].content, super::SUMMARY_SYSTEM_PROMPT);
        assert!(
            snapshots[0].active_pressure_bytes > snapshots[0].compaction_threshold_bytes.unwrap()
        );

        let store = Arc::new(crate::history::History::in_memory().await.unwrap());
        store
            .save_message(
                "duplicate-after-checkpoint",
                probe_message(crate::history::Role::User, "same opening task"),
            )
            .await
            .unwrap();
        store
            .save_message(
                "duplicate-after-checkpoint",
                probe_message(
                    crate::history::Role::Assistant,
                    "covered work ".repeat(4_500),
                ),
            )
            .await
            .unwrap();
        let previous_boundary = store
            .checkpoint_boundary("duplicate-after-checkpoint", 0)
            .await
            .unwrap()
            .unwrap();
        store
            .save_checkpoint(
                "duplicate-after-checkpoint",
                previous_boundary,
                "Earlier decisions remain active.",
            )
            .await
            .unwrap();
        store
            .save_message(
                "duplicate-after-checkpoint",
                probe_message(crate::history::Role::User, "same opening task"),
            )
            .await
            .unwrap();
        store
            .save_message(
                "duplicate-after-checkpoint",
                probe_message(crate::history::Role::User, "newer tail task"),
            )
            .await
            .unwrap();
        for _ in 0..10 {
            store
                .save_message(
                    "duplicate-after-checkpoint",
                    probe_message(
                        crate::history::Role::Assistant,
                        "recent work ".repeat(4_500),
                    ),
                )
                .await
                .unwrap();
        }

        let provider = Arc::new(CompactionProbe::default());
        let (requests, snapshots) =
            run_probe_turn("duplicate-after-checkpoint", store.clone(), provider).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].history[0].content, super::SUMMARY_SYSTEM_PROMPT);
        assert!(
            snapshots[0].active_pressure_bytes > snapshots[0].compaction_threshold_bytes.unwrap()
        );
        assert_eq!(
            requests[0].options.max_output_tokens,
            Some(super::SUMMARY_MAX_OUTPUT_TOKENS)
        );
        assert_eq!(
            requests[0]
                .history
                .iter()
                .filter(|message| {
                    message.role == crate::history::Role::User
                        && message.content == "same opening task"
                })
                .count(),
            2
        );
        assert!(
            store
                .load_compacted("duplicate-after-checkpoint")
                .await
                .unwrap()
                .checkpoint
                .is_some()
        );
    }

    #[tokio::test]
    async fn ineffective_checkpoints_do_not_spend_the_runner_failure_budget() {
        let (event_tx, _event_rx) = mpsc::channel(8);
        let (input_tx, _input_rx) = mpsc::channel(8);
        let runner = super::AgentRunner::new(
            Arc::new(crate::history::History::in_memory().await.unwrap()),
            crate::registry::Registry::new(),
            crate::registry::Registry::new(),
            crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx,
            Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "unused".to_string(),
                system_prompt: "test".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        );
        let budget = 800_000;

        for history_bytes in [100_000, 200_000, 400_000] {
            assert!(
                runner
                    .compaction_retry
                    .lock()
                    .unwrap()
                    .may_attempt(history_bytes)
            );
            let history_snapshot = CompactionHistorySnapshot {
                durable_history_bytes: history_bytes,
                protected_prefix_len: 0,
                active_checkpoint_id: None,
                checkpoint_covers_through_id: None,
                active_summary_covered_entries: None,
            };
            let _attempt = runner.compaction_failed(
                "retry-policy",
                Vec::new(),
                history_snapshot,
                budget,
                CompactionFailure::Ineffective {
                    reclaimed_bytes: budget / 5,
                    required_bytes: budget / 4,
                },
            );
            let mut retry = runner
                .compaction_retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!retry.abandoned());
            assert!(!retry.take_abandoned_notice());
        }
        assert!(runner.compaction_retry.lock().unwrap().may_attempt(500_000));
    }

    #[tokio::test]
    async fn cancelling_a_summary_request_sends_no_followup_provider_request() {
        let store = Arc::new(crate::history::History::in_memory().await.unwrap());
        store
            .save_message(
                "cancel-summary",
                probe_message(crate::history::Role::User, "opening"),
            )
            .await
            .unwrap();
        store
            .save_message(
                "cancel-summary",
                probe_message(crate::history::Role::Assistant, "selected work"),
            )
            .await
            .unwrap();
        store
            .save_message(
                "cancel-summary",
                probe_message(crate::history::Role::User, "newer tail task"),
            )
            .await
            .unwrap();
        for _ in 0..10 {
            store
                .save_message(
                    "cancel-summary",
                    probe_message(
                        crate::history::Role::Assistant,
                        "recent work ".repeat(4_500),
                    ),
                )
                .await
                .unwrap();
        }

        let provider = Arc::new(BlockingSummaryProbe::default());
        let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
        providers.register("blocking-summary-probe", provider.clone());
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(super::AgentRunner::new(
            store.clone(),
            providers,
            crate::registry::Registry::new(),
            crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "blocking-summary-probe".to_string(),
                system_prompt: "You are a test agent.".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        ));
        let running = runner.clone();
        let loop_task =
            tokio::spawn(async move { running.run_loop("cancel-summary", input_rx).await });
        let summary_started = provider.summary_started.notified();
        input_tx
            .send(AgentInput::Prompt("new turn".to_string()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), summary_started)
            .await
            .expect("the summary provider call should start");
        runner.cancel().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(event_rx.recv().await, Some(AgentEvent::PromptTurnCancelled)) {
                    break;
                }
            }
        })
        .await
        .expect("cancellation should close the prompt turn");
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(
            store
                .load_compacted("cancel-summary")
                .await
                .unwrap()
                .checkpoint
                .is_none()
        );
        runner.shutdown().await.unwrap();
        loop_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancellation_while_waiting_for_compaction_ack_stops_before_primary_request() {
        let store = Arc::new(crate::history::History::in_memory().await.unwrap());
        for (role, content) in [
            (crate::history::Role::User, "opening".to_string()),
            (crate::history::Role::Assistant, "selected work".to_string()),
            (crate::history::Role::User, "newer tail task".to_string()),
        ] {
            store
                .save_message("finish-ack-cancel", probe_message(role, content))
                .await
                .unwrap();
        }
        for _ in 0..10 {
            store
                .save_message(
                    "finish-ack-cancel",
                    probe_message(
                        crate::history::Role::Assistant,
                        "recent work ".repeat(4_500),
                    ),
                )
                .await
                .unwrap();
        }
        store
            .save_message(
                "finish-ack-cancel",
                probe_message(crate::history::Role::User, "current turn"),
            )
            .await
            .unwrap();

        let provider = Arc::new(CompactionProbe::default());
        let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
        providers.register("compaction-probe", provider.clone());
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (input_tx, mut input_rx) = mpsc::channel(16);
        let runner = Arc::new(super::AgentRunner::new(
            store,
            providers,
            crate::registry::Registry::new(),
            crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "compaction-probe".to_string(),
                system_prompt: "You are a test agent.".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        ));
        let cancel = tokio_util::sync::CancellationToken::new();
        let worker = runner.spawn_llm_task(
            "finish-ack-cancel",
            input_tx,
            cancel.clone(),
            Duration::from_secs(5),
        );

        match tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
            .await
            .expect("the worker requests its auxiliary budget reservation")
            .expect("the worker stays connected")
        {
            AgentInput::CompactionStarted { decision, .. } => decision
                .expect("the worker awaits an actor decision")
                .send(super::CompactionBudgetDecision::Proceed)
                .expect("the worker is waiting for the decision"),
            unexpected => panic!("expected CompactionStarted, got {unexpected:?}"),
        }

        let continuation_ack = match tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
            .await
            .expect("the summary must finish streaming")
            .expect("the worker stays connected")
        {
            AgentInput::CompactionFinished { continue_turn, .. } => {
                cancel.cancel();
                continue_turn
            }
            unexpected => panic!("unexpected worker input before finish ack: {unexpected:?}"),
        };
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
                .await
                .expect("cancellation is reported to the actor")
                .expect("the worker stays connected"),
            AgentInput::LlmCancelled
        ));
        drop(continuation_ack);
        worker.await.unwrap().unwrap();
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].history[0].content, super::SUMMARY_SYSTEM_PROMPT);
    }

    #[tokio::test]
    async fn compaction_acknowledgement_distinguishes_stop_from_user_cancellation() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        continue_tx.send(false).unwrap();
        assert!(matches!(
            await_compaction_continuation(continue_rx, &cancel).await,
            Ok(CompactionContinuation::StopTurn)
        ));

        let cancel = tokio_util::sync::CancellationToken::new();
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        continue_tx.send(true).unwrap();
        assert!(matches!(
            await_compaction_continuation(continue_rx, &cancel).await,
            Ok(CompactionContinuation::Continue)
        ));

        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let (_continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        assert!(matches!(
            await_compaction_continuation(continue_rx, &cancel).await,
            Ok(CompactionContinuation::Cancelled)
        ));
    }

    /// R02. Adding a provider mid-session republishes the registry; the
    /// credential policy was computed once at launch and never moved, so the
    /// new provider authenticated with a variable `bash` could still read.
    ///
    /// Driven through `reload_providers` and a real child process, because
    /// that is the crossing: asserting on the policy's own accessor would
    /// pass even if the exclusion never reached a spawned command.
    #[tokio::test]
    async fn reloading_providers_hides_the_new_credential_from_the_next_command() {
        use crate::tools::{ExecutionContext, ExecutionGrant, Tool, bash::BashTool};

        let workspace = tempfile::tempdir().unwrap();
        let control = "PLUTO_RELOAD_CONTROL_TEST";
        let added = "PLUTO_RELOAD_SECRET_TEST";
        let prior = "PLUTO_RELOAD_PRIOR_TEST";
        // SAFETY: unique test-only names avoid interference with other tests.
        unsafe {
            std::env::set_var(control, "control-visible");
            std::env::set_var(added, "added-secret");
            std::env::set_var(prior, "prior-secret");
        }
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (input_tx, _input_rx) = mpsc::channel(16);
        let context = ExecutionContext::with_policy(
            workspace.path().to_path_buf(),
            ExecutionPolicy::new(Duration::from_secs(10), 4_096, vec![prior.to_string()]).unwrap(),
        );
        let runner = super::AgentRunner::new(
            std::sync::Arc::new(crate::history::History::in_memory().await.unwrap()),
            crate::registry::Registry::new(),
            crate::registry::Registry::new(),
            context,
            event_tx,
            input_tx,
            std::sync::Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "mock".to_string(),
                system_prompt: "test".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        );
        let command = format!(
            "printf '%s:%s:%s' \"${control}\" \"${{{added}-unset}}\" \"${{{prior}-unset}}\""
        );
        let run = async || {
            BashTool
                .execute(
                    &serde_json::json!({"command": &command, "execution": "host"}).to_string(),
                    runner.execution_context(),
                    ExecutionGrant::host_approved(),
                )
                .await
                .unwrap()
                .content
        };

        let before = run().await;
        runner.reload_providers(
            crate::registry::Registry::new(),
            std::sync::Arc::new(|_: &crate::agent::AgentSelection| unreachable!("not resolved")),
            vec![added.to_string()],
        );
        let after = run().await;

        unsafe {
            std::env::remove_var(control);
            std::env::remove_var(added);
            std::env::remove_var(prior);
        }
        assert!(
            before.contains("added-secret"),
            "the variable was not readable to begin with, so the reload proves nothing: {before}"
        );
        assert!(
            after.contains("control-visible:"),
            "the command did not run after the reload: {after}"
        );
        assert!(!after.contains("added-secret"), "{after}");
        // The union half: a reload publishes the names the *new* registry
        // reads, and a credential from before it must not become readable
        // because a provider was retired while its request was still live.
        assert!(!before.contains("prior-secret"), "{before}");
        assert!(!after.contains("prior-secret"), "{after}");
    }

    #[test]
    fn diagnostic_kinds_are_stable_snake_case_and_ignore_payloads() {
        let event = AgentEvent::PromptTurnComplete {
            response: "secret response".to_string(),
        };
        let input = AgentInput::AgentSwitchRequested {
            agent: "secret agent".to_string(),
        };

        let event_kind: &'static str = (&event).into();
        let input_kind: &'static str = (&input).into();

        assert_eq!(event_kind, "prompt_turn_complete");
        assert_eq!(input_kind, "agent_switch_requested");
    }

    /// Ending a prompt turn invalidates its background traffic but says nothing
    /// about what the frontend asked for. A `ShutdownRequested` swallowed here
    /// leaves the actor running with nobody left to stop it, and its owner
    /// waiting on a join that never completes.
    #[tokio::test]
    async fn cleanup_drops_prompt_turn_traffic_and_keeps_control_inputs() {
        let (tx, mut rx) = mpsc::channel(16);
        for input in [
            AgentInput::ToolCompleted {
                id: ToolCallId::from("settled"),
                result: "output".to_string(),
            },
            AgentInput::AgentSwitchRequested {
                agent: "plan".to_string(),
            },
            AgentInput::StreamingStarted,
            AgentInput::ShutdownRequested,
            AgentInput::LlmCancelled,
        ] {
            tx.send(input).await.expect("queue input");
        }

        let mut deferred = VecDeque::new();
        drain_prompt_turn_inputs(&mut rx, &mut deferred, "test");

        // Order is preserved: a switch queued before a shutdown is still
        // applied before the actor stops.
        assert!(matches!(
            deferred.pop_front(),
            Some(AgentInput::AgentSwitchRequested { agent }) if agent == "plan"
        ));
        assert!(matches!(
            deferred.pop_front(),
            Some(AgentInput::ShutdownRequested)
        ));
        assert!(
            deferred.is_empty(),
            "only control inputs may survive a prompt turn's cleanup"
        );
    }

    /// The tie-break list is deliberately short, and each omission is a
    /// decision: an input that merely reports on finished work must never be
    /// able to outrank an expired budget, or a busy queue could postpone
    /// enforcement indefinitely.
    #[test]
    fn only_control_inputs_outrank_an_expired_budget() {
        assert!(preempts_budget(&AgentInput::CancelRequested));
        assert!(preempts_budget(&AgentInput::ShutdownRequested));
        assert!(preempts_budget(&AgentInput::AgentSwitchRequested {
            agent: "plan".to_string()
        }));

        assert!(!preempts_budget(&AgentInput::StreamingStarted));
        assert!(!preempts_budget(&AgentInput::LlmCancelled));
        assert!(!preempts_budget(&AgentInput::ToolCompleted {
            id: ToolCallId::from("call"),
            result: String::new(),
        }));
        assert!(!preempts_budget(&AgentInput::Prompt("later".to_string())));
    }

    fn session_rule(reason: ApprovalReason, command: &str) -> PermissionRule {
        PermissionRule::from_call(
            "bash",
            reason,
            GrantKey::for_shell_command(command),
            GrantScope::Session,
        )
        .expect("a plain command is describable")
    }

    #[test]
    fn ask_without_a_session_grant_requires_approval() {
        let policy = ExecutionPolicy::default();

        assert_eq!(
            resolve_grant(
                &policy,
                &[],
                SystemTime::now(),
                "bash",
                ApprovalReason::SandboxUnavailable,
                &GrantKey::for_shell_command("cargo test"),
            ),
            GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
        );
    }

    #[test]
    fn auto_approve_resolves_without_a_session_grant() {
        let policy = ExecutionPolicy::default().with_approval(ApprovalPolicy::AutoApprove);

        assert_eq!(
            resolve_grant(
                &policy,
                &[],
                SystemTime::now(),
                "bash",
                ApprovalReason::ExplicitHostRequest,
                &GrantKey::for_shell_command("cargo test"),
            ),
            GrantResolution::AutoApproved(ApprovalReason::ExplicitHostRequest)
        );
    }

    #[test]
    fn a_session_grant_matches_the_tool_reason_and_command() {
        let policy = ExecutionPolicy::default();
        let rules = [session_rule(
            ApprovalReason::SandboxUnavailable,
            "cargo test",
        )];

        assert_eq!(
            resolve_grant(
                &policy,
                &rules,
                SystemTime::now(),
                "bash",
                ApprovalReason::SandboxUnavailable,
                &GrantKey::for_shell_command("cargo test --lib"),
            ),
            GrantResolution::AutoApproved(ApprovalReason::SandboxUnavailable)
        );
    }

    #[test]
    fn a_session_grant_does_not_cross_approval_reasons() {
        let policy = ExecutionPolicy::default();
        let rules = [session_rule(
            ApprovalReason::SandboxUnavailable,
            "cargo test",
        )];

        assert_eq!(
            resolve_grant(
                &policy,
                &rules,
                SystemTime::now(),
                "bash",
                ApprovalReason::ExplicitHostRequest,
                &GrantKey::for_shell_command("cargo test"),
            ),
            GrantResolution::NeedsAsk(ApprovalReason::ExplicitHostRequest)
        );
    }

    /// The defect this rewrite exists to fix: approving one `bash` call used to
    /// authorize every later `bash` call, whatever it ran.
    #[test]
    fn a_session_grant_does_not_cover_an_unrelated_command() {
        let policy = ExecutionPolicy::default();
        let rules = [session_rule(
            ApprovalReason::SandboxUnavailable,
            "cargo test",
        )];
        let resolve = |command: &str| {
            resolve_grant(
                &policy,
                &rules,
                SystemTime::now(),
                "bash",
                ApprovalReason::SandboxUnavailable,
                &GrantKey::for_shell_command(command),
            )
        };

        assert_eq!(
            resolve("rm -rf /"),
            GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
        );
        // Chained, so the grant's prefix is intact and the payload is not.
        assert_eq!(
            resolve("cargo test && rm -rf /"),
            GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
        );
    }

    #[test]
    fn an_expired_rule_does_not_resolve() {
        let policy = ExecutionPolicy::default();
        let now = SystemTime::now();
        let rules = [PermissionRule::from_call(
            "bash",
            ApprovalReason::SandboxUnavailable,
            GrantKey::for_shell_command("cargo test"),
            GrantScope::Workspace {
                expires_at: now - Duration::from_secs(1),
            },
        )
        .expect("a plain command is describable")];

        assert_eq!(
            resolve_grant(
                &policy,
                &rules,
                now,
                "bash",
                ApprovalReason::SandboxUnavailable,
                &GrantKey::for_shell_command("cargo test"),
            ),
            GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
        );
    }

    /// An expired rule must not shadow a live one that also covers the call.
    #[test]
    fn a_live_rule_resolves_alongside_an_expired_one() {
        let policy = ExecutionPolicy::default();
        let now = SystemTime::now();
        let expired = PermissionRule::from_call(
            "bash",
            ApprovalReason::SandboxUnavailable,
            GrantKey::for_shell_command("cargo test"),
            GrantScope::Workspace {
                expires_at: now - Duration::from_secs(1),
            },
        )
        .expect("a plain command is describable");
        let rules = [
            expired,
            session_rule(ApprovalReason::SandboxUnavailable, "cargo test"),
        ];

        assert_eq!(
            resolve_grant(
                &policy,
                &rules,
                now,
                "bash",
                ApprovalReason::SandboxUnavailable,
                &GrantKey::for_shell_command("cargo test"),
            ),
            GrantResolution::AutoApproved(ApprovalReason::SandboxUnavailable)
        );
    }
}
