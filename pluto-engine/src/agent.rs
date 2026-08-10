use std::collections::{HashMap, HashSet};
use std::mem::discriminant;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::config::ReasoningEffort;
use crate::providers::{
    LlmProviderRegistry, LlmRequestOptions, StopReason, StreamEvent, ToolCall, ToolCallId,
};
use crate::store::{HistoryStore, Message, Role};
use crate::tools::{ApprovalReason, ExecutionContext, ToolRegistry};

// ---------------------------------------------------------------------------
// Agent behavior specification (trait + TOML adapter)
// ---------------------------------------------------------------------------

/// Filter controlling which tools an agent is allowed to use.
///
/// TOML representation:
/// ```toml
/// tools = "all"           # All
/// tools = "none"          # None
/// tools = ["read_file"]   # Subset
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolFilter {
    /// Agent may use all registered tools.
    #[default]
    All,
    /// Agent may use only the named tools.
    Subset(Vec<String>),
    /// Agent may not use any tools.
    None,
}

impl ToolFilter {
    /// Returns true if the named tool is permitted by this filter.
    pub fn is_allowed(&self, tool_name: &str) -> bool {
        match self {
            ToolFilter::All => true,
            ToolFilter::None => false,
            ToolFilter::Subset(names) => names.iter().any(|n| n == tool_name),
        }
    }
}

impl Serialize for ToolFilter {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            ToolFilter::All => serializer.serialize_str("all"),
            ToolFilter::None => serializer.serialize_str("none"),
            ToolFilter::Subset(names) => names.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ToolFilter {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        struct ToolFilterVisitor;

        impl<'de> de::Visitor<'de> for ToolFilterVisitor {
            type Value = ToolFilter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(r#"a string ("all" or "none") or a list of tool names"#)
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                match value {
                    "all" => Ok(ToolFilter::All),
                    "none" => Ok(ToolFilter::None),
                    _ => Err(de::Error::custom(format!(
                        r#"unknown tool filter "{value}", expected "all" or "none" or a list of tool names"#
                    ))),
                }
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let mut names = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    names.push(name);
                }
                Ok(ToolFilter::Subset(names))
            }
        }

        deserializer.deserialize_any(ToolFilterVisitor)
    }
}

/// The behavior interface for an agent. Defines *what* the agent does
/// (system prompt, which LLM, which tools, turn limit) — not *how* it runs
/// (that's `AgentRunner`'s job).
///
/// `AgentSpec` is the TOML-configurable adapter. Users who need custom
/// logic (e.g. dynamic tool selection) can implement this trait directly.
pub trait Agent: Send + Sync {
    /// Unique name for this agent type (e.g. "build", "plan", "custom-reviewer").
    fn name(&self) -> &str;

    /// Which LLM provider to use (must match a key in `LlmProviderRegistry`).
    fn provider_id(&self) -> &str;

    /// System prompt injected as the first message in every LLM call.
    fn system_prompt(&self) -> &str;

    /// Which tools this agent is allowed to use.
    fn allowed_tools(&self) -> ToolFilter;

    /// Maximum LLM turns before the agent is forced into `Faulted`.
    fn max_turns(&self) -> usize;

    /// Approximate ceiling on conversation bytes per request. Defaulted so an
    /// agent that predates history trimming still gets a bounded prompt rather
    /// than one that grows until the provider silently truncates the task.
    ///
    /// Implementors serving a known model should size this with
    /// [`history_budget_bytes`] instead of accepting the default: the default is
    /// a floor for "window unknown", and leaving a large-window model on it
    /// throws away most of the conversation on every call.
    fn max_history_bytes(&self) -> usize {
        DEFAULT_MAX_HISTORY_BYTES
    }
}

/// Reserved agent names — users cannot define agents with these names in TOML.
/// They come pre-configured as built-in `AgentSpec` defaults.
pub const RESERVED_AGENTS: &[&str] = &["build", "plan"];

/// A TOML-configurable agent spec. Implements the `Agent` trait.
///
/// ```toml
/// [[agents]]
/// name = "custom-reviewer"
/// provider = "claude"
/// system_prompt = "You are a code reviewer..."
/// tools = ["read_file"]
/// max_turns = 40
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    pub provider: String,
    pub system_prompt: String,
    #[serde(default = "ToolFilter::default")]
    pub tools: ToolFilter,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Conversation bytes per request, or `None` to size it from the serving
    /// model's context window.
    ///
    /// Optional rather than defaulted because the two states are not the same
    /// decision: a number here is a deliberate cap the caller wants honoured,
    /// while `None` means "nobody said", which is what lets the bootstrap derive
    /// a budget from the model's declared window ([`history_budget_bytes`]). A
    /// serde default collapsed both into one value, and every large-window model
    /// silently ran on the small-model floor.
    #[serde(default)]
    pub max_history_bytes: Option<usize>,
}

fn default_max_turns() -> usize {
    80
}

impl Agent for AgentSpec {
    fn name(&self) -> &str {
        &self.name
    }

    fn provider_id(&self) -> &str {
        &self.provider
    }

    fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    fn allowed_tools(&self) -> ToolFilter {
        self.tools.clone()
    }

    fn max_turns(&self) -> usize {
        self.max_turns
    }

    fn max_history_bytes(&self) -> usize {
        self.max_history_bytes.unwrap_or(DEFAULT_MAX_HISTORY_BYTES)
    }
}

impl AgentSpec {
    /// Built-in "build" agent — general-purpose coding agent with all tools.
    pub fn build() -> Self {
        Self {
            name: "build".to_string(),
            provider: "openrouter".to_string(),
            system_prompt: "You are an expert software engineer. Inspect the workspace, use the available tools when needed, and make precise, production-grade changes.".to_string(),
            tools: ToolFilter::All,
            max_turns: default_max_turns(),
            max_history_bytes: None,
        }
    }

    /// Built-in "plan" agent — repository inspection without mutation.
    pub fn plan() -> Self {
        Self {
            name: "plan".to_string(),
            provider: "openrouter".to_string(),
            system_prompt: "You are a software architecture planner. Analyze the request and produce a concrete implementation plan without modifying the workspace.".to_string(),
            tools: ToolFilter::Subset(vec![
                "read_file".to_string(),
                "list_directory".to_string(),
                "search_files".to_string(),
            ]),
            max_turns: default_max_turns(),
            max_history_bytes: None,
        }
    }
}

/// Resolves the active built-in or configured agent and rejects ambiguous
/// custom definitions before the runner starts.
pub fn resolve_agent(
    active_name: &str,
    built_in_provider: &str,
    configured: &[AgentSpec],
) -> Result<AgentSpec> {
    anyhow::ensure!(!active_name.is_empty(), "active agent name cannot be empty");
    if RESERVED_AGENTS.contains(&active_name) {
        anyhow::ensure!(
            !built_in_provider.is_empty(),
            "active provider cannot be empty"
        );
    }

    let mut names = HashSet::with_capacity(configured.len());
    for spec in configured {
        anyhow::ensure!(
            !RESERVED_AGENTS.contains(&spec.name.as_str()),
            "agent name '{}' is reserved",
            spec.name
        );
        anyhow::ensure!(
            names.insert(spec.name.as_str()),
            "duplicate agent name '{}'",
            spec.name
        );
    }

    let mut spec = match active_name {
        "build" => AgentSpec::build(),
        "plan" => AgentSpec::plan(),
        name => configured
            .iter()
            .find(|spec| spec.name == name)
            .cloned()
            .with_context(|| format!("unknown agent: {name}"))?,
    };
    if RESERVED_AGENTS.contains(&active_name) {
        spec.provider = built_in_provider.to_string();
    }
    Ok(spec)
}

// ---------------------------------------------------------------------------
// Persistent FSM state
// ---------------------------------------------------------------------------

/// The persistent state of the agent FSM.
///
/// The LLM-busy period is a single state, `AwaitingLlm`, with a `phase`
/// field marking what the stream is producing (D8, amended — the former
/// `Thinking`/`Streaming`/`Reasoning` triad shared five of six transition
/// arms, so it is one state with a phase marker, not three states):
/// - `Connecting` — request sent, no tokens yet (spinner only)
/// - `Streaming` — assistant tokens arriving
/// - `Reasoning` — reasoning tokens arriving
///
/// The state carries **no accumulated text**. The text lives in
/// `spawn_llm_task`'s local `String` accumulator and is saved to the DB as
/// a message on completion/cancel (D10). `phase` exists for control flow
/// and logging only; phase changes are not persisted (D2 persists on
/// variant change) and are not recovery-critical.
///
/// Stored in the `agent_states` table as serde JSON. Persisted only when the
/// state **variant** changes (D2) so a crash mid-turn leaves a recoverable
/// record rather than a stuck `AwaitingLlm` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentState {
    /// No turn in progress. The agent is waiting for an `AgentInput::Prompt`
    /// to begin a new turn.
    Idle,
    /// An LLM stream is in flight. A background `spawn_llm_task` is running.
    AwaitingLlm { phase: LlmPhase },
    /// Tool calls are paused before dispatch because at least one call needs
    /// approval. The complete batch and each call's reason are retained so an
    /// approval cannot be applied to different arguments than the user
    /// reviewed.
    AwaitingApproval {
        request_id: ToolCallId,
        calls: Vec<ToolCall>,
        approval_reasons: HashMap<ToolCallId, ApprovalReason>,
    },
    /// One or more tool calls are running concurrently. `pending` is the set
    /// of tool-call IDs that have not yet reported back via `ToolCompleted` or
    /// `ToolFailed`. The `run_loop` mirrors this set with a `HashMap<String,
    /// JoinHandle>` for hard-abort on `CancelRequested`.
    ExecutingTools { pending: HashSet<ToolCallId> },
    /// A recoverable failure (network error, max-turns overflow, unknown
    /// provider). Recovery: `Faulted + Prompt -> AwaitingLlm` (D5). A late
    /// `LlmFailed` arriving here is dropped — the first error is the root
    /// cause and is kept.
    Faulted(String),
}

