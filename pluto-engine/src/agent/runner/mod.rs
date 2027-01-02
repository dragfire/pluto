//! Agent execution engine (`AgentRunner`): actor loop, turn state, compaction
//! orchestration, provider/model selection, permission grants, and background
//! task spawning.

mod actor;
mod approval;
mod compaction;
mod frame;
mod grants;
mod selection;
mod subagent;
mod tasks;
mod turn;

#[cfg(test)]
mod approval_tests;
#[cfg(test)]
mod background_tests;
#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod children_wait_tests;
#[cfg(test)]
mod external_access_tests;
#[cfg(test)]
mod external_files_tests;
#[cfg(test)]
mod external_scope_tests;
#[cfg(test)]
mod mcp_loading_tests;
#[cfg(test)]
mod recall_result_tests;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::mpsc;

pub(crate) use self::grants::SharedApprovalGrants;
pub(crate) use self::selection::ChildRuntimeSnapshot;
use self::selection::{Active, ProviderSnapshot};
pub use self::selection::{AgentSelection, SpecResolver};
#[cfg(test)]
use self::subagent::MAX_COMPLETION_NOTICE_ATTEMPTS;
use self::subagent::OneRunMode;
#[cfg(test)]
use self::tasks::LlmTaskControls;
#[cfg(test)]
use self::turn::{TurnState, Wake};
#[cfg(test)]
use super::budget::PromptTurnBudgetTracker;
use super::compaction::CompactionRetry;
#[cfg(test)]
use super::protocol::MAX_PENDING_STEERS;
use super::protocol::{
    AgentEvent, AgentInput, AgentState, ApprovalDecision, CompactionFailure, SteerRequest,
};
use super::spec::{Agent, ToolFilter};
use super::tool_pattern::ToolPattern;
use super::{AgentError, Result};
use crate::agent::child::ChildActivitySink;
use crate::agent::child::SubagentRuntimeBridge;
use crate::config::{CompactionMode, ReasoningEffort, RetryConfig};
use crate::context::SessionPromptSnapshot;
use crate::history::{History, Message, MessageId, Role};
use crate::instructions::Deliveries;
use crate::mcp::McpRuntime;
use crate::providers::{LlmProviderRegistry, ToolCall, ToolCallId};
use crate::skills::{SKILL_TOOL_NAMES, SkillCatalog};
use crate::store::{HistoryStore as _, WorkspaceKey};
use crate::tools::{ExecutionContext, ToolRegistry};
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

