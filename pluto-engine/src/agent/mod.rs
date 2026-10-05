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
use crate::providers::ProviderError;
use crate::tools::ToolError;

mod budget;
mod catalog;
mod compaction;
mod fsm;
mod markdown;
mod protocol;
mod resolve;
mod runner;
mod spec;

pub use budget::{
    BudgetKind, BudgetUsage, BudgetWarning, DEFAULT_MAX_ACTIVE_SECS, DEFAULT_MAX_MODEL_REQUESTS,
    DEFAULT_MAX_MODEL_SILENCE_SECS, PromptTurnBudget,
};
pub use catalog::{
    AgentCatalog, AgentCatalogBuilder, AgentCatalogError, AgentDefinition, AgentLoadFailure,
    AgentSource,
};
pub use compaction::{
    COMPACTION_THRESHOLD_PERCENT, CompactionOutcome, CompactionRequest, KEEP_RECENT_ENTRIES,
    ModelCompactor, SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_SYSTEM_PROMPT, SummaryRejection,
    compaction_threshold_bytes, min_reclaim_bytes,
};
pub use fsm::transition;
pub use protocol::{
    AgentCapabilitySnapshot, AgentEvent, AgentInput, AgentState, AgentTransition, ApprovalCall,
    ApprovalDecision, CompactionBudgetDecision, CompactionFailure, ContextBudgetSource,
    ContextSnapshot, LlmPhase, MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId,
    SteerRejection, SteerRequest, ToolBatchCall, ToolStatus, WORKSPACE_GRANT_TTL,
};
pub use resolve::resolve_agent;
pub use runner::{AgentRunner, AgentSelection, SpecResolver};
pub use spec::{Agent, AgentSpec, RESERVED_AGENTS, ToolFilter};

pub use crate::context::{BYTES_PER_TOKEN, DEFAULT_MAX_HISTORY_BYTES, ResolvedHistoryBudget};

/// Stable failures returned by the engine's public runner boundary.
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("invalid agent configuration: {0}")]
    Configuration(String),
    #[error("provider failed: {0}")]
    Provider(#[source] ProviderError),
    #[error("history persistence failed: {0}")]
    Persistence(#[source] HistoryError),
    #[error("tool failed: {0}")]
    Tool(#[source] ToolError),
    #[error("workspace diff task failed: {0}")]
    WorkspaceDiff(#[source] tokio::task::JoinError),
    #[error("agent input channel is closed")]
    InputChannelClosed,
    #[error("agent event channel is closed")]
    EventChannelClosed,
    // Generic failures already carry the user-facing message from the task
    // boundary; adding another label here would change persisted fault text.
    #[error("{0}")]
    Failure(String),
}

pub type Result<T> = std::result::Result<T, AgentError>;

impl From<HistoryError> for AgentError {
    fn from(error: HistoryError) -> Self {
        Self::Persistence(error)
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