/// Phase marker within `AgentState::AwaitingLlm` — what the in-flight LLM
/// stream is currently producing. This is **data, not a state**:
/// `StreamingStarted`/`ReasoningStarted` update this field on every
/// reason↔assistant switch; they do not move the FSM to a new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlmPhase {
    /// Request sent, no tokens yet (spinner only).
    Connecting,
    /// Assistant tokens are arriving.
    Streaming,
    /// Reasoning tokens are arriving.
    Reasoning,
}

// ---------------------------------------------------------------------------
// FSM inputs (drive channel)
// ---------------------------------------------------------------------------

/// Inputs that drive the FSM forward, consumed by `AgentRunner::run_loop` on
/// the `input_rx` channel.
///
/// Split into external and internal variants (D9, marked in the body below):
/// a frontend reaches only the external ones through `AgentRunner`, since the
/// internal ones are reports from background tasks and a frontend that could
/// forge them could drive the FSM into a state no real turn produces.
///
/// `TextChunk`/`ReasoningChunk` are deliberately absent — they are `AgentEvent`s
/// on the rendering channel, not control flow (D10).
#[derive(Debug, Clone)]
pub enum AgentInput {
    // ── External (frontend → engine via AgentRunner::prompt() / AgentRunner::cancel()) ──
    /// A prompt from any source (CLI, CI, web, test). In `Idle` this begins a
    /// turn; in `Faulted` this recovers; in other states it is dropped+logged.
    Prompt(String),
    /// The frontend requested to cancel the current operation.
    CancelRequested,
    /// The owning runtime is shutting down. Unlike cancellation, shutdown
    /// terminates the actor after its in-flight work has been cancelled and
    /// joined, so a frontend can supervise the actor to a defined end.
    ShutdownRequested,
    ApprovalResolved {
        request_id: ToolCallId,
        decision: ApprovalDecision,
    },

    // ── Internal (background tasks → run_loop via private input_tx) ──
    /// Assistant tokens started arriving. Updates `AwaitingLlm.phase` to
    /// `LlmPhase::Streaming`. Sent by `spawn_llm_task` on the first assistant
    /// token AND on every reason→assistant switch; the token chunks
    /// themselves are `AgentEvent`s only (D10).
    StreamingStarted,
    /// Reasoning tokens started arriving. Updates `AwaitingLlm.phase` to
    /// `LlmPhase::Reasoning`. Sent by `spawn_llm_task` on the first reasoning
    /// token AND on every assistant→reason switch.
    ReasoningStarted,
    /// LLM stream finished successfully. `calls` is the set of tool calls the
    /// model requested (possibly empty, which ends the turn). `spawn_llm_task`
    /// saves accumulated text before sending this.
    LlmCompleted {
        calls: Vec<ToolCall>,
        /// How the stream ended: `Some(reason)` from a `Done` event, `None`
        /// when the provider closed the stream without one — the connection
        /// just went away. The two cannot be collapsed: an empty turn that
        /// ended with a clean `EndTurn` is "no reply", while one whose stream
        /// silently stopped is a failure, and both would otherwise read
        /// identically as an empty live region.
        stop_reason: Option<StopReason>,
        /// Whether the turn produced any assistant text. Empty turns must not
        /// pass as normal completions — a model that streams only reasoning
        /// and stops leaves the UI looking hung — so `run_loop` uses this (not
        /// whether a message was saved, which `save_assistant_turn` omits for
        /// empty turns) to decide whether to call one out.
        produced_text: bool,
    },
    /// LLM stream aborted with an unrecoverable error (network, parse, etc.).
    LlmFailed(String),
    /// LLM stream was cancelled via `CancellationToken`. No payload — the
    /// task saves accumulated partial text to history before sending this (D4).
    LlmCancelled,
    /// A background tool task finished successfully.
    ToolCompleted { id: ToolCallId, result: String },
    /// A background tool task failed.
    ToolFailed { id: ToolCallId, error: String },
}

// ---------------------------------------------------------------------------
// FSM outputs (UI event channel) — unchanged
// ---------------------------------------------------------------------------

/// Whether a tool call finished successfully or with an error, surfaced to the
/// UI so tool summaries can be color-coded (ok/err).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Ok,
    Err,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCall {
    pub id: String,
    pub name: String,
    pub args: String,
    pub reason: ApprovalReason,
}

/// One call of a dispatched batch, as announced by [`AgentEvent::ToolBatch`].
/// Name and id only: the arguments arrive with the call's own `ToolStarted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBatchCall {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TextChunk(String),
    ReasoningChunk(String),
    ApprovalRequested {
        request_id: String,
        calls: Vec<ApprovalCall>,
    },
    /// The full roster of a batch, emitted once before any of its calls start.
    ///
    /// `ToolStarted` is emitted from inside each spawned task, so a fast call
    /// can resolve before a later sibling has even been polled — the set of
    /// in-flight calls therefore empties transiently mid-batch, and a consumer
    /// cannot infer the batch boundary by watching it. This roster is emitted
    /// from `run_loop` itself, single-producer and strictly ahead of every
    /// `ToolStarted`, so a consumer can tell when a batch is complete by
    /// counting results against it.
    ToolBatch {
        calls: Vec<ToolBatchCall>,
    },
    ToolStarted {
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        status: ToolStatus,
    },
    StreamUsage {
        input_tokens: u32,
        output_tokens: u32,
    },
    TurnComplete,
    TurnCancelled,
    /// The engine accepted a requested live model switch. Persistence policy is
    /// deliberately absent; frontends decide whether the validated selection
    /// should be written to their preferences.
    ModelSwitchAccepted {
        id: String,
        reasoning_effort: Option<ReasoningEffort>,
    },
    /// The engine rejected a requested live model switch. The UI leaves its
    /// current model unchanged and surfaces the reason as a notice.
    ModelSwitchRejected {
        id: String,
        reason: String,
    },
    Error(String),
    /// A turn completed but produced no reply: the model hit its token limit
    /// before emitting text (`StopReason::MaxTokens`) or simply ended without
    /// text (`StopReason::EndTurn`). Muted, not an error — the stream done,
    /// there is just nothing to show, and an empty live region would otherwise
    /// be indistinguishable from a hung UI.
    Notice(String),
}

// ---------------------------------------------------------------------------
// AgentRunner (the engine — infrastructure)
// ---------------------------------------------------------------------------

/// Re-derives an `Arc<dyn Agent>` for a catalog model id, enabling live model
/// switching (`AgentRunner::set_model`). The CLI builds it from its engine
/// config; engine tests leave it unset to disable switching.
pub type ModelSwitchResolver = Arc<dyn Fn(&str) -> anyhow::Result<Arc<dyn Agent>> + Send + Sync>;

#[allow(dead_code)]
pub struct AgentRunner<H: HistoryStore> {
    history_store: Arc<H>,
    llm_providers: LlmProviderRegistry,
    tools: ToolRegistry,
    execution_context: ExecutionContext,
    event_tx: mpsc::Sender<AgentEvent>,
    input_tx: mpsc::Sender<AgentInput>,
    /// The behavior definition — which LLM, system prompt, tools, turn limit.
    ///
    /// Behind an `RwLock` so a frontend can hot-swap the model live
    /// (`AgentRunner::set_model`) without disturbing the actor loop. `run_loop`
    /// only ever reads it at LLM-call spawn time, so a swap lands on the next
    /// turn. `max_turns` is captured once at startup from the original spec and
    /// is not recomputed on a swap — accepted limitation.
    spec: RwLock<Arc<dyn Agent>>,
    /// Re-resolves an `Arc<dyn Agent>` for a model id, enabling
    /// `set_model`. `None` disables switching (unit tests; headless clients
    /// that never swap). See `AgentRunner::with_model_switching`.
    model_switch: Option<ModelSwitchResolver>,
    /// Per-request thinking level selected by the model picker. This is kept
    /// outside the model identity so a session-only effort change does not
    /// rebuild providers or alter persisted model selection.
    reasoning_effort: RwLock<Option<ReasoningEffort>>,
    /// Messages the last trim dropped, so the user is told once per boundary
    /// move rather than once per turn. History is re-trimmed from scratch on
    /// every call, so the same drop reports itself again and again; only a
    /// growing count means more of the conversation just went away.
    trim_reported: AtomicUsize,
}

impl<H: HistoryStore> AgentRunner<H> {
    pub fn new(
        history_store: Arc<H>,
        llm_providers: LlmProviderRegistry,
        tools: ToolRegistry,
        execution_context: ExecutionContext,
        event_tx: mpsc::Sender<AgentEvent>,
        input_tx: mpsc::Sender<AgentInput>,
        spec: Arc<dyn Agent>,
    ) -> Self {
        Self {
            history_store,
            llm_providers,
            tools,
            execution_context,
            event_tx,
            input_tx,
            spec: RwLock::new(spec),
            model_switch: None,
            reasoning_effort: RwLock::new(None),
            trim_reported: AtomicUsize::new(0),
        }
    }

    /// Enable live model switching: give the runner a resolver that rebuilds an
    /// `Arc<dyn Agent>` from a catalog model id (see `vec![...]`).
    ///
    /// The CLI wires this from its engine config; engine unit tests and headless
    /// clients that never swap leave it unset, which makes `set_model` fail with
    /// "model switching disabled" rather than silently no-op.
    pub fn with_model_switching(mut self, resolver: ModelSwitchResolver) -> Self {
        self.model_switch = Some(resolver);
        self
    }

    /// Read the current agent spec. Cheap: clones the `Arc` under a read lock.
    fn spec(&self) -> Arc<dyn Agent> {
        self.spec.read().expect("agent spec lock poisoned").clone()
    }

