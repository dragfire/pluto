//! Conversation history and resumable-session API.
//!
//! Persistence is deliberately hidden behind [`History`]. Frontends need to
//! open history, inspect sessions, and reconcile interrupted work; they do not
//! need to select or implement the storage backend used by the engine.

use crate::agent::AgentState;
use crate::providers::ToolCallId;
use crate::store::{HistoryStore as _, SqliteStore};

pub use crate::store::{
    HistoryEntry, InterruptionCause, Message, Role, SessionSummary, StoreError,
};

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug)]
pub struct History {
    store: SqliteStore,
}

impl History {
    /// Opens the durable history at `path`, creating it when absent.
    pub async fn connect(path: impl AsRef<str>) -> Result<Self> {
        Ok(Self {
            store: SqliteStore::connect(path.as_ref()).await?,
        })
    }

    /// Loads the typed entries for a session in insertion order.
    pub async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        self.store.load_entries(session_id).await
    }

    /// Returns the last durable agent state for a session.
    pub async fn get_state(&self, session_id: &str) -> Result<AgentState> {
        self.store.get_state(session_id).await
    }

    /// Replaces the durable agent state for a session.
    pub async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()> {
        self.store.update_state(session_id, state).await
    }

    /// Atomically records an interrupted turn and returns newly cancelled calls.
    pub async fn finalize_interruption(
        &self,
        session_id: &str,
        unresolved: &[ToolCallId],
        cause: InterruptionCause,
    ) -> Result<Vec<ToolCallId>> {
        self.store
            .finalize_interruption(session_id, unresolved, cause)
            .await
    }

    /// Lists stored sessions from most to least recently active.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.store.list_sessions().await
    }
}

#[async_trait::async_trait]
impl crate::store::HistoryStore for History {
    async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        self.store.load_entries(session_id).await
    }

    async fn save_message(&self, session_id: &str, message: Message) -> Result<()> {
        self.store.save_message(session_id, message).await
    }

    async fn get_state(&self, session_id: &str) -> Result<AgentState> {
        self.store.get_state(session_id).await
    }

    async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()> {
        self.store.update_state(session_id, state).await
    }

    async fn finalize_interruption(
        &self,
        session_id: &str,
        unresolved: &[ToolCallId],
        cause: InterruptionCause,
    ) -> Result<Vec<ToolCallId>> {
        self.store
            .finalize_interruption(session_id, unresolved, cause)
            .await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.store.list_sessions().await
    }
}
