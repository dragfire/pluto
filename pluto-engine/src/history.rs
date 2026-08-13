//! Conversation history and resumable-session API.
//!
//! Persistence is deliberately hidden behind [`History`]. Frontends need to
//! open history, inspect sessions, and reconcile interrupted work; they do not
//! need to select or implement the storage backend used by the engine.

use crate::agent::AgentState;
use crate::providers::ToolCallId;
use crate::store::{HistoryStore as _, SqliteStore};
use std::path::Path;

pub use crate::store::{
    HistoryEntry, HistoryError, InterruptionCause, Message, Role, SessionSummary, ToolOutcome,
};

pub type Result<T> = std::result::Result<T, HistoryError>;

/// Which durable session a caller wants to resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelector {
    Latest,
    Id(String),
}

/// A session normalized for safe restart, including its durable transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumedSession {
    pub id: String,
    pub entries: Vec<HistoryEntry>,
}

#[derive(Debug)]
pub struct History {
    store: SqliteStore,
}

impl History {
    /// Opens the durable history at `path`, creating it when absent.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let path = path.to_str().ok_or_else(|| HistoryError::InvalidPath {
            path: path.to_path_buf(),
        })?;
        Ok(Self {
            store: SqliteStore::connect(path).await?,
        })
    }

    /// Opens an isolated, process-local history for tests and fixture playback.
    pub async fn in_memory() -> Result<Self> {
        Ok(Self {
            store: SqliteStore::connect(":memory:").await?,
        })
    }

    /// Loads the typed entries for a session in insertion order.
    pub async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        self.store.load_entries(session_id).await
    }

    pub(crate) async fn get_state(&self, session_id: &str) -> Result<AgentState> {
        self.store.get_state(session_id).await
    }

    pub(crate) async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()> {
        self.store.update_state(session_id, state).await
    }

    pub(crate) async fn finalize_interruption(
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

    /// Resolves, reconciles, and loads one session as a single engine operation.
    pub async fn resume(&self, selector: SessionSelector) -> Result<ResumedSession> {
        let sessions = self.list_sessions().await?;
        let id = match selector {
            SessionSelector::Latest => sessions
                .first()
                .map(|session| session.id.clone())
                .ok_or(HistoryError::NoSessions)?,
            SessionSelector::Id(id) => {
                if !sessions.iter().any(|session| session.id == id) {
                    return Err(HistoryError::UnknownSession { session_id: id });
                }
                id
            }
        };

        let state = self.get_state(&id).await?;
        let (active, unresolved) = match &state {
            AgentState::AwaitingApproval { calls, .. } => (
                true,
                calls.iter().map(|call| call.id.clone()).collect::<Vec<_>>(),
            ),
            AgentState::ExecutingTools { pending } => (true, pending.iter().cloned().collect()),
            AgentState::AwaitingLlm { .. } => (true, Vec::new()),
            AgentState::Faulted(_) | AgentState::Idle => (false, Vec::new()),
        };
        if active {
            self.finalize_interruption(&id, &unresolved, InterruptionCause::ProcessEnded)
                .await?;
        }

        Ok(ResumedSession {
            entries: self.load_entries(&id).await?,
            id,
        })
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

    async fn save_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        self.store.save_messages(session_id, messages).await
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

#[cfg(test)]
mod tests {
    use super::{History, Message, Role, SessionSelector};
    use crate::agent::{AgentState, LlmPhase};
    use crate::store::HistoryStore as _;

    #[tokio::test]
    async fn resume_reconciles_active_state_before_returning_history() {
        let history = History::in_memory().await.unwrap();
        history
            .save_message(
                "recovery",
                Message {
                    role: Role::User,
                    content: "continue".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        history
            .update_state(
                "recovery",
                AgentState::AwaitingLlm {
                    phase: LlmPhase::Streaming,
                },
            )
            .await
            .unwrap();

        let resumed = history
            .resume(SessionSelector::Id("recovery".to_string()))
            .await
            .unwrap();

        assert_eq!(resumed.id, "recovery");
        assert!(resumed.entries.iter().any(|entry| {
            entry
                .clone()
                .into_message()
                .content
                .contains("process ended")
        }));
        assert_eq!(
            history.get_state("recovery").await.unwrap(),
            AgentState::Idle
        );
    }
}