    /// Hot-swap the live model, taking effect on the next LLM call.
    ///
    /// Resolves a fresh spec via the runner's model-switch resolver (the caller
    /// supplies the target model id, e.g. `opencode/deepseek-v4-flash-free`),
    /// validates that the target provider is registered, then swaps the spec
    /// behind the lock. Fails if switching was never enabled or the provider is
    /// unknown.
    pub async fn set_model(&self, id: &str) -> anyhow::Result<()> {
        let next = (self
            .model_switch
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("model switching disabled"))?)(id)?;
        anyhow::ensure!(
            self.llm_providers.get(next.provider_id()).is_some(),
            "unknown provider for model '{id}': {}",
            next.provider_id()
        );
        *self.spec.write().expect("agent spec lock poisoned") = next;
        tracing::info!(model = id, "switched active model");
        Ok(())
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

    fn request_options(&self) -> LlmRequestOptions {
        LlmRequestOptions {
            reasoning_effort: *self
                .reasoning_effort
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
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
            },
            Err(error) => AgentEvent::ModelSwitchRejected {
                id: id.to_string(),
                reason: error.to_string(),
            },
        };
        self.emit(event).await
    }

    /// Clones the drive-channel sender so a background task can report back.
    #[allow(dead_code)]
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
                },
            )
            .await
    }

    /// Request cancellation of the current operation. Sends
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

    pub async fn emit(&self, event: AgentEvent) -> Result<()> {
        tracing::debug!("emit: {:?}", event);
        self.event_tx.send(event).await?;
        Ok(())
    }

    /// Returns the persisted FSM state for diagnostics and orchestration.
    pub async fn state(&self, session_id: &str) -> Result<AgentState> {
        self.history_store.get_state(session_id).await
    }

    /// Returns the persisted conversation history for diagnostics and export.
    pub async fn history(&self, session_id: &str) -> Result<Vec<Message>> {
        self.history_store.load_history(session_id).await
    }

    fn validate_configuration(&self) -> Result<()> {
        anyhow::ensure!(
            self.spec().max_turns() > 0,
            "agent '{}' must allow at least one turn",
            self.spec().name()
        );
        anyhow::ensure!(
            self.llm_providers.get(self.spec().provider_id()).is_some(),
            "unknown provider: {}",
            self.spec().provider_id()
        );
        if let ToolFilter::Subset(names) = self.spec().allowed_tools() {
            for name in names {
                anyhow::ensure!(
                    self.tools.get(&name).is_some(),
                    "agent '{}' allows unregistered tool '{}'",
                    self.spec().name(),
                    name
                );
            }
        }
        Ok(())
    }

    fn validate_model_tool_calls(&self, calls: &[ToolCall]) -> Result<()> {
        let mut ids = HashSet::with_capacity(calls.len());
        for call in calls {
            anyhow::ensure!(
                !call.id.as_str().is_empty(),
                "provider returned a tool call with an empty id"
            );
            anyhow::ensure!(
                ids.insert(call.id.clone()),
                "provider returned duplicate tool call id '{}'",
                call.id.as_str()
            );
            anyhow::ensure!(
                self.spec().allowed_tools().is_allowed(&call.name),
                "agent '{}' cannot use tool '{}'",
                self.spec().name(),
                call.name
            );
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Pure state transition (free function — see below)
    // -----------------------------------------------------------------------

    // `transition` is a standalone function, not a method, because it is pure
    // and does not depend on `H`. See the module-level `transition` fn.

    // -----------------------------------------------------------------------
    // Actor event loop
    // -----------------------------------------------------------------------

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
    /// OPEN ITEM (crash recovery): a bootstrapped `AwaitingLlm` or
    /// `ExecutingTools` state has no live task behind it — the events that
    /// would move it forward never arrive, and `Prompt` is dropped in those
    /// states, so the session wedges. Masked today because the `agent_states`
    /// table is wiped at startup (Phase 0). Needs a reconcile-on-boot
    /// decision (e.g. coerce any active persisted state to `Faulted` or
    /// `Idle`) before the table-wipe is ever relaxed.
    #[tracing::instrument(skip(self, input_rx), fields(session_id = %session_id))]
    pub async fn run_loop(
        self: Arc<Self>,
        session_id: &str,
        mut input_rx: mpsc::Receiver<AgentInput>,
    ) -> Result<()>
    where
        H: 'static,
    {
        tracing::info!(
            "--- BOOTING THE AGENT ACTOR LOOP ({}) ---",
            self.spec().name()
        );
        self.validate_configuration()?;

        let max_turns = self.spec().max_turns();
        let mut turns = 0usize;
        // The live FSM state, bootstrapped from the store.
        let persisted_state = self.history_store.get_state(session_id).await?;
        let mut state = match persisted_state {
            AgentState::AwaitingLlm { .. }
            | AgentState::AwaitingApproval { .. }
            | AgentState::ExecutingTools { .. } => {
                let recovered = AgentState::Faulted(
                    "recovered interrupted operation from a previous process".to_string(),
                );
                self.history_store
                    .update_state(session_id, recovered.clone())
                    .await?;
                self.emit(AgentEvent::Error(
                    "recovered interrupted operation from a previous process".to_string(),
                ))
                .await?;
                recovered
            }
            state => state,
        };
        // Mirror of ExecutingTools.pending -> JoinHandles, for hard-abort.
        let mut tool_handles: HashMap<ToolCallId, AbortOnDropHandle<Result<()>>> = HashMap::new();
        // CancellationToken for the live LLM task, if any.
        let mut llm_cancel: Option<CancellationToken> = None;
        let mut llm_handle: Option<AbortOnDropHandle<Result<()>>> = None;
        // Whether the current turn has dispatched tool calls. Reset when a turn
        // begins; an empty final LLM call that follows tool work must not be
        // flagged (see the `Idle` arm below).
        let mut tools_dispatched_this_turn = false;
        // Tool calls dispatched across the whole run, against which `turns` is
        // the divisor. A turn is one LLM round-trip however many calls it
        // dispatches, so this ratio is what says whether the model is batching
        // independent work or spending a round-trip per call — the difference
        // between `max_turns` buying 80 actions and buying several hundred.
        let mut calls_dispatched = 0usize;

        while let Some(mut input) = input_rx.recv().await {
            let previous = state.clone();

            if matches!(input, AgentInput::ShutdownRequested) {
                if let Some(token) = llm_cancel.take() {
                    token.cancel();
                }
                if let Some(mut handle) = llm_handle.take()
                    && let Err(error) = (&mut handle).await
                    && !error.is_cancelled()
                {
                    tracing::warn!(%error, "LLM task failed while shutting down");
                }
                for (id, handle) in tool_handles.drain() {
                    handle.abort();
                    if let Err(error) = handle.await
                        && !error.is_cancelled()
                    {
                        tracing::warn!(tool_call_id = %id.as_str(), %error, "tool task failed while shutting down");
                    }
                }
                if !matches!(state, AgentState::Idle) {
                    self.history_store
                        .update_state(session_id, AgentState::Idle)
                        .await?;
                }
                break;
            }

            if let AgentInput::Prompt(text) = &input
                && matches!(state, AgentState::Idle | AgentState::Faulted(_))
            {
                // A prompt in Idle (or recovering in Faulted) starts a fresh
                // turn, whose tool usage is not yet known. Recorded through the
                // same `record_prompt` path a frontend without a live loop
                // uses, so every accepted prompt is persisted exactly once.
                tools_dispatched_this_turn = false;
                // `max_turns` is a per-operation budget, not a session-lifetime
                // one: reset the counters here, at the single point where a
                // *new, accepted* operation begins. This is deliberately not
                // done on every transition into `Faulted` — only on an accepted
                // prompt that follows one. A fault that resets itself for free
                // (without a real new prompt behind it) would let a looping
                // failure defeat the limit permanently.
                turns = 0;
                calls_dispatched = 0;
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
                input = AgentInput::LlmFailed(message);
            }

            let mut approval_reasons = HashMap::new();
            if let AgentInput::LlmCompleted { calls, .. } = &input {
                let requirements = calls.iter().try_for_each(|call| {
                    if let Some(reason) = self
                        .tools
                        .execution_requirement(call, &self.execution_context)?
                        .approval_reason()
                    {
                        approval_reasons.insert(call.id.clone(), reason);
                    }
                    Ok::<_, crate::tools::ToolError>(())
                });
                if let Err(error) = requirements {
                    input = AgentInput::LlmFailed(error.to_string());
                    approval_reasons.clear();
                }
            }

            match (&state, &input) {
                (AgentState::AwaitingLlm { .. }, AgentInput::CancelRequested) => {
                    if let Some(token) = &llm_cancel {
                        token.cancel();
                    }
                }
                (AgentState::ExecutingTools { .. }, AgentInput::CancelRequested) => {
                    for (_, handle) in tool_handles.drain() {
                        handle.abort();
                    }
                }
                _ => {}
            }

            let mut next = transition(state.clone(), &input);
            if let (AgentState::AwaitingLlm { .. }, AgentInput::LlmCompleted { calls, .. }) =
                (&previous, &input)
                && !approval_reasons.is_empty()
            {
                let request_id = calls
                    .iter()
                    .find(|call| approval_reasons.contains_key(&call.id))
                    .map(|call| call.id.clone())
                    .ok_or_else(|| anyhow::anyhow!("approval set lost its originating call"))?;
                next = AgentState::AwaitingApproval {
                    request_id,
                    calls: calls.clone(),
                    approval_reasons,
                };
            }

            let entering_llm = !matches!(previous, AgentState::AwaitingLlm { .. })
                && matches!(next, AgentState::AwaitingLlm { .. });
            if entering_llm {
                if turns >= max_turns {
                    // The ratio is the actionable half of this message. A run
                    // that batched well and still ran out needs a larger limit;
                    // one that spent a round-trip per call ran out because it
                    // serialized independent work, and raising the limit would
                    // only buy more of the same.
                    let message = format!(
                        "maximum turn limit ({max_turns}) exhausted after \
                         {calls_dispatched} tool calls ({:.1} per turn)",
                        calls_per_turn(calls_dispatched, turns)
                    );
                    next = AgentState::Faulted(message.clone());
                    self.emit(AgentEvent::Error(message)).await?;
                } else {
                    turns += 1;
                }
            }

            if discriminant(&state) != discriminant(&next) {
                self.history_store
                    .update_state(session_id, next.clone())
                    .await?;
            }
            if let AgentInput::LlmFailed(message) = &input {
                self.emit(AgentEvent::Error(message.clone())).await?;
            }

            match &input {
                AgentInput::ToolCompleted { id, .. } | AgentInput::ToolFailed { id, .. } => {
                    tool_handles.remove(id);
                }
                AgentInput::LlmCompleted { .. }
                | AgentInput::LlmFailed(_)
                | AgentInput::LlmCancelled => {
                    llm_cancel = None;
                    llm_handle = None;
                }
                _ => {}
            }

            match (&previous, &next, &input) {
                (
                    _,
                    AgentState::AwaitingLlm { .. },
                    AgentInput::Prompt(_)
                    | AgentInput::ToolCompleted { .. }
                    | AgentInput::ToolFailed { .. },
                ) if entering_llm => {
                    let token = CancellationToken::new();
                    llm_handle = Some(AbortOnDropHandle::new(self.spawn_llm_task(
                        session_id,
                        self.input_tx(),
                        token.clone(),
                    )));
                    llm_cancel = Some(token);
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
                    calls_dispatched += calls.len();
                    for call in calls {
                        let handle = AbortOnDropHandle::new(self.spawn_tool_task(
                            session_id,
                            call.clone(),
                            crate::tools::ExecutionGrant::sandboxed(),
                            self.input_tx(),
                        ));
                        tool_handles.insert(call.id.clone(), handle);
                    }
                    tools_dispatched_this_turn = true;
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
                            .filter_map(|call| {
                                approval_reasons.get(&call.id).map(|reason| ApprovalCall {
                                    id: call.id.as_str().to_string(),
                                    name: call.name.clone(),
                                    args: call.args.clone(),
                                    reason: *reason,
                                })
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
                        decision,
                    },
                ) if request_id == resolved_id => {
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
                    calls_dispatched += calls.len();
                    for call in calls {
                        let grant = if approval_reasons.contains_key(&call.id) {
                            match decision {
                                ApprovalDecision::AllowOnce => {
                                    crate::tools::ExecutionGrant::host_approved()
                                }
                                ApprovalDecision::Deny => {
                                    crate::tools::ExecutionGrant::host_denied()
                                }
                            }
                        } else {
                            crate::tools::ExecutionGrant::sandboxed()
                        };
                        let handle = AbortOnDropHandle::new(self.spawn_tool_task(
                            session_id,
                            call.clone(),
                            grant,
                            self.input_tx(),
                        ));
                        tool_handles.insert(call.id.clone(), handle);
                    }
                    tools_dispatched_this_turn = true;
                }
                (
                    _,
                    AgentState::Idle,
                    AgentInput::LlmCompleted {
                        calls,
                        stop_reason,
                        produced_text,
                    },
                ) if calls.is_empty() => {
                    if *produced_text || tools_dispatched_this_turn {
                        // A turn that answered — or one that already did its
                        // work through tools — is healthy and ends silently.
                        // Only a first-call empty reply gets a notice: the
                        // notices exist because an empty live region is
                        // byte-identical to a hung UI, and a turn that ran
                        // tools leaves visible activity, so that failure mode
                        // cannot occur.
                        self.emit(AgentEvent::TurnComplete).await?;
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
                            // only reasoning and stopped.
                            Some(_) => {
                                self.emit(AgentEvent::Notice("no reply".to_string()))
                                    .await?;
                            }
                        }
                    }
                }
                (_, AgentState::Idle, AgentInput::LlmCancelled | AgentInput::CancelRequested) => {
                    self.emit(AgentEvent::TurnCancelled).await?;
                }
                _ => {}
            }

            state = next;
        }

        if let Some(token) = llm_cancel {
            token.cancel();
        }
        if let Some(handle) = llm_handle {
            handle.abort();
        }
        for (_, handle) in tool_handles {
            handle.abort();
        }
        tracing::info!(
            turns,
            max_turns,
            calls_dispatched,
            calls_per_turn = calls_per_turn(calls_dispatched, turns),
            "--- AGENT ACTOR LOOP SHUT DOWN ---"
        );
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
    fn spawn_llm_task(
        self: &Arc<Self>,
        session_id: &str,
        input_tx: mpsc::Sender<AgentInput>,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<Result<()>>
    where
        H: 'static,
    {
        let this = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let outcome = async {
                let provider = this
                    .llm_providers
                    .get(this.spec().provider_id())
                    .with_context(|| format!("unknown provider: {}", this.spec().provider_id()))?;
                let history = this.history_store.load_history(&session_id).await?;
                let spec = this.spec();
                let budget = spec.max_history_bytes();
                let assembler = ContextAssembler {
                    system_prompt: spec.system_prompt(),
                    workspace_root: &this.execution_context.workspace_root,
                    budget,
                };
                let prepared = assembler.assemble(history);
                // The elided calls are no longer in the conversation, so
                // whatever they established has to stop being answered for —
                // otherwise a stub says "re-run the call" and the re-run
                // answers from state the model can no longer see. Which calls
                // that matters for is a tools-layer question; the runner only
                // ever hands over an id.
                for call_id in &prepared.invalidated_calls {
                    this.execution_context.forget_call(call_id);
                }
                if prepared.touched() > this.trim_reported.swap(prepared.touched(), Ordering::Relaxed)
                {
                    // Silent trimming is what made a runaway session look like a
                    // model problem: the agent kept re-reading files it had
                    // already read, because the evidence had been dropped out
                    // from under it and nothing said so.
                    this.event_tx
                        .send(AgentEvent::Notice(prepared.notice(budget)))
                        .await?;
                }
                let history = prepared.messages;
                let allowed_tools = this.spec().allowed_tools();
                let schemas = this
                    .tools
                    .schemas_matching(|name| allowed_tools.is_allowed(name));
                let mut assistant_text = String::new();
                let mut reasoning_text = String::new();
                let mut calls = Vec::new();
                let mut phase = LlmPhase::Connecting;
                let mut stream = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        input_tx.send(AgentInput::LlmCancelled).await?;
                        return Ok::<(), anyhow::Error>(());
                    }
                    stream = provider.stream(&history, &schemas, this.request_options()) => stream?,
                };

                loop {
                    tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => {
                            save_assistant_turn(
                                &*this.history_store,
                                &session_id,
                                assistant_text,
                                reasoning_text,
                                Vec::new(),
                            )
                            .await?;
                            input_tx.send(AgentInput::LlmCancelled).await?;
                            return Ok::<(), anyhow::Error>(());
                        }
                        event = stream.next() => {
                            let Some(event) = event else {
                                if let Err(error) = this.validate_model_tool_calls(&calls) {
                                    save_assistant_turn(
                                        &*this.history_store,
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
                                save_assistant_turn(&*this.history_store, &session_id, assistant_text, reasoning_text, calls.clone()).await?;
                                input_tx.send(AgentInput::LlmCompleted {
                                    calls,
                                    // The stream closed without ever saying
                                    // why (no `Done` event).
                                    stop_reason: None,
                                    produced_text,
                                })
                                .await?;
                                return Ok(());
                            };
                            let event = match event {
                                Ok(event) => event,
                                Err(error) => {
                                    save_assistant_turn(
                                        &*this.history_store,
                                        &session_id,
                                        assistant_text,
                                        reasoning_text,
                                        Vec::new(),
                                    )
                                    .await?;
                                    return Err(error);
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
                                StreamEvent::ToolCalls(mut stream_calls) => calls.append(&mut stream_calls),
                                StreamEvent::Done { stop_reason, usage } => {
                                    if let Some(usage) = usage {
                                        this.emit(AgentEvent::StreamUsage {
                                            input_tokens: usage.input_tokens,
                                            output_tokens: usage.output_tokens,
                                        }).await?;
                                    }
                                    if let Err(error) = this.validate_model_tool_calls(&calls) {
                                        save_assistant_turn(
                                            &*this.history_store,
                                            &session_id,
                                            assistant_text,
                                            reasoning_text,
                                            Vec::new(),
                                        )
                                        .await?;
                                        return Err(error);
                                    }
                                    let produced_text = !assistant_text.is_empty();
                                    save_assistant_turn(&*this.history_store, &session_id, assistant_text, reasoning_text, calls.clone()).await?;
                                    input_tx.send(AgentInput::LlmCompleted {
                                        calls,
                                        stop_reason: Some(stop_reason),
                                        produced_text,
                                    })
                                    .await?;
                                    return Ok(());
                                }
                                StreamEvent::Error(message) => {
                                    save_assistant_turn(
                                        &*this.history_store,
                                        &session_id,
                                        assistant_text,
                                        reasoning_text,
                                        Vec::new(),
                                    )
                                    .await?;
                                    anyhow::bail!(message);
                                }
                            }
                        }
                    }
                }
            }
            .await;

            if let Err(error) = outcome {
                let message = error.to_string();
                let _ = input_tx.send(AgentInput::LlmFailed(message)).await;
            }
            Ok(())
        })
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
    ) -> tokio::task::JoinHandle<Result<()>>
    where
        H: 'static,
    {
        let this = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let id = call.id.clone();
            let name = call.name.clone();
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
                        this.execution_context
                            .record_artifact(id.as_str(), &metadata.artifact_path);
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
            this.emit(AgentEvent::ToolResult {
                id: id.as_str().to_string(),
                name,
                output: output.clone(),
                status,
            })
            .await?;
            this.history_store
                .save_message(
                    &session_id,
                    Message {
                        role: Role::Tool,
                        content: output,
                        tool_call_id: Some(id.as_str().to_string()),
                        tool_calls: Vec::new(),
                        reasoning: None,
                    },
                )
                .await?;
            input_tx.send(input).await?;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Pure state transition (standalone — no dependency on `H`)
// ---------------------------------------------------------------------------

/// Pure state transition logic. Takes the current state and an input, returns
/// the next state. Performs NO network or blocking I/O — this is a pure
/// function of `(state, input)`.
///
/// Structure: one outer arm per state, each with a sub-match on the input.
/// Real transitions are explicit; no-op cells (drop + log) collapse into the
/// `_` fallback. `run_loop` is responsible for logging dropped inputs at
/// `warn` level.
///
/// See `docs/FSM_REFACTOR_PLAN.md` §4 for the full transition table.
pub fn transition(state: AgentState, input: &AgentInput) -> AgentState {
    match state {
        // ---- Idle -------------------------------------------------------
        // Only Prompt starts a turn; everything else is a spurious event.
        AgentState::Idle => match input {
            AgentInput::Prompt(_) => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            _ => AgentState::Idle,
        },

        // ---- AwaitingLlm ------------------------------------------------
        // An LLM task is in flight. StreamingStarted/ReasoningStarted update
        // the phase marker (sent on every reason↔assistant switch, so
        // interleaved reasoning/assistant text is a legal phase change, not
        // a drop). LlmCompleted ends the turn (no calls) or starts
        // ExecutingTools; LlmFailed enters Faulted; LlmCancelled returns to
        // Idle (text saved by the task before sending). Orphan
        // ToolCompleted/Failed are dropped. CancelRequested is a no-op
        // because run_loop fires the CancellationToken first; the real
        // transition happens when LlmCancelled arrives.
        AgentState::AwaitingLlm { phase } => match input {
            AgentInput::StreamingStarted => AgentState::AwaitingLlm {
                phase: LlmPhase::Streaming,
            },
            AgentInput::ReasoningStarted => AgentState::AwaitingLlm {
                phase: LlmPhase::Reasoning,
            },
            AgentInput::LlmCompleted { calls, .. } if calls.is_empty() => AgentState::Idle,
            AgentInput::LlmCompleted { calls, .. } => AgentState::ExecutingTools {
                pending: calls.iter().map(|call| call.id.clone()).collect(),
            },
            AgentInput::LlmFailed(message) => AgentState::Faulted(message.clone()),
            AgentInput::LlmCancelled => AgentState::Idle,
            _ => AgentState::AwaitingLlm { phase },
        },

        AgentState::AwaitingApproval {
            request_id,
            calls,
            approval_reasons,
        } => match input {
            AgentInput::ApprovalResolved {
                request_id: resolved_id,
                ..
            } if *resolved_id == request_id => AgentState::ExecutingTools {
                pending: calls.iter().map(|call| call.id.clone()).collect(),
            },
            AgentInput::CancelRequested => AgentState::Idle,
            _ => AgentState::AwaitingApproval {
                request_id,
                calls,
                approval_reasons,
            },
        },

        // ---- ExecutingTools ---------------------------------------------
        // Tools are running concurrently. ToolCompleted/ToolFailed remove
        // the ID from pending; when pending empties, transition to
        // AwaitingLlm (spawn the next LLM turn). CancelRequested aborts all
        // handles and returns to Idle. Unknown tool IDs are dropped
        // (self-verifying membership — `run_loop` mirrors pending with a
        // JoinHandle map).
        AgentState::ExecutingTools { pending } => match input {
            AgentInput::ToolCompleted { id, .. } | AgentInput::ToolFailed { id, .. }
                if pending.contains(id) =>
            {
                let mut pending = pending;
                pending.remove(id);
                if pending.is_empty() {
                    AgentState::AwaitingLlm {
                        phase: LlmPhase::Connecting,
                    }
                } else {
                    AgentState::ExecutingTools { pending }
                }
            }
            AgentInput::CancelRequested => AgentState::Idle,
            _ => AgentState::ExecutingTools { pending },
        },

        // ---- Faulted ----------------------------------------------------
        // Recoverable (D5): Prompt starts a fresh turn. A late LlmFailed is
        // dropped — the first error is the root cause and is kept. All
        // other events are dropped.
        AgentState::Faulted(msg) => match input {
            AgentInput::Prompt(_) => AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting,
            },
            _ => AgentState::Faulted(msg),
        },
    }
}

/// Approximate ceiling on conversation bytes sent per call, before the system
/// message. Bytes rather than tokens because tokenizing on every request needs
/// the model's own vocabulary; code runs roughly three to four bytes per token,
/// so this is on the order of 32–40k tokens.
///
/// It is a floor for when the serving model's window is unknown, not a target.
/// Callers that know the window should call [`history_budget_bytes`]: a local
/// model loaded with a 32k window silently discards whatever does not fit, and
/// what it discards is the oldest messages — the task.
pub const DEFAULT_MAX_HISTORY_BYTES: usize = 128 * 1024;

/// Bytes of prompt per token, for turning a model's advertised window into a
/// byte budget without its tokenizer. Code and JSON tokenize denser than prose;
/// three is the low end of the observed 3–4 range, so the estimate errs toward
/// sending less than the window rather than overflowing it.
pub const BYTES_PER_TOKEN: usize = 3;

/// Share of the window the conversation may occupy. The remainder covers what
/// the budget does not count: the system message, the tool schemas (which grow
/// with the registry, not the conversation), and the completion itself.
const HISTORY_WINDOW_PERCENT: usize = 70;

/// Ceiling on a *derived* budget. A catalog entry advertising a million tokens
/// would otherwise make every turn a multi-megabyte billed request, which is a
/// surprise nobody asked for by writing down their model's real window. An
/// explicit `max_history_bytes` is honoured above this — the clamp constrains an
/// inference, not a decision.
pub const MAX_DERIVED_HISTORY_BYTES: usize = 1024 * 1024;

/// The conversation byte budget for a model advertising `context_tokens`.
///
/// Sizing this from the real window is the difference between an agent that
/// remembers reading a file and one that reads it twenty-eight times: every
/// trim drops the evidence of its own earlier work, so a budget far below the
/// window turns exploration into a loop.
pub fn history_budget_bytes(context_tokens: u32) -> usize {
    let usable = (context_tokens as usize / 100) * HISTORY_WINDOW_PERCENT;
    usable
        .saturating_mul(BYTES_PER_TOKEN)
        .clamp(DEFAULT_MAX_HISTORY_BYTES, MAX_DERIVED_HISTORY_BYTES)
}

/// [`history_budget_bytes`] expressed back in tokens — the point at which the
/// conversation starts being dropped, which is the honest denominator for a
/// context meter. The model's raw window is not: a meter against it reads 3%
/// full while the engine discards most of every request.
pub fn history_budget_tokens(context_tokens: u32) -> u32 {
    (history_budget_bytes(context_tokens) / BYTES_PER_TOKEN)
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Bytes a message contributes to the request.
fn message_bytes(message: &Message) -> usize {
    const FRAMING: usize = 32; // role, delimiters, JSON punctuation
    message.content.len()
        + message.tool_call_id.as_ref().map_or(0, String::len)
        // Replayed on every request, and on a thinking model routinely larger
        // than the content it accompanies — a trim that ignored it would size
        // the window against a fraction of what actually goes on the wire.
        + message.reasoning.as_ref().map_or(0, String::len)
        + message
            .tool_calls
            .iter()
            .map(|call| call.name.len() + call.args.len() + call.id.as_str().len())
            .sum::<usize>()
        + FRAMING
}

/// Loads, trims, and frames a session's history into a request-ready prompt.
///
/// Pulled out of `spawn_llm_task`, which had grown to load history, trim it,
/// decide on a user notice, and prepend the system message all in one place —
/// none of which depends on the provider stream that follows, and none of
/// which needs to know a single tool's argument shape. `assemble` is
/// deliberately synchronous and I/O-free (the load happens before it, in
/// `spawn_llm_task`) so the trimming policy stays exactly as unit-testable as
/// it was before this was pulled out.
struct ContextAssembler<'a> {
    system_prompt: &'a str,
    workspace_root: &'a std::path::Path,
    budget: usize,
}

impl ContextAssembler<'_> {
    fn assemble(&self, mut history: Vec<Message>) -> PreparedContext {
        let trim = trim_history(&mut history, self.budget);
        history.insert(
            0,
            Message {
                role: Role::System,
                content: system_message(self.system_prompt, self.workspace_root),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
            },
        );
        PreparedContext {
            messages: history,
            elided: trim.elided,
            dropped: trim.dropped,
            invalidated_calls: trim.elided_tool_calls,
        }
    }
}

/// What assembling a turn's request produced.
///
/// `invalidated_calls` carries tool-call ids only — never a tool name, never a
/// parsed argument — because the assembler doesn't know what any tool did.
/// Whether an id is actionable is entirely up to whoever interprets it (here,
/// `ExecutionContext::forget_call`).
struct PreparedContext {
    messages: Vec<Message>,
    elided: usize,
    dropped: usize,
    invalidated_calls: Vec<String>,
}

impl PreparedContext {
    /// Messages the assembly touched at all — the signal for "has the
    /// boundary moved since last time", which is what gates the user-facing
    /// notice.
    fn touched(&self) -> usize {
        self.elided + self.dropped
    }

    /// Elided and dropped are reported separately because the remedies
    /// differ: an elided result can be re-fetched, a dropped message cannot.
    fn notice(&self, budget: usize) -> String {
        let budget_kb = budget / 1024;
        match (self.elided, self.dropped) {
            (elided, 0) => format!(
                "elided {elided} earlier tool results to fit the {budget_kb} KB request budget"
            ),
            (0, dropped) => format!(
                "dropped {dropped} earlier messages to fit the {budget_kb} KB request budget"
            ),
            (elided, dropped) => format!(
                "elided {elided} earlier tool results and dropped {dropped} messages \
                 to fit the {budget_kb} KB request budget"
            ),
        }
    }
}

/// What a trim removed, split by how recoverable the loss is.
///
/// Kept apart because they mean different things to a user: an elided tool
/// result can be re-fetched by re-running the call, while a dropped message is
/// gone from the request for good.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct TrimOutcome {
    /// Messages removed from the request entirely.
    dropped: usize,
    /// Tool results whose content was replaced by a stub.
    elided: usize,
    /// `tool_call_id`s of every elided tool result that had one.
    ///
    /// Not filtered by tool identity — `trim_history` has no idea what any
    /// tool does, and must not need to. It's on the caller to look each id up
    /// against whatever a tool actually recorded (see
    /// `ExecutionContext::forget_call`); an id nothing recorded for is simply
    /// not actionable, which is what keeps eliding a `bash` result free of any
    /// `read_file`-shaped bookkeeping.
    elided_tool_calls: Vec<String>,
}

