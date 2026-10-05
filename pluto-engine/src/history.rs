//! Conversation history and resumable-session API.
//!
//! Persistence is deliberately hidden behind [`History`]. Frontends need to
//! open history, inspect sessions, and reconcile interrupted work; they do not
//! need to select or implement the storage backend used by the engine.

use crate::agent::AgentState;
use crate::providers::ToolCallId;
use crate::store::{HistoryStore as _, SqliteStore};
use crate::tools::PermissionRule;
use std::path::Path;
use std::time::SystemTime;

pub use crate::agent::AgentTransition;
pub use crate::store::{
    Checkpoint, CompactedHistory, GrantId, HistoryEntry, HistoryError, IdentifiedHistoryEntry,
    InterruptionCause, Message, MessageId, Role, SessionSummary, StoredGrant, ToolOutcome,
    WorkspaceKey,
};

pub type Result<T> = std::result::Result<T, HistoryError>;

/// Which durable session a caller wants to resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelector {
    /// The most recent session recorded in this workspace.
    ///
    /// The workspace is required rather than optional because "latest" without
    /// one is what let a session started in a main checkout be resumed, with no
    /// warning, from a git worktree beside it: the store is global to the
    /// machine, so an unscoped "latest" reaches across every project on it.
    LatestIn(WorkspaceKey),
    /// One named session, wherever it ran. Cross-workspace resume stays
    /// possible on purpose — it is reported by [`ResumedSession::workspace`],
    /// not prevented.
    Id(String),
}

/// A session normalized for safe restart, including its durable transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumedSession {
    pub id: String,
    pub entries: Vec<HistoryEntry>,
    /// Where the session originally ran, when that was recorded. Callers
    /// compare it against their own workspace to detect a cross-directory
    /// resume; `None` means the session has no workspace binding, which is
    /// unknown rather than mismatched.
    pub workspace: Option<WorkspaceKey>,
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

    pub(crate) async fn save_agent_transition(
        &self,
        session_id: &str,
        transition: AgentTransition,
    ) -> Result<()> {
        self.store
            .save_agent_transition(session_id, transition)
            .await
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

    /// Records the workspace `session_id` belongs to.
    ///
    /// First write wins, so calling it on resume cannot rewrite where a session
    /// came from. It is still worth calling there: a session that predates
    /// workspace binding gets bound to the directory it was next used in, which
    /// stops it acting as the unbound fallback for every other workspace on the
    /// machine forever after.
    pub async fn register_session(&self, session_id: &str, workspace: &WorkspaceKey) -> Result<()> {
        self.store.register_session(session_id, workspace).await
    }

    /// Lists stored sessions from most to least recently active.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.store.list_sessions().await
    }

    /// Persists a host-approval grant scoped to `workspace`.
    pub async fn save_grant(
        &self,
        workspace: &WorkspaceKey,
        rule: &PermissionRule,
    ) -> Result<GrantId> {
        self.store.save_grant(workspace, rule).await
    }

    /// Grants for `workspace` still live at `now`, pruning the rest.
    pub async fn load_grants(
        &self,
        workspace: &WorkspaceKey,
        now: SystemTime,
    ) -> Result<Vec<StoredGrant>> {
        self.store.load_grants(workspace, now).await
    }

    /// Removes one grant. Revoking an id that is already gone is not an error.
    pub async fn revoke_grant(&self, id: GrantId) -> Result<()> {
        self.store.revoke_grant(id).await
    }

    /// Resolves, reconciles, and loads one session as a single engine operation.
    pub async fn resume(&self, selector: SessionSelector) -> Result<ResumedSession> {
        let sessions = self.list_sessions().await?;
        let id = match &selector {
            SessionSelector::LatestIn(workspace) => latest_in(&sessions, workspace)
                .map(|session| session.id.clone())
                .ok_or(HistoryError::NoSessions)?,
            SessionSelector::Id(id) => {
                if !sessions.iter().any(|session| &session.id == id) {
                    return Err(HistoryError::UnknownSession {
                        session_id: id.clone(),
                    });
                }
                id.clone()
            }
        };
        let workspace = sessions
            .iter()
            .find(|session| session.id == id)
            .and_then(|session| session.workspace.clone());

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
            workspace,
        })
    }
}