// ---------------------------------------------------------------------------
// AgentRunner (the engine — infrastructure)
// ---------------------------------------------------------------------------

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
    /// Grant mirrors shared with every child runner in this session.
    grants: SharedApprovalGrants,
    /// Where this runner's grants are scoped, derived once from the execution
    /// context so the store key and the confinement root cannot drift apart.
    workspace: WorkspaceKey,
    prompt_snapshot: Arc<SessionPromptSnapshot>,
    /// Nested instruction files this runner's history carries.
    instruction_deliveries: Deliveries,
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
    /// How a model request that fails before any of its response was used is
    /// retried. Fixed for the runner's life: it is set once from configuration
    /// and nothing in a session changes it.
    retry: RetryConfig,
    subagent_runtime: RwLock<Option<Arc<dyn SubagentRuntimeBridge>>>,
    one_run: Option<Arc<OneRunMode>>,
    child_activity_sink: Arc<Mutex<Option<ChildActivitySink>>>,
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
            .field("grants", &self.grants)
            .field("trim_reported", &self.trim_reported)
            .field("compaction_mode", &self.compaction_mode)
            .field("compaction_retry", &self.compaction_retry)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl AgentRunner {
    pub fn new(
        history_store: Arc<History>,
        llm_providers: LlmProviderRegistry,
        tools: ToolRegistry,
        mut execution_context: ExecutionContext,
        event_tx: mpsc::Sender<AgentEvent>,
        input_tx: mpsc::Sender<AgentInput>,
        spec: Arc<dyn Agent>,
    ) -> Self {
        let progress_tx = event_tx.clone();
        let child_activity_sink = Arc::new(Mutex::new(None::<ChildActivitySink>));
        let observed_child_activity = Arc::clone(&child_activity_sink);
        execution_context.set_mutation_progress_observer(move |update| {
            let sink = observed_child_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match update {
                crate::tools::context::MutationLockUpdate::Waiting(contention) => {
                    if let Some(sink) = sink {
                        sink.transition(crate::agent::child::ChildActivityState::WaitingWriter {
                            holder: contention.holder.clone(),
                        });
                    }
                    let detail = format!(
                        "Waiting to write {}; held by {}",
                        contention.path, contention.holder
                    );
                    match progress_tx.try_send(AgentEvent::Progress(detail)) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => tracing::warn!(
                            path = %contention.path,
                            holder = %contention.holder,
                            waiter = %contention.waiter,
                            "mutation lock progress event was dropped because the event channel is full"
                        ),
                        Err(mpsc::error::TrySendError::Closed(_)) => tracing::warn!(
                            path = %contention.path,
                            holder = %contention.holder,
                            waiter = %contention.waiter,
                            "mutation lock progress event was dropped because the event channel is closed"
                        ),
                    }
                }
                crate::tools::context::MutationLockUpdate::WaitingEnded { .. } => {
                    if let Some(sink) = sink {
                        sink.transition(crate::agent::child::ChildActivityState::Working);
                    }
                }
                crate::tools::context::MutationLockUpdate::Released { .. } => {}
            }
        });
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
            grants: SharedApprovalGrants::default(),
            workspace,
            prompt_snapshot: Arc::default(),
            instruction_deliveries: Deliveries::default(),
            trim_reported: AtomicUsize::new(0),
            compaction_mode: RwLock::new(CompactionMode::default()),
            compaction_retry: Mutex::new(CompactionRetry::default()),
            pending_compaction_failure: Mutex::new(None),
            retry: RetryConfig::default(),
            subagent_runtime: RwLock::new(None),
            one_run: None,
            child_activity_sink,
        }
    }

    pub(crate) fn with_prompt_snapshot(mut self, snapshot: Arc<SessionPromptSnapshot>) -> Self {
        self.prompt_snapshot = snapshot;
        self
    }

    /// Registers the tools of the MCP servers. They get only the room that the
    /// rest of a request leaves, so this comes after
    /// [`Self::with_prompt_snapshot`].
    pub(crate) fn with_mcp_tools(mut self, mcp: &mut McpRuntime) -> Self {
        let room = self.room_for_more_tools();
        let context_tokens = self.spec().automatic_budget_inputs().0;
        let window_bytes =
            (context_tokens as usize).saturating_mul(crate::context::BYTES_PER_TOKEN);
        crate::tools::mcp::register(&mut self.tools, mcp, room, window_bytes);
        self
    }

    pub(crate) fn prompt_snapshot(&self) -> &Arc<SessionPromptSnapshot> {
        &self.prompt_snapshot
    }

    /// The skills found when this runtime was built, shared with its children.
    pub fn skills(&self) -> &Arc<SkillCatalog> {
        &self.prompt_snapshot.skills
    }

    /// Set the policy for retrying a failed model request. The default retries
    /// twice; `RetryConfig::new(1, ..)` turns retrying off.
    pub fn with_retry_policy(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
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

    /// The result of `call_id` is no longer in the conversation, so what it
    /// established stops being answered for.
    fn forget_call(&self, call_id: &str) {
        self.execution_context.forget_call(call_id);
        self.instruction_deliveries.release(call_id);
    }

    /// The workspace this runner's persisted grants belong to.
    pub fn workspace(&self) -> &WorkspaceKey {
        &self.workspace
    }

    /// Clones the drive-channel sender so a background task can report back.
    fn input_tx(&self) -> mpsc::Sender<AgentInput> {
        self.input_tx.clone()
    }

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

    /// Continue one finished child conversation as a new parent prompt turn.
    ///
    /// The actor returns after it has persisted the user prompt and queued the
    /// exact `delegate` tool occurrence. A parent that became busy before the
    /// actor admitted the request returns a visible error instead of dropping
    /// the follow-up.
    pub async fn continue_subagent(
        &self,
        id: crate::identity::SubagentId,
        prompt: String,
    ) -> Result<()> {
        let (ack, response) = tokio::sync::oneshot::channel();
        self.input_tx
            .send(AgentInput::ContinueSubagent {
                request: super::protocol::SubagentContinuationRequest::new(id, prompt),
                ack: Some(ack),
            })
            .await?;
        response.await.map_err(|_| AgentError::InputChannelClosed)?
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

    /// Answer every call of the approval request that
    /// [`AgentEvent::ApprovalRequested`] announced with these two ids.
    pub async fn resolve_approval(
        &self,
        issuing_message_id: MessageId,
        request_id: impl Into<ToolCallId>,
        decision: ApprovalDecision,
    ) -> Result<()> {
        self.input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id,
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
        issuing_message_id: MessageId,
        request_id: impl Into<ToolCallId>,
        call_id: impl Into<ToolCallId>,
        decision: ApprovalDecision,
    ) -> Result<()> {
        self.input_tx
            .send(AgentInput::ApprovalCallResolved {
                issuing_message_id,
                request_id: request_id.into(),
                call_id: call_id.into(),
                decision,
            })
            .await?;
        Ok(())
    }

    /// Emit an event to the frontend, recording it for diagnostics.
    ///
    /// Three variants log more than their kind; everything else logs only its
    /// kind. That asymmetry is the point. `TextChunk` and `ReasoningChunk` are
    /// ~96% of all events, and their payload is the model's output — spraying
    /// it into a file on disk is exactly what a debug log should not do. But a
    /// `Notice` recorded as a bare `event_kind="notice"` cannot be told apart
    /// from any other notice afterwards, which would leave "the model request
    /// ended without a reply" uncountable; and `usage` is what
    /// distinguishes a provider that returned nothing from a model that spent
    /// its whole output budget in the reasoning channel and had the truncation
    /// reported as `stop`.
    ///
    /// `Error` and `Progress` text can be provider-controlled (an error body, a
    /// retry notice quoting one, a URL), so it follows `payload_logging_enabled`
    /// like every other payload; without it only the length is logged. `Notice`
    /// texts are fixed strings and stay.
    pub async fn emit(&self, event: AgentEvent) -> Result<()> {
        let event_kind: &'static str = (&event).into();
        match &event {
            // `detail`, not `message`: tracing reserves `message` for the
            // event's own text, so recording it under that name replaces
            // "emitting agent event" instead of adding a greppable field.
            AgentEvent::Notice(detail) => {
                tracing::debug!(event_kind, detail = %detail, "emitting agent event");
            }
            AgentEvent::Progress(detail) | AgentEvent::Error(detail) => {
                if crate::providers::payload_logging_enabled() {
                    tracing::debug!(event_kind, detail = %detail, "emitting agent event");
                } else {
                    tracing::debug!(
                        event_kind,
                        detail_bytes = detail.len(),
                        "emitting agent event"
                    );
                }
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
        let selected = path.map(|raw| {
            (
                raw.to_string(),
                self.execution_context.canonicalize_for_ledger_lookup(raw),
            )
        });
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
        if let ToolFilter::Subset(patterns) = self.spec().allowed_tools() {
            for pattern in patterns {
                let name = match &pattern {
                    ToolPattern::Exact(name) => name.as_str(),
                    // The extension behind a namespace may have failed to start.
                    ToolPattern::NamespaceAll { .. } => continue,
                };
                // Registered only when there is a skill, so naming one is not
                // an error without.
                let absent_skill_tool = SKILL_TOOL_NAMES.contains(&name);
                if self.tools.get(name).is_none() && !absent_skill_tool {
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

    /// Whether the active agent may call `name`. Every check of a model's call
    /// goes through here.
    fn may_call(&self, name: &str) -> bool {
        self.spec().allowed_tools().admits_call(&self.tools, name)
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
            if !self.may_call(&call.name) {
                return Err(AgentError::Configuration(format!(
                    "agent '{}' cannot use tool '{}'",
                    self.spec().name(),
                    call.name
                )));
            }
        }
        Ok(())
    }
}