/// How many of the newest tool results keep their content no matter what.
///
/// The working set is almost always recent. Eliding it would re-create at small
/// scale exactly the re-read loop elision exists to break: the model reaches for
/// the file it just read, finds a stub, and reads it again.
const RETAINED_TOOL_RESULTS: usize = 10;

/// What one elision pass achieved. A named pair, because `(usize, usize)` of
/// bytes and messages is two same-typed fields waiting to be swapped.
#[derive(Clone, Debug, Default)]
struct Elision {
    /// Bytes removed from the request.
    reclaimed: usize,
    /// Tool results replaced by a stub.
    elided: usize,
    /// `tool_call_id`s of the elided results, for whoever wants to check
    /// whether any of them recorded something worth forgetting.
    elided_tool_calls: Vec<String>,
}

/// The share of the budget the retained working set may occupy.
///
/// A count alone is not a bound: ten 64 KB reads are 640 KB, which on a small
/// budget is more than the whole request. Retention that cannot fit the budget
/// makes elision unable to reach its target, and the drop path then removes the
/// stubs anyway — losing the reasoning trail *and* the output.
const RETAINED_TOOL_RESULT_BUDGET_SHARE: usize = 4;

/// Index into `elidable` of the first tool result that keeps its content: the
/// newest few, bounded by both count and bytes.
fn retention_cutoff(history: &[Message], elidable: &[usize], budget: usize) -> usize {
    let ceiling = budget / RETAINED_TOOL_RESULT_BUDGET_SHARE;
    let mut retained_bytes = 0usize;
    let mut retained = 0usize;
    for &index in elidable.iter().rev() {
        let bytes = message_bytes(&history[index]);
        if retained == RETAINED_TOOL_RESULTS || retained_bytes + bytes > ceiling {
            break;
        }
        retained_bytes += bytes;
        retained += 1;
    }
    elidable.len() - retained
}

