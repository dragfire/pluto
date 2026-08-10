pub mod sqlite;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
pub use sqlite::SqliteStore;
use thiserror::Error;

use crate::agent::AgentState;
use crate::providers::ToolCall;

/// Failures returned by the history-store boundary.
///
/// Persistence errors stay distinct from provider and tool failures so a
/// frontend can decide whether a failed write should stop a session without
/// matching on database-library error text.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database operation failed: {0}")]
    Database(#[source] sqlx::Error),
    #[error("invalid tool-call history for session {session_id:?}: {source}")]
    InvalidMessage {
        session_id: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid agent state for session {session_id:?}: {source}")]
    InvalidState {
        session_id: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("unable to serialize {kind}: {source}")]
    Serialization {
        kind: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Both encodings are renamed together on purpose. `sqlx` was lowercasing while
/// serde defaulted to the variant names, so rows written through one path could
/// not be read through the other: a store that predates this holds `"User"` and
/// fails to decode with `invalid value "\"User\"" for enum Role`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Assistant,
    System,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// The assistant's reasoning tokens, when the provider reported them
    /// separately from `content`.
    ///
    /// Kept rather than displayed: a model in thinking mode is sent its own
    /// reasoning back with the turn it belongs to, and DeepSeek rejects the
    /// next request outright without it ("the `reasoning_content` in the
    /// thinking mode must be passed back to the API"). Only assistant messages
    /// ever carry it.
    #[serde(default)]
    pub reasoning: Option<String>,
}

/// Enough of a stored session to identify it without loading its messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub messages: usize,
    /// The session's opening request, which is what a person recognises it by.
    pub opening_prompt: String,
}

#[async_trait]
pub trait HistoryStore: Send + Sync {
    async fn load_history(&self, session_id: &str) -> Result<Vec<Message>>;
    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()>;
    async fn get_state(&self, session_id: &str) -> Result<AgentState>;
    async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()>;

    /// Stored sessions, most recently active first.
    ///
    /// Recency comes from the message id, which is monotonic across the whole
    /// table, so ordering needs no timestamp column and cannot disagree with
    /// insertion order.
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>>;
}
