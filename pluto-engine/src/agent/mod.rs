//! Agent definition and runtime.
//!
//! Split along the line the `Agent` trait already draws: *what* an agent is
//! (`spec`, `catalog`, `markdown`, `resolve`) versus *how* one runs (`runner`,
//! `fsm`, `protocol`). The definition half is frontend-neutral on purpose —
//! the TUI, headless runs, ACP, and pipeline nodes all load agents through it
//! and only the runtime half knows about channels and tasks.

use thiserror::Error;
use tokio::sync::mpsc;

use crate::history::HistoryError;
use crate::identity::OperationIdGenerationError;
use crate::providers::ProviderError;
use crate::tools::ToolError;

mod approval;
mod approval_text;
mod budget;
mod cache_usage;
mod catalog;
pub(crate) mod child;
mod compaction;
mod fsm;
mod markdown;
mod protocol;
mod resolve;
mod runner;
mod spec;
pub(crate) mod subagent;
mod tool_pattern;

pub use approval::{ApprovalCall, ApprovalOffer, ExternalFileView, ExternalFilesView, McpToolView};
pub use approval_text::ArgumentPreview;
pub use budget::{
    BudgetKind, BudgetUsage, BudgetWarning, DEFAULT_MAX_ACTIVE_SECS, DEFAULT_MAX_MODEL_REQUESTS,
    DEFAULT_MAX_MODEL_SILENCE_SECS, PromptTurnBudget,
};
pub use cache_usage::{CacheHit, CacheUsageSummary};
pub use catalog::{
    AgentCatalog, AgentCatalogBuilder, AgentCatalogError, AgentDefinition, AgentLoadFailure,
    AgentSource,
};
pub(crate) use child::{
    ChildActivitySink, ChildRunRequest, ChildRunnerError, ChildRunnerFactory, OneRunActor,
    ResolvedChildAgent,
};
pub use compaction::{
    COMPACTION_THRESHOLD_PERCENT, CompactionOutcome, CompactionRequest, KEEP_RECENT_ENTRIES,
    ModelCompactor, SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_SYSTEM_PROMPT, SummaryRejection,
    compaction_threshold_bytes, min_reclaim_bytes,
};
pub use fsm::transition;
pub use protocol::{
    AgentCapabilitySnapshot, AgentEvent, AgentInput, AgentState, AgentTransition, ApprovalDecision,
    CompactionBudgetDecision, CompactionFailure, ContextBudgetSource, ContextSnapshot, LlmPhase,
    MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId, SteerRejection, SteerRequest,
    SubagentContinuationRequest, SubagentSteerAck, ToolBatchCall, ToolStatus, WORKSPACE_GRANT_TTL,
};
pub use resolve::resolve_agent;
pub use runner::{AgentRunner, AgentSelection, SpecResolver};
pub(crate) use spec::AuthoredToolFilter;
pub use spec::{Agent, AgentSpec, RESERVED_AGENTS, ToolFilter};
pub use subagent::{
    SUBAGENT_DRAIN_TIMEOUT, SUBAGENT_JOIN_TIMEOUT, SubagentOccupancySnapshot,
    SubagentRuntimeHandle, SupervisorDrainReport,
};
pub use tool_pattern::{ExactToolName, ToolFilterError, ToolPattern};

pub use crate::context::{BYTES_PER_TOKEN, DEFAULT_MAX_HISTORY_BYTES, ResolvedHistoryBudget};

/// Stable failures returned by the engine's public runner boundary.
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("invalid agent configuration: {0}")]
    Configuration(String),
    #[error("provider failed: {0}")]
    Provider(#[source] ProviderError),
    /// A provider failure with compaction off, where the user is also told why
    /// the history was not trimmed. Kept typed rather than flattened into
    /// [`Self::Failure`], which would leave its log fields nothing safe to
    /// derive. The message is byte-for-byte what `Failure` carried, because it
    /// reaches the transcript and the persisted fault state.
    #[error(
        "{error}. Automatic context bounds are disabled; use `/compact summarize` to enable summarization and a history budget"
    )]
    ProviderWithRetainedHistory { error: ProviderError },
    #[error("history persistence failed: {0}")]
    Persistence(#[source] HistoryError),
    #[error("tool failed: {0}")]
    Tool(#[source] ToolError),
    #[error("workspace diff task failed: {0}")]
    WorkspaceDiff(#[source] tokio::task::JoinError),
    #[error("agent input channel is closed")]
    InputChannelClosed,
    #[error("could not allocate an operation identity: {0}")]
    OperationIdGeneration(#[source] OperationIdGenerationError),
    #[error("agent event channel is closed")]
    EventChannelClosed,
    // Generic failures already carry the user-facing message from the task
    // boundary; adding another label here would change persisted fault text.
    #[error("{0}")]
    Failure(String),
}

impl AgentError {
    /// A stable slug for logs. A provider failure reports its own kind, so a
    /// fault reads the same whether or not compaction wrapped it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Provider(error) | Self::ProviderWithRetainedHistory { error } => error.kind(),
            Self::Configuration(_) => "configuration",
            Self::Persistence(_) => "persistence",
            Self::Tool(_) => "tool",
            Self::WorkspaceDiff(_) => "workspace_diff",
            Self::InputChannelClosed => "input_channel_closed",
            Self::OperationIdGeneration(_) => "operation_id_generation",
            Self::EventChannelClosed => "event_channel_closed",
            Self::Failure(_) => "failure",
        }
    }

    /// Metadata that may go in a default log line; see
    /// [`ProviderError::safe_detail`]. Empty for everything that is not a
    /// provider failure: those variants wrap free text (a configuration
    /// message, a database error, a generic failure string) and are described
    /// by [`Self::kind`] alone. The text is available through `Display`, behind
    /// `payload_logging_enabled`.
    pub fn safe_detail(&self) -> String {
        match self {
            Self::Provider(error) | Self::ProviderWithRetainedHistory { error } => {
                error.safe_detail()
            }
            Self::Configuration(_)
            | Self::Persistence(_)
            | Self::Tool(_)
            | Self::WorkspaceDiff(_)
            | Self::InputChannelClosed
            | Self::OperationIdGeneration(_)
            | Self::EventChannelClosed
            | Self::Failure(_) => String::new(),
        }
    }
}

pub type Result<T> = std::result::Result<T, AgentError>;

impl From<HistoryError> for AgentError {
    fn from(error: HistoryError) -> Self {
        Self::Persistence(error)
    }
}

impl From<OperationIdGenerationError> for AgentError {
    fn from(error: OperationIdGenerationError) -> Self {
        Self::OperationIdGeneration(error)
    }
}

impl From<ProviderError> for AgentError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

impl From<ToolError> for AgentError {
    fn from(error: ToolError) -> Self {
        Self::Tool(error)
    }
}

impl From<String> for AgentError {
    fn from(message: String) -> Self {
        Self::Failure(message)
    }
}

impl From<&str> for AgentError {
    fn from(message: &str) -> Self {
        Self::Failure(message.to_string())
    }
}

impl From<mpsc::error::SendError<AgentInput>> for AgentError {
    fn from(_: mpsc::error::SendError<AgentInput>) -> Self {
        Self::InputChannelClosed
    }
}

impl From<mpsc::error::SendError<AgentEvent>> for AgentError {
    fn from(_: mpsc::error::SendError<AgentEvent>) -> Self {
        Self::EventChannelClosed
    }
}

impl From<AgentCatalogError> for AgentError {
    fn from(error: AgentCatalogError) -> Self {
        Self::Configuration(error.to_string())
    }
}