/// Replace the oldest tool results with a stub naming what produced them, and
/// report how many bytes that reclaimed.
///
/// Tool results are 98.7% of conversation bytes in practice (measured across a
/// 5.8 MB session database) and are the one part of a conversation that is
/// re-derivable: the file is still on disk, the command can be re-run. Assistant
/// reasoning is the irreplaceable part and is 1.2% of the bytes. Eliding the
/// former to preserve the latter is the whole trade.
///
/// The stub names the tool because the call it answers may itself be far above
/// the model's attention; "a `read_file` result was here" is what lets the model
/// decide whether it needs to re-run it, rather than re-running blindly.
fn elide_oldest_tool_results(history: &mut [Message], target: usize, budget: usize) -> Elision {
    // Owned, because the stubs are written back into the same slice these names
    // were read from.
    let calls: HashMap<String, String> = history
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .map(|call| (call.id.as_str().to_string(), call.name.clone()))
        .collect();

    let elidable = history
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == Role::Tool)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let cutoff = retention_cutoff(history, &elidable, budget);

    let mut reclaimed = 0usize;
    let mut elided = 0usize;
    let mut elided_tool_calls = Vec::new();
    for &index in &elidable[..cutoff] {
        if reclaimed >= target {
            break;
        }
        let before = message_bytes(&history[index]);
        let call_id = history[index].tool_call_id.as_deref();
        let tool = call_id
            .and_then(|id| calls.get(id))
            .map_or("a tool", String::as_str);
        let stub = format!(
            "[{before} bytes of {tool} output elided to fit the request budget. \
             Re-run the call if you still need it.]"
        );
        // A stub longer than what it replaces would grow the request. Rare, but
        // a one-byte tool result is not a reason to make the history bigger.
        if stub.len() >= history[index].content.len() {
            continue;
        }
        if let Some(id) = call_id {
            elided_tool_calls.push(id.to_string());
        }
        history[index].content = stub;
        reclaimed += before - message_bytes(&history[index]);
        elided += 1;
    }
    Elision {
        reclaimed,
        elided,
        elided_tool_calls,
    }
}

