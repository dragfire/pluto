use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::AgentError;
use super::approval::ApprovalCall;
use super::budget::{BudgetKind, BudgetUsage, BudgetWarning};
use crate::config::{CompactionMode, ReasoningEffort};
use crate::history::MessageId;
use crate::identity::{OperationId, SubagentId};
use crate::providers::{StopReason, TokenUsage, ToolCall, ToolCallId};
use crate::tools::GrantResolution;
use crate::tools::subagent::{ApprovalRouteOutcome, SubagentEvent};

pub const MAX_PENDING_STEERS: usize = 8;
pub const MAX_PENDING_STEER_BYTES: usize = 32 * 1024;

/// Origin of the byte limit used to assemble a provider request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextBudgetSource {
    Automatic,
    Explicit,
    Unbounded,
}

/// Actor decision for a model-owned auxiliary request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionBudgetDecision {
    Proceed,
    Declined(BudgetKind),
    StopTurn(BudgetKind),
}

/// The exact sizing snapshot used for the most recently assembled request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSnapshot {
    pub context_window_tokens: Option<u32>,
    pub advertised_output_tokens: Option<u32>,
    pub output_reserve_tokens: Option<u32>,
    pub safety_tokens: Option<u32>,
    pub context_limit_tokens: Option<u32>,
    pub system_prompt_bytes: Option<u64>,
    pub tool_schema_bytes: Option<u64>,
    pub plan_bytes: Option<u64>,
    pub overhead_bytes: Option<u64>,
    pub overhead_tokens: Option<u64>,
    pub history_budget_bytes: Option<u64>,
    pub active_pressure_budget_bytes: Option<u64>,
    pub compaction_threshold_bytes: Option<u64>,
    pub budget_source: ContextBudgetSource,
    pub active_pressure_bytes: u64,
    pub archived_history_bytes: u64,
    pub compaction_mode: CompactionMode,
    pub summarization_abandoned: bool,
    pub active_checkpoint_id: Option<MessageId>,
    pub checkpoint_covers_through_id: Option<MessageId>,
    pub active_summary_covered_entries: Option<u64>,
    /// Fixed estimator input. Calibration requires observations from real
    /// provider usage and is intentionally not inferred from one request.
    pub bytes_per_token: u32,
}

/// Identity assigned by a frontend to one steering message.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SteerId(String);

impl SteerId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for SteerId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SteerId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// A user message to insert before the prompt turn's next model request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerRequest {
    pub id: SteerId,
    pub text: String,
}

/// A direct follow-up request for an existing child conversation.
///
/// The prompt is user content and must not appear in diagnostic formatting.
#[derive(Clone, PartialEq, Eq)]
pub struct SubagentContinuationRequest {
    id: SubagentId,
    prompt: String,
}

impl SubagentContinuationRequest {
    pub fn new(id: SubagentId, prompt: impl Into<String>) -> Self {
        Self {
            id,
            prompt: prompt.into(),
        }
    }

    pub fn id(&self) -> &SubagentId {
        &self.id
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }
}

impl fmt::Debug for SubagentContinuationRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentContinuationRequest")
            .field("id", &self.id)
            .field("prompt_bytes", &self.prompt.len())
            .finish()
    }
}