/// The most recent session belonging to `workspace`, in the order
/// `list_sessions` already guarantees (most recently active first).
///
/// Two passes, not one: a session recorded in this workspace always wins, and
/// only when there is none does an unbound session become eligible.
/// Merging the two into a single `filter` would let an old unbound session from
/// an unrelated directory outrank a genuine match here purely by being newer —
/// which is the behavior this whole change exists to remove.
fn latest_in<'a>(
    sessions: &'a [SessionSummary],
    workspace: &WorkspaceKey,
) -> Option<&'a SessionSummary> {
    sessions
        .iter()
        .find(|session| session.workspace.as_ref() == Some(workspace))
        .or_else(|| {
            sessions
                .iter()
                .find(|session| session.workspace.is_none())
                .inspect(|session| {
                    tracing::info!(
                        session_id = %session.id,
                        workspace = %workspace,
                        "no session recorded in this workspace; resuming one without a workspace binding"
                    );
                })
        })
}

#[async_trait::async_trait]
impl crate::store::HistoryStore for History {
    async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        self.store.load_entries(session_id).await
    }

    async fn load_entries_span(
        &self,
        session_id: &str,
        after: Option<MessageId>,
        through: MessageId,
    ) -> Result<Vec<IdentifiedHistoryEntry>> {
        self.store
            .load_entries_span(session_id, after, through)
            .await
    }

    async fn load_compacted(&self, session_id: &str) -> Result<CompactedHistory> {
        self.store.load_compacted(session_id).await
    }

    async fn save_checkpoint(
        &self,
        session_id: &str,
        covers_through_id: MessageId,
        content: &str,
    ) -> Result<()> {
        self.store
            .save_checkpoint(session_id, covers_through_id, content)
            .await
    }

    async fn checkpoint_boundary(
        &self,
        session_id: &str,
        keep_recent: usize,
    ) -> Result<Option<MessageId>> {
        self.store
            .checkpoint_boundary(session_id, keep_recent)
            .await
    }

    async fn covered_tool_call_ids(
        &self,
        session_id: &str,
        boundary: MessageId,
    ) -> Result<Vec<String>> {
        self.store.covered_tool_call_ids(session_id, boundary).await
    }

    async fn save_message(&self, session_id: &str, message: Message) -> Result<()> {
        self.store.save_message(session_id, message).await
    }

    async fn save_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        self.store.save_messages(session_id, messages).await
    }

    async fn save_agent_transition(
        &self,
        session_id: &str,
        transition: AgentTransition,
    ) -> Result<()> {
        self.store
            .save_agent_transition(session_id, transition)
            .await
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

    async fn register_session(&self, session_id: &str, workspace: &WorkspaceKey) -> Result<()> {
        self.store.register_session(session_id, workspace).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.store.list_sessions().await
    }

    async fn save_grant(&self, workspace: &WorkspaceKey, rule: &PermissionRule) -> Result<GrantId> {
        self.store.save_grant(workspace, rule).await
    }

    async fn load_grants(
        &self,
        workspace: &WorkspaceKey,
        now: SystemTime,
    ) -> Result<Vec<StoredGrant>> {
        self.store.load_grants(workspace, now).await
    }

    async fn revoke_grant(&self, id: GrantId) -> Result<()> {
        self.store.revoke_grant(id).await
    }
}

#[cfg(test)]
mod tests {
    use super::{History, HistoryError, Message, Role, SessionSelector, WorkspaceKey};
    use crate::agent::{AgentState, LlmPhase};
    use crate::store::HistoryStore as _;
    use std::path::Path;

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