/// Trim `history` to fit `budget`, keeping the exchange well-formed and the task
/// intact.
///
/// History was previously sent whole and unbounded, so a long exploration grew
/// the request until it exceeded the model's real window. What a provider drops
/// at that point is the *oldest* messages — the system prompt and the task —
/// leaving a model surrounded by tool output with no idea what it was asked
/// for. One local run confabulated an entirely different task from the source
/// still in view.
///
/// Reclaims space in two stages, cheapest first:
///
/// 1. Elide the oldest tool results in place ([`elide_oldest_tool_results`]).
///    This keeps every message, so the assistant's reasoning and the shape of
///    the conversation survive — the agent still knows it read a file and what
///    it concluded, which is the difference between resuming work and starting
///    it again.
/// 2. Only if eliding every eligible result still leaves the request over
///    budget, drop whole messages from the front as before.
///
/// Dropping, not summarising: a summary costs a model call on every request and
/// can invent detail, and this must be cheap and predictable.
///
/// Three invariants make the result usable rather than merely small:
///
/// - The retained window's start moves in chunks, not continuously, so the
///   prompt prefix stays byte-identical across the calls between trims and the
///   server's prompt cache can reuse it.
///
/// - The opening and newest user messages survive regardless of budget. The
///   opening one is the task; the newest is the latest instruction. Pinning only
///   the newest lost real briefs to conversational interjections — a session
///   that answered "hey" mid-exploration had its actual task evicted and the
///   agent asked what to work on. Nothing between them is pinned: replacing the
///   task mid-session is a separate feature, not something to infer here.
/// - The window may not begin with a tool result, whose `tool_call_id` would
///   reference an assistant message that is gone — providers reject that. The
///   start rewinds onto the assistant that issued the call rather than dropping
///   the result.
///
/// Reports what it removed, so the caller can tell the user their conversation
/// is being cut rather than letting it happen silently.
fn trim_history(history: &mut Vec<Message>, budget: usize) -> TrimOutcome {
    let total: usize = history.iter().map(message_bytes).sum();
    if total <= budget || history.is_empty() {
        return TrimOutcome::default();
    }

    // How many bytes of the *oldest* end to drop, rounded up to a whole chunk.
    //
    // Anchoring at the front, in steps, is what keeps the retained window's
    // start still while messages are appended. Selecting the newest messages
    // that fit the budget would slide that start forward on every call, and a
    // prefix that changes every call can never be reused: the server reprocesses
    // the entire prompt each time. On a local model that is minutes of prefill
    // per turn, and it shows up as a cache evicting gigabytes while a single
    // tool call is generated.
    //
    // With chunked drops the boundary holds until another chunk's worth of
    // conversation has accumulated, so the prefix is stable across the calls in
    // between and only misses once per trim.
    //
    // The divisor stays at 2. Shrinking it to reclaim space more gently is
    // tempting and wrong: at `budget / 8` the target advances after three
    // ordinary appends, which is exactly the per-call prefix change this
    // chunking exists to prevent — `the_window_start_holds_still_while_messages_are_appended`
    // fails on it. Elision, not a finer chunk, is what makes the reclaim gentle.
    let chunk = (budget / 2).max(1);
    let target = (total - budget).div_ceil(chunk) * chunk;

    // Stage 1: reclaim from re-derivable tool output, keeping every message.
    let Elision {
        reclaimed,
        elided,
        elided_tool_calls,
    } = elide_oldest_tool_results(history, target, budget);
    if reclaimed >= target {
        tracing::debug!(
            elided,
            reclaimed,
            budget,
            "elided old tool results to fit the request budget"
        );
        return TrimOutcome {
            dropped: 0,
            elided,
            elided_tool_calls,
        };
    }

    // Stage 2: eliding everything eligible was not enough — a conversation of
    // reasoning and prompts alone can still overflow. Drop from the front.
    let mut dropped_bytes = reclaimed;
    let mut start = 0usize;
    while start < history.len() && dropped_bytes < target {
        dropped_bytes += message_bytes(&history[start]);
        start += 1;
    }
    // Never drop the newest message; a single message larger than the budget
    // would otherwise empty the request entirely.
    start = start.min(history.len() - 1);
    while start > 0 && history[start].role == Role::Tool {
        start -= 1;
    }
    if start == 0 {
        return TrimOutcome {
            dropped: 0,
            elided,
            elided_tool_calls,
        };
    }

    let pinned = pinned_prompts(history, start);
    let dropped = start - pinned.len();
    history.drain(..start);
    // Front insertion keeps the pinned prefix byte-identical between trims, so
    // it costs the prompt cache nothing — see the chunking rationale above.
    for (offset, prompt) in pinned.into_iter().enumerate() {
        history.insert(offset, prompt);
    }
    tracing::debug!(
        dropped,
        elided,
        remaining = history.len(),
        budget,
        "trimmed conversation history to fit the request budget"
    );
    TrimOutcome {
        dropped,
        elided,
        elided_tool_calls,
    }
}