impl SteerRequest {
    pub fn new(id: impl Into<SteerId>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerRejection {
    NoActivePromptTurn,
    OperationMismatch,
    DuplicateId,
    QueueLimit,
    ByteLimit,
    PromptTurnCancelled,
    PromptTurnTerminated,
    PersistenceFailed,
}

/// Result of routing one supervisor-owned message into a child actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentSteerAck {
    /// The actor accepted the message for its next model-request boundary.
    Queued,
    /// The operation no longer owns an active prompt turn, or its queue refused the message.
    Rejected(SteerRejection),
}

// ---------------------------------------------------------------------------
// Persistent FSM state
// ---------------------------------------------------------------------------

/// Serializable protocol state. Live execution uses the same phases with an
/// owned task map as the pending payload.
pub type AgentState = AgentPhase<HashSet<ToolCallId>>;

/// Shared phases for the protocol snapshot and live task ownership.
///
/// `AwaitingLlm.phase` identifies connecting, assistant text, or reasoning.
/// Accumulated text belongs to the streaming task and is saved on completion
/// or cancellation. Only variant changes are persisted; phase changes are
/// transient and do not affect restart recovery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentPhase<P> {
    /// No prompt turn in progress. The agent is waiting for an `AgentInput::Prompt`
    /// to begin a new prompt turn.
    Idle,
    /// An LLM stream is in flight. A background `spawn_llm_task` is running.
    AwaitingLlm { phase: LlmPhase },
    /// The root has returned its answer but is holding the operation open for
    /// owned child results before making the continuation request.
    AwaitingChildren,
    /// Tool calls are paused before dispatch because at least one call needs
    /// approval. The complete batch and each call's reason are retained so an
    /// approval cannot be applied to different arguments than the user
    /// reviewed.
    AwaitingApproval {
        request_id: ToolCallId,
        calls: Vec<ToolCall>,
        approval_reasons: HashMap<ToolCallId, GrantResolution>,
    },
    /// Pending calls: persisted states carry IDs; the live runner carries
    /// owned task handles and derives the persisted IDs from their keys.
    ExecutingTools { pending: P },
    /// A recoverable failure (network error, unknown provider, a tool call
    /// outside the agent's filter). Recovery: `Faulted + Prompt ->
    /// AwaitingLlm` (D5). Budget exhaustion is deliberately not a fault: an
    /// prompt turn that spent its allowance did not fail, so it lands in `Idle`.
    /// A late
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
/// forge them could drive the FSM into a state no real prompt turn produces.
///
/// `TextChunk`/`ReasoningChunk` are deliberately absent — they are `AgentEvent`s
/// on the rendering channel, not control flow (D10).
#[derive(Debug, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum AgentInput {
    // ── External (frontend → engine via AgentRunner::prompt() / AgentRunner::cancel()) ──
    /// A prompt from any source (CLI, CI, web, test). In `Idle` this begins a
    /// prompt turn; in `Faulted` this recovers; in other states it is dropped+logged.
    Prompt(String),
    /// Continue one finished child conversation as the next action of a new
    /// parent prompt turn. The actor persists this as a normal `delegate` tool
    /// occurrence and acknowledges admission after that occurrence is queued.
    ContinueSubagent {
        request: SubagentContinuationRequest,
        ack: Option<tokio::sync::oneshot::Sender<std::result::Result<(), AgentError>>>,
    },
    /// The frontend requested to cancel the current prompt turn.
    CancelRequested,
    /// The owning runtime is shutting down. Unlike cancellation, shutdown
    /// terminates the actor after its in-flight work has been cancelled and
    /// joined, so a frontend can supervise the actor to a defined end.
    ShutdownRequested,
    /// One answer for every call of a pending approval batch.
    ///
    /// Both ids come from [`AgentEvent::ApprovalRequested`]. Providers reuse
    /// call ids, so only the pair names one request.
    ApprovalResolved {
        issuing_message_id: MessageId,
        request_id: ToolCallId,
        decision: ApprovalDecision,
    },
    /// One call inside a pending approval batch was resolved individually.
    ///
    /// ACP presents one permission prompt per tool call, so a batch can come
    /// back with a mix of allow-once, allow-session, and deny decisions. The
    /// engine waits until every call in the pending batch has a decision and
    /// then dispatches each call with the grant the user chose for that exact
    /// call and arguments.
    ApprovalCallResolved {
        issuing_message_id: MessageId,
        request_id: ToolCallId,
        call_id: ToolCallId,
        decision: ApprovalDecision,
    },
    /// The frontend asked to switch the active agent.
    ///
    /// State-neutral: `run_loop` intercepts it before the FSM runs, so it never
    /// produces a transition. It travels on the input channel anyway because
    /// only the loop knows whether a prompt turn is in flight and can therefore decide
    /// between applying it now and deferring it to the next `Idle`.
    AgentSwitchRequested { agent: String },
    /// Queue a user message for the next model request in the active prompt turn.
    Steer(SteerRequest),
    /// Route one message to the matching child operation's active actor.
    ///
    /// The supervisor owns the reply channel and maps actor admission to its
    /// public route result. Child messages are rejected during cleanup rather
    /// than replayed into a later operation.
    SubagentSteer {
        operation: OperationId,
        request: SteerRequest,
        ack: tokio::sync::oneshot::Sender<SubagentSteerAck>,
    },
    /// Atomically resolve every outstanding permission in one exact child
    /// approval request. The acknowledgement is sent before the FSM consumes
    /// this input, after the answers were checked.
    SubagentApprovalResolved {
        operation: OperationId,
        request_id: ToolCallId,
        decisions: Vec<(ToolCallId, ApprovalDecision)>,
        ack: Option<tokio::sync::oneshot::Sender<Result<ApprovalRouteOutcome, AgentError>>>,
    },
    /// Withdraw one exact child approval request, resolving all of its pending
    /// calls as denied so the child can continue without stale UI approval.
    SubagentApprovalWithdrawn {
        operation: OperationId,
        request_id: ToolCallId,
        ack: Option<tokio::sync::oneshot::Sender<Result<ApprovalRouteOutcome, AgentError>>>,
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
    /// model requested (possibly empty, which may end the prompt turn). `spawn_llm_task`
    /// saves accumulated text before sending this.
    LlmCompleted {
        calls: Vec<ToolCall>,
        /// Durable row that contains these calls. The runner attaches it to
        /// each immutable invocation so persisted tool occurrences cannot be
        /// confused when a provider reuses a call id later.
        issuing_message_id: Option<MessageId>,
        /// The exact terminal assistant content, preserved for consumers that
        /// need to parse the completed response rather than rendered UI.
        response: String,
        /// How the stream ended: `Some(reason)` from a `Done` event, `None`
        /// when the provider closed the stream without one — the connection
        /// just went away. The two cannot be collapsed: an empty model request that
        /// ended with a clean `EndTurn` is "no reply", while one whose stream
        /// silently stopped is a failure, and both would otherwise read
        /// identically as an empty live region.
        stop_reason: Option<StopReason>,
        /// Whether the model request produced assistant text. Empty requests must not
        /// pass as normal completions — a model that streams only reasoning
        /// and stops leaves the UI looking hung — so `run_loop` uses this (not
        /// whether a message was saved, which `save_assistant_turn` omits for
        /// empty requests) to decide whether to call one out.
        produced_text: bool,
        /// Provider-reported token usage for *this* request, when the provider
        /// sent any.
        ///
        /// Carried on the input as well as emitted as `AgentEvent::StreamUsage`
        /// because the two consumers are different: the event is presentation,
        /// while `run_loop` needs the number to enforce a token budget, and a
        /// budget that reads its input off the rendering channel would depend
        /// on a frontend being attached.
        ///
        /// `None` when the provider closed the stream without reporting usage.
        /// That is not an error — most providers report it, some do not — but
        /// it does mean a configured token cap cannot be enforced against this
        /// request, which is what `BudgetWarning::TokenUsageUnavailable` says.
        usage: Option<TokenUsage>,
    },
    /// The runner's operation-scoped child guard has cleared, or an accepted
    /// steer requires a continuation while that guard is still waiting.
    ContinueAfterChildren { operation: OperationId },
    /// The owned-child guard cleared without adding new context, so the saved
    /// root answer can complete the prompt turn without another provider call.
    CompleteAfterChildren { operation: OperationId },
    /// A source activity transition committed under the operation authority's
    /// lock. The revision invalidates the actor's deadline snapshot; the actor
    /// rereads the authority before deciding whether active time expired.
    SubagentActivityChanged {
        operation: OperationId,
        revision: u64,
    },
    /// A summarization request is about to be sent.
    ///
    /// This is the *reservation*, and it is a separate message from the spend
    /// below because the two are known at different times and mean different
    /// things: the request is countable the moment it is issued, while its
    /// tokens are only known once the provider reports them, and a failed
    /// summarization still consumed a request. `run_loop` counts it against
    /// the model-request budget and never against `NoProgress`.
    ///
    /// Affordability was checked before the stream task was spawned, so this
    /// message reports a decision rather than asking permission — nothing else
    /// consumes model requests while a turn sits in `AwaitingLlm`.
    CompactionStarted {
        /// Conservative token reservation for summary input and output.
        reserved_tokens: u64,
        /// The actor acknowledges the reservation before provider dispatch.
        decision: Option<tokio::sync::oneshot::Sender<CompactionBudgetDecision>>,
    },
    /// A summarization request finished, with whatever the provider reported.
    ///
    /// `None` when the provider sent no usage, exactly as for
    /// [`Self::LlmCompleted`]. Folded into the prompt turn's spend; deliberately
    /// not emitted as `AgentEvent::StreamUsage`, because that event drives the
    /// context-occupancy meter and a short summarization request would make the
    /// meter report a context far emptier than the turn's own.
    CompactionFinished {
        reserved_tokens: u64,
        usage: Option<TokenUsage>,
        /// The actor closes the turn when the reported summary spend exhausts
        /// the token budget; no main request may follow that decision.
        continue_turn: Option<tokio::sync::oneshot::Sender<bool>>,
    },
    /// LLM stream aborted with an unrecoverable error (network, parse, etc.).
    LlmFailed(AgentError),
    /// LLM stream was cancelled via `CancellationToken`. No payload — the
    /// task saves accumulated partial text to history before sending this (D4).
    LlmCancelled,
    /// A background tool task finished successfully.
    ToolCompleted { id: ToolCallId, result: String },
    /// A background tool task failed.
    ToolFailed { id: ToolCallId, error: String },
    /// A tool task failed before it could report a normal tool result, most
    /// commonly because persisting that result failed. The actor owns this
    /// failure so it can stop sibling tasks, reconcile their calls, and expose
    /// one terminal fault to every frontend instead of waiting forever for a
    /// completion input that will never arrive.
    ToolTaskFailed { id: ToolCallId, error: String },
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
    Cancelled,
}

/// How long an [`ApprovalDecision::AllowWorkspace`] grant lasts.
///
/// Eight hours: long enough to cover a working day without re-approving the
/// same build command, short enough that a grant cannot quietly become
/// permanent. Fixed rather than configurable — a configurable TTL's most-used
/// value would be "never expire", which is the state this scope exists to
/// avoid, and `/permissions` already covers ending a grant early.
pub const WORKSPACE_GRANT_TTL: std::time::Duration = std::time::Duration::from_secs(8 * 60 * 60);

/// What the host answered when asked to approve a call.
///
/// The three allowing variants differ only in how long the answer lasts, and
/// the lifetimes are deliberately not a single "remember this" flag: a user
/// silencing prompts for the next ten minutes and a user writing a grant that
/// survives a reboot are making different decisions, and collapsing them would
/// let the cheaper-feeling one carry the heavier consequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// This call only.
    AllowOnce,
    /// Matching calls until this process exits. Never persisted.
    AllowSession,
    /// Matching calls in this workspace, until [`WORKSPACE_GRANT_TTL`] elapses,
    /// across restarts.
    AllowWorkspace,
    Deny,
}