    /// `WorkspaceKey::new` canonicalizes, so a key for a path that does not
    /// exist on this machine falls back to the path as written. That is exactly
    /// what these tests want: two stable, distinct, non-colliding keys.
    fn key(path: &str) -> WorkspaceKey {
        WorkspaceKey::new(Path::new(path))
    }

    async fn session_in(history: &History, id: &str, workspace: &WorkspaceKey) {
        history.register_session(id, workspace).await.unwrap();
        history
            .save_message(
                id,
                Message {
                    role: Role::User,
                    content: format!("prompt for {id}"),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn latest_skips_a_newer_session_from_another_workspace() {
        let history = History::in_memory().await.unwrap();
        let main = key("/projects/pluto");
        let worktree = key("/projects/worktrees/pluto-feat");
        session_in(&history, "in-worktree", &worktree).await;
        // Written second, so it is the globally most recent session — the shape
        // an unscoped "latest" returns regardless of where the user is standing.
        session_in(&history, "in-main", &main).await;

        let resumed = history
            .resume(SessionSelector::LatestIn(worktree.clone()))
            .await
            .unwrap();

        assert_eq!(resumed.id, "in-worktree");
        assert_eq!(resumed.workspace, Some(worktree));
    }

    #[tokio::test]
    async fn latest_in_a_workspace_with_no_sessions_finds_nothing() {
        let history = History::in_memory().await.unwrap();
        session_in(&history, "elsewhere", &key("/projects/other")).await;

        let error = history
            .resume(SessionSelector::LatestIn(key("/projects/pluto")))
            .await
            .unwrap_err();

        assert!(
            matches!(error, HistoryError::NoSessions),
            "a session from another workspace must not be offered here: {error:?}"
        );
    }

    /// An unbound session must stay reachable until it is explicitly bound.
    #[tokio::test]
    async fn latest_falls_back_to_an_unbound_session() {
        let history = History::in_memory().await.unwrap();
        history
            .save_message(
                "legacy",
                Message {
                    role: Role::User,
                    content: "from before".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();

        let resumed = history
            .resume(SessionSelector::LatestIn(key("/projects/pluto")))
            .await
            .unwrap();

        assert_eq!(resumed.id, "legacy");
        assert_eq!(resumed.workspace, None);
    }

    /// The fallback must not outrank a real match merely by being newer.
    #[tokio::test]
    async fn a_bound_session_wins_over_a_newer_unbound_one() {
        let history = History::in_memory().await.unwrap();
        let here = key("/projects/pluto");
        session_in(&history, "bound", &here).await;
        history
            .save_message(
                "legacy",
                Message {
                    role: Role::User,
                    content: "newer but unbound".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();

        let resumed = history
            .resume(SessionSelector::LatestIn(here))
            .await
            .unwrap();

        assert_eq!(resumed.id, "bound");
    }

    /// Resuming by id across workspaces stays allowed; the origin is reported
    /// so the caller can say so rather than silently repointing the agent.
    #[tokio::test]
    async fn resuming_by_id_reports_the_workspace_it_came_from() {
        let history = History::in_memory().await.unwrap();
        let main = key("/projects/pluto");
        session_in(&history, "from-main", &main).await;

        let resumed = history
            .resume(SessionSelector::Id("from-main".to_string()))
            .await
            .unwrap();

        assert_eq!(resumed.workspace, Some(main));
    }

    #[tokio::test]
    async fn a_session_s_workspace_is_the_one_it_was_born_in() {
        let history = History::in_memory().await.unwrap();
        let birthplace = key("/projects/pluto");
        session_in(&history, "session", &birthplace).await;
        // What resuming elsewhere does: registering again must not relocate it.
        history
            .register_session("session", &key("/projects/worktrees/pluto-feat"))
            .await
            .unwrap();

        let sessions = history.list_sessions().await.unwrap();
        let session = sessions.iter().find(|it| it.id == "session").unwrap();
        assert_eq!(session.workspace, Some(birthplace));
    }
}