/// The user messages before `start` that must survive the drop: the session's
/// opening prompt and the most recent one, in original order and deduplicated
/// when a single message is both.
fn pinned_prompts(history: &[Message], start: usize) -> Vec<Message> {
    let is_user = |index: &usize| history[*index].role == Role::User;
    let dropping = &history[..start];
    let first = (0..start).find(is_user);
    let last = (0..start).rev().find(is_user);

    match (first, last) {
        (Some(first), Some(last)) if first != last => {
            vec![dropping[first].clone(), dropping[last].clone()]
        }
        (Some(only), _) => vec![dropping[only].clone()],
        _ => Vec::new(),
    }
}

/// The agent's system prompt plus the two things it cannot discover on its own:
/// where the workspace is, and that its calls run concurrently.
///
/// Without the workspace root a model guesses — commonly `/home/user/...`, the
/// most frequent working directory in training data — and burns several turns
/// on rejected paths before shelling out to `pwd`. Tool paths may be relative,
/// so saying so up front is cheaper than every tool call learning it the hard
/// way.
///
/// The batching sentence is the same kind of fact. Every call of a turn is
/// dispatched concurrently, but nothing in the protocol tells the model that,
/// and a model that does not know it explores one directory per turn. Smaller
/// models in particular almost never emit parallel calls unprompted.
fn system_message(system_prompt: &str, workspace_root: &Path) -> String {
    format!(
        "{system_prompt}\n\n\
         Workspace root: {}\n\
         All tool paths are resolved against this root. Prefer paths relative \
         to it; absolute paths must lie inside it, and anything outside is \
         rejected.\n\
         Tool calls in one response run concurrently. When several calls do not \
         depend on each other's results, issue them together in a single \
         response rather than one per turn.",
        workspace_root.display()
    )
}

/// Tool calls dispatched per LLM round-trip, or 0.0 before the first turn.
///
/// The headline number for whether a run is using its turn budget well. One
/// call per turn means independent work is being serialized — the system
/// message tells the model that a response's calls run concurrently (see
/// [`system_message`]), and this is how you find out whether it listened.
fn calls_per_turn(calls: usize, turns: usize) -> f64 {
    if turns == 0 {
        return 0.0;
    }
    calls as f64 / turns as f64
}

async fn save_assistant_turn<H: HistoryStore + ?Sized>(
    history_store: &H,
    session_id: &str,
    content: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
) -> Result<()> {
    if content.is_empty() && tool_calls.is_empty() {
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
            },
        )
        .await
}

#[cfg(test)]
mod system_message_tests {
    use super::system_message;
    use std::path::Path;

    /// The workspace root is the one fact the model cannot derive, and the
    /// omission is expensive: a local run guessed `/home/user/...`, had three
    /// tool calls rejected, and recovered only by shelling out to `pwd`.
    #[test]
    fn the_system_message_states_the_workspace_root_and_that_paths_may_be_relative() {
        let message = system_message("You are an expert.", Path::new("/w/project"));
        assert!(message.starts_with("You are an expert."), "{message}");
        assert!(message.contains("/w/project"), "{message}");
        assert!(message.contains("relative"), "{message}");
    }
}

#[cfg(test)]
mod history_tests {
    use super::{
        BYTES_PER_TOKEN, DEFAULT_MAX_HISTORY_BYTES, MAX_DERIVED_HISTORY_BYTES,
        RETAINED_TOOL_RESULT_BUDGET_SHARE, RETAINED_TOOL_RESULTS, TrimOutcome,
        history_budget_bytes, history_budget_tokens, message_bytes, trim_history,
    };
    use crate::providers::{ToolCall, ToolCallId};
    use crate::store::{Message, Role};

    fn message(role: Role, content: &str) -> Message {
        Message {
            role,
            content: content.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
        }
    }