/// One call of a dispatched batch, as announced by [`AgentEvent::ToolBatch`].
/// Name and id only: the arguments arrive with the call's own `ToolStarted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBatchCall {
    pub id: String,
    pub name: String,
}

/// The capabilities a resolved agent actually exposes in one provider
/// request. This is deliberately provider-neutral: the registry owns schema
/// encoding, while the request context and durable transition history only
/// need the stable names a person can reason about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilitySnapshot {
    pub agent: String,
    pub tools: Vec<String>,
}

impl AgentCapabilitySnapshot {
    pub fn new(agent: impl Into<String>, mut tools: Vec<String>) -> Self {
        tools.sort();
        tools.dedup();
        Self {
            agent: agent.into(),
            tools,
        }
    }

    pub fn tools(&self) -> &[String] {
        &self.tools
    }
}

/// A durable before/after record for an accepted agent change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTransition {
    pub before: AgentCapabilitySnapshot,
    pub after: AgentCapabilitySnapshot,
}

impl AgentTransition {
    pub fn new(before: AgentCapabilitySnapshot, after: AgentCapabilitySnapshot) -> Self {
        Self { before, after }
    }
}

#[derive(Debug, Clone, PartialEq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum AgentEvent {
    TextChunk(String),
    ReasoningChunk(String),
    /// A provider is still assembling a tool call, before the call is valid or
    /// eligible for approval/execution. The name may be partial and the
    /// arguments themselves are deliberately omitted so this stays a volatile
    /// liveness event; only their accumulated size travels.
    ToolCallPreparing {
        name: String,
        /// Bytes of argument JSON received so far. See
        /// [`crate::providers::ToolCallDraft::args_bytes`].
        args_bytes: usize,
    },
    ApprovalRequested {
        issuing_message_id: MessageId,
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
        issuing_message_id: MessageId,
        calls: Vec<ToolBatchCall>,
    },
    /// A child lifecycle or output event, scoped by its durable identity and
    /// stable operation-local ordinal.
    Subagent {
        id: SubagentId,
        ordinal: u16,
        event: Box<SubagentEvent>,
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
        input_tokens: u64,
        output_tokens: u64,
        /// The share of `input_tokens` the provider served from cache. Carried
        /// so a frontend can distinguish a turn that resent a large context
        /// cheaply from one that paid full price for it — the two are the same
        /// number in `input_tokens` and very different in what they cost. `None`
        /// when the provider reported no count.
        cached_input_tokens: Option<u64>,
        /// Input tokens written to cache on this request. Carried alongside the
        /// read count rather than folded into it: a run that writes the cache
        /// on every request and reads it on none is paying a premium for
        /// nothing, and that is the diagnosis a single number cannot give.
        /// Without it here the value would reach a frontend only on budget
        /// exhaustion, which is exactly the run that never gets diagnosed.
        cache_write_tokens: u64,
    },
    /// A main-agent model request finished without any usage. Sent in place of
    /// `StreamUsage`, so each finished request yields exactly one of the two.
    RequestUsageUnreported,
    /// Usage from an engine-owned request. Adds to spend totals without
    /// changing the latest user-request context occupancy.
    AuxiliaryUsage {
        usage: Option<TokenUsage>,
    },
    /// Sizing inputs and active/durable history pressure for the latest
    /// request, emitted before the fallback trim runs.
    ContextSnapshot(ContextSnapshot),
    /// The prompt turn ran out of budget and stopped. Terminal, and *not* an
    /// error: partial work is already persisted, the session is back in `Idle`,
    /// and a follow-up prompt continues from durable history under a fresh
    /// budget.
    ///
    /// Emitted after the cancelled `ToolResult`s for any calls the prompt turn
    /// left unresolved, so a frontend that closes tool rows on their results
    /// has nothing dangling when this arrives.
    BudgetExhausted {
        kind: BudgetKind,
        limit: u64,
        usage: BudgetUsage,
    },
    /// A budget could not be enforced as configured. Nonterminal: the prompt turn
    /// is still running and the remaining budgets still apply.
    BudgetWarning(BudgetWarning),
    PromptTurnComplete {
        response: String,
    },
    /// A root answer is visible while the same operation waits for owned child
    /// outcomes before requesting another model turn.
    ChildrenWaitStarted,
    /// The root has left the owned-child wait and is continuing or completing.
    ChildrenWaitEnded,
    PromptTurnCancelled,
    SteerQueued {
        id: SteerId,
    },
    SteerApplied {
        id: SteerId,
    },
    SteerRejected {
        id: SteerId,
        reason: SteerRejection,
    },
    /// The engine accepted a requested live model switch. Persistence policy is
    /// deliberately absent; frontends decide whether the validated selection
    /// should be written to their preferences.
    ModelSwitchAccepted {
        id: String,
        reasoning_effort: Option<ReasoningEffort>,
        context_tokens: u32,
    },
    /// The engine rejected a requested live model switch. The UI leaves its
    /// current model unchanged and surfaces the reason as a notice.
    ModelSwitchRejected {
        id: String,
        reason: String,
    },
    /// The engine switched the active agent. Emitted both for a switch applied
    /// immediately and for a queued one that has now landed, so a frontend has
    /// exactly one signal that the agent actually changed.
    AgentSwitchAccepted {
        agent: String,
    },
    /// The switch is valid but a prompt turn is in flight, so it will be applied when
    /// the prompt turn ends.
    ///
    /// A distinct variant rather than silence: the user pressed a key and the
    /// agent visibly did not change, and without this the only honest reading of
    /// that is "the keystroke was dropped".
    AgentSwitchQueued {
        agent: String,
    },
    /// The engine rejected a requested agent switch (unknown agent, unknown
    /// provider, switching disabled). The active agent is unchanged.
    AgentSwitchRejected {
        agent: String,
        reason: String,
    },
    Error(String),
    /// A model request completed but produced no reply: the model hit its token limit
    /// before emitting text (`StopReason::MaxTokens`) or simply ended without
    /// text (`StopReason::EndTurn`). This is terminal: the stream is done,
    /// there is just nothing to show, and an empty live region would otherwise
    /// be indistinguishable from a hung UI. Informational messages emitted while
    /// a turn is still running use [`AgentEvent::Progress`] instead.
    Notice(String),
    /// Informational progress from an active prompt turn. A progress event is
    /// never a lifecycle boundary; consumers must continue waiting for a
    /// terminal event such as [`AgentEvent::PromptTurnComplete`]. Keeping this
    /// distinct from [`AgentEvent::Notice`] prevents a context-trim message
    /// from being mistaken for the end of a request by a frontend.
    Progress(String),
    /// A summarizing compaction has started. The pending state normally ends
    /// with [`AgentEvent::ContextCompacted`] or
    /// [`AgentEvent::ContextCompactionFailed`], but the turn may instead end
    /// through cancellation, budget exhaustion, or an error.
    ///
    /// Its own variant rather than a `Progress` string because a frontend has
    /// to render it as a *pending* state — the work takes a provider round trip
    /// — and because the pair brackets an interval a progress line cannot.
    ContextCompacting,
    /// A checkpoint was published and the request now carries it.
    ContextCompacted {
        /// Bytes the checkpoint removed from the assembled request.
        reclaimed_bytes: usize,
        /// Entries the checkpoint now stands in for.
        covered_entries: usize,
    },
    /// Compaction did not provide enough pressure relief, and the request was
    /// assembled by trimming. A valid but ineffective checkpoint may already
    /// have been persisted.
    ///
    /// Carries what trimming then did, because "compaction failed" and "and
    /// here is what you lost as a result" are the same event for a user: the
    /// fallback is the part that cost them context.
    ContextCompactionFailed {
        reason: CompactionFailure,
        elided: usize,
        dropped: usize,
    },
}

/// Why a summarizing compaction did not provide enough pressure relief to
/// avoid trimming. A valid but ineffective checkpoint may have been persisted.
///
/// Typed rather than a string so a frontend can tell a transient failure from
/// one that has disabled summarization for the session, and so the retry
/// policy and the message cannot disagree about which happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionFailure {
    /// The provider failed or timed out.
    Provider(String),
    /// The summary came back empty or truncated.
    Unusable(String),
    /// The summary was valid but reclaimed too little to be worth repeating.
    Ineffective {
        reclaimed_bytes: usize,
        required_bytes: usize,
    },
    /// Summarization has failed enough times that the session has stopped
    /// attempting it.
    Abandoned,
}

impl CompactionFailure {
    /// One line naming what went wrong, for a frontend with nowhere structured
    /// to put it.
    pub fn message(&self) -> String {
        match self {
            Self::Provider(detail) => format!("the summarization request failed: {detail}"),
            Self::Unusable(detail) => format!("the summary was unusable: {detail}"),
            Self::Ineffective {
                reclaimed_bytes,
                required_bytes,
            } => format!(
                "the summary reclaimed {reclaimed_bytes} bytes of the {required_bytes} needed"
            ),
            Self::Abandoned => {
                "summarization has been disabled for this session after repeated failures"
                    .to_string()
            }
        }
    }
}