    fn call(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_calls: vec![ToolCall {
                id: ToolCallId::new(id.to_string()),
                name: "read_file".to_string(),
                args: "{}".to_string(),
            }],
            reasoning: None,
        }
    }

    fn result(id: &str, output: &str) -> Message {
        Message {
            role: Role::Tool,
            content: output.to_string(),
            tool_call_id: Some(id.to_string()),
            tool_calls: Vec::new(),
            reasoning: None,
        }
    }

    #[test]
    fn a_history_within_budget_is_untouched() {
        let mut history = vec![message(Role::User, "task"), message(Role::Assistant, "ok")];
        let before = history.clone();
        trim_history(&mut history, DEFAULT_MAX_HISTORY_BYTES);
        assert_eq!(history.len(), before.len());
    }

    /// The failure this exists to prevent: tool output accumulating until the
    /// request exceeds the model's window, at which point the provider drops
    /// the oldest messages — the task — and the model invents a new one.
    #[test]
    fn the_task_survives_unbounded_tool_output() {
        let mut history = vec![message(Role::User, "add an outline tool")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[0].content, "add an outline tool");
        assert!(
            trim.dropped + trim.elided > 0,
            "history was actually trimmed"
        );
        let total: usize = history.iter().map(message_bytes).sum();
        assert!(total <= 32 * 1024, "still over budget: {total}");
        // The newest exchange is kept, so the model sees what it just did.
        assert_eq!(history.last().unwrap().role, Role::Tool);
        assert!(
            history.last().unwrap().content.starts_with("xxxx"),
            "the newest result was elided"
        );
    }

    /// A window starting on a tool result orphans it: its `tool_call_id` names
    /// an assistant message that is no longer present, and providers reject it.
    #[test]
    fn a_window_never_begins_with_an_orphaned_tool_result() {
        for budget in [600usize, 1200, 2400, 5000] {
            let mut history = vec![message(Role::User, "task")];
            for index in 0..12 {
                history.push(call(&format!("c{index}")));
                history.push(result(&format!("c{index}"), &"y".repeat(200)));
            }
            trim_history(&mut history, budget);

            let issued: Vec<&str> = history
                .iter()
                .flat_map(|message| message.tool_calls.iter())
                .map(|call| call.id.as_str())
                .collect();
            for message in history.iter().filter(|m| m.role == Role::Tool) {
                let id = message.tool_call_id.as_deref().unwrap();
                assert!(
                    issued.contains(&id),
                    "budget {budget}: result {id} has no matching call"
                );
            }
        }
    }

    /// Prompt caches key on a shared prefix. Selecting the newest messages that
    /// fit would advance the window's start on every append, so the prefix would
    /// differ every call and the server would reprocess the whole prompt each
    /// time — observed as a cache evicting gigabytes while one tool call
    /// generated. The boundary must hold still between trims.
    #[test]
    fn the_window_start_holds_still_while_messages_are_appended() {
        let budget = 8 * 1024;
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(message(
                Role::Assistant,
                &format!("m{index}: {}", "x".repeat(400)),
            ));
        }

        let mut trimmed = history.clone();
        trim_history(&mut trimmed, budget);
        let first_retained = trimmed[1].content.clone();
        assert!(trimmed.len() < history.len(), "history was trimmed");

        // Several more turns arrive, each the size of a real tool result —
        // small appends would not move the boundary even under the sliding
        // algorithm, and would make this test prove nothing. Until another
        // chunk accumulates the window must begin at exactly the same message.
        for step in 0..4 {
            history.push(message(
                Role::Assistant,
                &format!("later{step}: {}", "y".repeat(400)),
            ));
            let mut trimmed = history.clone();
            trim_history(&mut trimmed, budget);
            assert_eq!(
                trimmed[1].content,
                first_retained,
                "the window start moved after {} appended messages",
                step + 1
            );
        }
    }

    /// The regression this whole change exists for. A session answered "hey"
    /// mid-exploration; that interjection became the pinned "task", the real
    /// brief was evicted, and the agent asked what to work on — then spent a
    /// hundred more turns re-reading files it had already read.
    #[test]
    fn an_interjection_does_not_displace_the_opening_task() {
        let mut history = vec![message(Role::User, "add a /clear built-in command")];
        for index in 0..20 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        history.push(message(Role::User, "hey"));
        for index in 20..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(
            trim.dropped + trim.elided > 0,
            "history was actually trimmed"
        );
        // Elision reclaims this without dropping anything, so both prompts
        // survive where they were rather than by being re-pinned to the front.
        // The stage-2 pinning that produced the original regression is covered
        // by `the_opening_task_is_pinned_when_messages_must_be_dropped`.
        let prompts: Vec<&str> = history
            .iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(prompts, ["add a /clear built-in command", "hey"]);
    }

    /// The same regression against the drop path. A history of assistant
    /// reasoning has no tool results to elide, so stage 2 runs and the pinning
    /// logic is what has to keep the brief alive.
    #[test]
    fn the_opening_task_is_pinned_when_messages_must_be_dropped() {
        let mut history = vec![message(Role::User, "add a /clear built-in command")];
        for index in 0..40 {
            history.push(message(
                Role::Assistant,
                &format!("step {index}: {}", "x".repeat(2048)),
            ));
        }
        history.push(message(Role::User, "hey"));
        for index in 40..80 {
            history.push(message(
                Role::Assistant,
                &format!("step {index}: {}", "x".repeat(2048)),
            ));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.dropped > 0, "the drop path did not run");
        assert_eq!(trim.elided, 0, "there was nothing elidable");
        assert_eq!(history[0].content, "add a /clear built-in command");
        assert_eq!(history[1].content, "hey");
    }

    /// The measurement this stage exists for: tool results were 98.7% of the
    /// bytes across a real 5.8 MB session database, and 50% of the bytes
    /// `read_file` ever returned re-read a path already read in that session,
    /// because the trim had dropped the evidence. Eliding the output keeps the
    /// reasoning — the agent still knows it read the file.
    #[test]
    fn eliding_tool_output_keeps_every_message_and_the_reasoning() {
        let mut history = vec![message(Role::User, "add an outline tool")];
        for index in 0..40 {
            let mut thinking = message(Role::Assistant, "");
            thinking.reasoning = Some(format!("I should look at file {index}"));
            history.push(thinking);
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let before = history.len();
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.elided > 0, "nothing was elided");
        assert_eq!(trim.dropped, 0, "elision alone should have sufficed");
        assert_eq!(history.len(), before, "no message was removed");
        assert_eq!(
            history[0].content, "add an outline tool",
            "the task is still first"
        );
        let reasoning = history
            .iter()
            .filter(|message| message.reasoning.is_some())
            .count();
        assert_eq!(reasoning, 40, "every reasoning trace survived");
        let total: usize = history.iter().map(message_bytes).sum();
        assert!(total <= 32 * 1024, "still over budget: {total}");
    }

    /// The two halves of this optimisation must not deadlock. Eliding a
    /// `read_file` result removes it from the conversation, so the read ledger
    /// has to forget what it recorded — otherwise the stub says "re-run the
    /// call" and the re-run says "unchanged, the earlier read still stands",
    /// and the model has no way back to a file it can still see referenced.
    ///
    /// `trim_history` no longer knows what `read_file` is, so what it reports
    /// is the elided calls' *ids* — every one of them, regardless of tool.
    /// Whether an id is actually forgettable is decided one layer up, by
    /// `ExecutionContext::forget_call` against whatever a tool chose to
    /// record for it (see `forget_call_forgets_the_read_ledger_entry_its_call_id_recorded`
    /// and `forget_call_is_a_no_op_when_the_call_never_recorded_an_artifact`
    /// in `tools::context::tests`, which cover that half of the deadlock
    /// guard end to end).
    #[test]
    fn eliding_a_read_reports_its_path_so_the_ledger_can_forget_it() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            let mut reading = call(&format!("c{index}"));
            reading.tool_calls[0].args = format!(r#"{{"absolute_path":"src/file{index}.rs"}}"#);
            history.push(reading);
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.elided > 0, "nothing was elided");
        assert_eq!(
            trim.elided_tool_calls.len(),
            trim.elided,
            "every elided result should report its call id"
        );
        assert!(trim.elided_tool_calls.contains(&"c0".to_string()));
        // The retained newest reads are not forgotten: their content is still
        // in the conversation, so nothing about them is reported as elided.
        assert!(!trim.elided_tool_calls.contains(&"c39".to_string()));
    }

    /// `trim_history` reports every elided call's id, not just `read_file`'s —
    /// it has no way to tell them apart, and must not need one. A `bash`
    /// elision costs nothing beyond an id that `ExecutionContext::forget_call`
    /// will find nothing recorded for.
    #[test]
    fn eliding_any_tool_reports_its_call_id() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            let mut running = call(&format!("c{index}"));
            running.tool_calls[0].name = "bash".to_string();
            running.tool_calls[0].args = r#"{"command":"ls"}"#.to_string();
            history.push(running);
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.elided > 0, "nothing was elided");
        assert_eq!(trim.elided_tool_calls.len(), trim.elided);
        assert!(trim.elided_tool_calls.contains(&"c0".to_string()));
    }

    /// The stub names the tool, so the model can judge whether re-running the
    /// call is worth a round-trip instead of re-running it blindly.
    #[test]
    fn an_elided_result_says_what_produced_it() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        trim_history(&mut history, 32 * 1024);

        let stub = history
            .iter()
            .find(|message| message.role == Role::Tool && message.content.starts_with('['))
            .expect("a result was elided");
        assert!(stub.content.contains("read_file"), "stub: {}", stub.content);
        assert!(stub.content.contains("elided"), "stub: {}", stub.content);
        // The id must survive, or the result orphans the call that issued it.
        assert!(stub.tool_call_id.is_some());
    }

    /// The newest results are the working set. Eliding them would send the
    /// model straight back to re-reading what it just read — the loop this is
    /// meant to break.
    #[test]
    fn the_newest_tool_results_keep_their_content() {
        // A budget roomy enough that the count, not the byte ceiling, is what
        // bounds retention.
        let budget = 256 * 1024;
        let mut history = vec![message(Role::User, "task")];
        for index in 0..100 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        trim_history(&mut history, budget);

        let intact = history
            .iter()
            .filter(|message| message.role == Role::Tool)
            .rev()
            .take(RETAINED_TOOL_RESULTS)
            .filter(|message| message.content.starts_with("xxxx"))
            .count();
        assert_eq!(intact, RETAINED_TOOL_RESULTS);
    }

    /// The byte ceiling, not the count. Ten 64 KB reads would be 640 KB of
    /// "working set" — more than the entire request on a small budget, which
    /// would leave elision unable to reach its target and hand the job back to
    /// the drop path.
    #[test]
    fn retention_never_exceeds_its_share_of_the_budget() {
        let budget = 64 * 1024;
        let mut history = vec![message(Role::User, "task")];
        for index in 0..30 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(64 * 1024)));
        }
        let trim = trim_history(&mut history, budget);

        assert_eq!(trim.dropped, 0, "elision should have sufficed");
        let retained: usize = history
            .iter()
            .filter(|message| message.role == Role::Tool && message.content.starts_with("xxxx"))
            .map(message_bytes)
            .sum();
        assert!(
            retained <= budget / RETAINED_TOOL_RESULT_BUDGET_SHARE,
            "retained {retained} bytes of a {budget} byte budget"
        );
    }

    /// Elision must not make the request bigger. A tool result shorter than the
    /// stub that would replace it is left alone.
    #[test]
    fn a_tiny_result_is_not_replaced_by_a_longer_stub() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), "ok"));
            history.push(message(Role::Assistant, &"y".repeat(4096)));
        }
        trim_history(&mut history, 8 * 1024);

        for message in history.iter().filter(|m| m.role == Role::Tool) {
            assert_eq!(message.content, "ok", "a 2-byte result was rewritten");
        }
    }

    /// Both pins are the same message when the session has had exactly one
    /// prompt: it must appear once, not twice.
    #[test]
    fn a_single_prompt_is_pinned_once() {
        let mut history = vec![message(Role::User, "the only task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        trim_history(&mut history, 32 * 1024);

        let prompts = history
            .iter()
            .filter(|message| message.role == Role::User)
            .count();
        assert_eq!(prompts, 1);
    }

    /// A prompt still inside the retained window is not also copied to the
    /// front; it would appear twice in the request.
    #[test]
    fn a_prompt_inside_the_window_is_not_duplicated() {
        let mut history = vec![message(Role::User, "opening task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        history.push(message(Role::User, "still recent"));
        trim_history(&mut history, 32 * 1024);

        let recent = history
            .iter()
            .filter(|message| message.content == "still recent")
            .count();
        assert_eq!(recent, 1);
    }

    /// The count drives a user-facing notice, so it must report messages
    /// actually removed — the pinned prompts are re-inserted, not dropped.
    #[test]
    fn the_dropped_count_excludes_pinned_prompts() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(message(
                Role::Assistant,
                &format!("step {index}: {}", "x".repeat(2048)),
            ));
        }
        let before = history.len();
        let trim = trim_history(&mut history, 32 * 1024);
        assert!(trim.dropped > 0, "the drop path did not run");
        assert_eq!(trim.dropped, before - history.len());
    }

    #[test]
    fn a_history_within_budget_drops_nothing() {
        let mut history = vec![message(Role::User, "task")];
        assert_eq!(
            trim_history(&mut history, DEFAULT_MAX_HISTORY_BYTES),
            TrimOutcome::default()
        );
    }

    #[test]
    fn the_budget_tracks_the_window_between_its_clamps() {
        // A small window cannot push the budget below the floor.
        assert_eq!(history_budget_bytes(8_000), DEFAULT_MAX_HISTORY_BYTES);
        assert_eq!(history_budget_bytes(0), DEFAULT_MAX_HISTORY_BYTES);
        // A huge one cannot push it past the derived ceiling.
        assert_eq!(history_budget_bytes(1_000_000), MAX_DERIVED_HISTORY_BYTES);
        assert_eq!(history_budget_bytes(u32::MAX), MAX_DERIVED_HISTORY_BYTES);

        // In between it follows the window, and leaves room for the system
        // message, the tool schemas, and the completion.
        let window = 200_000u32;
        let budget = history_budget_bytes(window);
        assert!(budget > DEFAULT_MAX_HISTORY_BYTES && budget < MAX_DERIVED_HISTORY_BYTES);
        assert!(
            budget < window as usize * BYTES_PER_TOKEN,
            "no headroom left"
        );
    }

    #[test]
    fn the_meter_denominator_is_the_budget_not_the_window() {
        // The bug this replaced: a 1M window meter that never left 3%.
        let tokens = history_budget_tokens(1_000_000);
        assert_eq!(tokens as usize, MAX_DERIVED_HISTORY_BYTES / BYTES_PER_TOKEN);
        assert!(tokens < 1_000_000);
    }

    #[test]
    fn message_bytes_counts_tool_call_payloads() {
        // A call's arguments are sent too, so they cannot be free.
        let mut heavy = call("c0");
        heavy.tool_calls[0].args = "z".repeat(1000);
        assert!(message_bytes(&heavy) > 1000);
    }
}

/// Offline before/after measurement of the trim and the read ledger, replayed
/// against a real session database. Test-only: it exists to check the claims
/// this module makes, not to run in production.
#[cfg(test)]
#[path = "agent_replay.rs"]
mod replay;
