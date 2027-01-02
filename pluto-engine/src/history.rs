//! Conversation history and resumable-session API.
//!
//! Persistence is deliberately hidden behind [`History`]. Frontends need to
//! open history, inspect sessions, and reconcile interrupted work; they do not
//! need to select or implement the storage backend used by the engine.

use crate::agent::AgentState;
use crate::identity::SubagentId;
use crate::providers::ToolCallId;
pub(crate) use crate::store::SubagentFinalizationCheckpoint;
use crate::store::{HistoryStore as _, SqliteStore};
use crate::tools::PermissionRule;
use std::path::Path;
use std::time::SystemTime;

pub use crate::agent::AgentTransition;
pub use crate::identity::NoticeId;
pub(crate) use crate::store::CompactedHistory;
pub use crate::store::{
    Checkpoint, CompletionNoticeKind, CompletionNoticePage, CompletionNoticePageEntry,
    DeliveryOutcome, GrantId, HistoryEntry, HistoryError, IdentifiedHistoryEntry,
    InterruptionCause, MAX_COMPLETION_NOTICE_PAGE_SIZE, MAX_NOTICE_BYTES, MAX_NOTICE_TITLE_BYTES,
    MAX_SUBAGENT_OUTCOME_BYTES, MAX_SUBAGENT_PAGE_SIZE, Message, MessageId, NoticeState,
    PendingCompletionNotice, Role, SessionSummary, StoredGrant, SubagentMode,
    SubagentOperationScope, SubagentPage, SubagentPageEntry, SubagentRecord, SubagentRecordStatus,
    SubagentRegistration, SubagentRegistrationResult, SubagentTerminalStatus,
    SubagentTerminalUpdate, SubagentTerminalWrite, ToolOutcome, WorkspaceKey,
};

pub type Result<T> = std::result::Result<T, HistoryError>;

/// Stable identity for the assistant tool call that requested a child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallOccurrence {
    pub parent_session_id: String,
    pub issuing_message_id: MessageId,
    pub call_id: ToolCallId,
}

/// Which durable session a caller wants to resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelector {
    /// The most recent session recorded in this workspace.
    ///
    /// The workspace is required rather than optional: the store is global to
    /// the machine, so an unscoped "latest" reaches across every project on it,
    /// including a git worktree beside this checkout.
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
        Ok(self
            .load_identified_entries(session_id)
            .await?
            .into_iter()
            .map(|identified| identified.entry)
            .collect())
    }

    /// Loads every typed history entry with its durable message row identity.
    pub async fn load_identified_entries(
        &self,
        session_id: &str,
    ) -> Result<Vec<IdentifiedHistoryEntry>> {
        self.store.load_identified_entries(session_id).await
    }

    /// Appends one message and returns the durable row id.
    pub async fn append_message_identified(
        &self,
        session_id: &str,
        message: Message,
    ) -> Result<MessageId> {
        self.store
            .append_message_identified(session_id, message)
            .await
    }

    /// Atomically registers a child against the assistant call occurrence that
    /// requested it. Replaying the same occurrence returns its existing row.
    pub async fn register_subagent(
        &self,
        registration: SubagentRegistration,
    ) -> Result<SubagentRegistrationResult> {
        self.store.register_subagent(registration).await
    }

    /// Looks up one child only when it belongs to `parent_session_id`.
    pub async fn get_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        self.store.get_subagent(parent_session_id, id).await
    }

    /// Restores a child by the exact assistant-message and provider-call pair.
    pub async fn get_subagent_by_occurrence(
        &self,
        occurrence: &ToolCallOccurrence,
    ) -> Result<Option<SubagentRecord>> {
        self.store.get_subagent_by_occurrence(occurrence).await
    }

    /// Reads one bounded keyset page using a captured ordinal high-water mark.
    pub async fn list_subagents_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage> {
        self.store
            .list_subagents_page(parent_session_id, after_ordinal, high_water_ordinal, limit)
            .await
    }

    /// Reads one bounded keyset page restricted to a single operation of one
    /// runtime. Rows without a runtime key never match.
    pub async fn list_operation_subagents_page(
        &self,
        scope: SubagentOperationScope<'_>,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage> {
        self.store
            .list_operation_subagents_page(scope, after_ordinal, high_water_ordinal, limit)
            .await
    }

    /// Closes new work for a child before its finalizer starts.
    pub async fn mark_subagent_cancelling(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        self.store
            .mark_subagent_cancelling(parent_session_id, id)
            .await
    }

    /// Marks a child for boot reconciliation after durable finalization fails.
    pub async fn mark_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        self.store
            .mark_subagent_finalization_failed(parent_session_id, id)
            .await
    }

    pub(crate) async fn checkpoint_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<SubagentFinalizationCheckpoint> {
        self.store
            .checkpoint_subagent_finalization_failed(parent_session_id, id)
            .await
    }

    /// Conditionally records a terminal status and bounded outcome.
    pub async fn finish_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
        update: SubagentTerminalUpdate,
    ) -> Result<SubagentTerminalWrite> {
        self.store
            .finish_subagent(parent_session_id, id, update)
            .await
    }

    /// Atomically inserts a bounded notice for a finished detached or spawned
    /// child and marks its stable notice id delivered.
    pub async fn insert_completion_notice(
        &self,
        parent_session_id: &str,
        notice_id: &NoticeId,
        message: Message,
    ) -> Result<DeliveryOutcome> {
        self.store
            .insert_completion_notice(parent_session_id, notice_id, message)
            .await
    }

    /// Reads a bounded keyset page of unnotified terminal detached and spawned children.
    pub async fn list_pending_completion_notices_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<CompletionNoticePage> {
        self.store
            .list_pending_completion_notices_page(
                parent_session_id,
                after_ordinal,
                high_water_ordinal,
                limit,
            )
            .await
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
            AgentState::AwaitingChildren => (true, Vec::new()),
            AgentState::Faulted(_) | AgentState::Idle => (false, Vec::new()),
        };
        if active {
            self.finalize_interruption(&id, &unresolved, InterruptionCause::ProcessEnded)
                .await?;
        }
        self.reconcile_subagents(&id).await?;

        Ok(ResumedSession {
            entries: self.load_entries(&id).await?,
            id,
            workspace,
        })
    }

    /// Reconciles one `finalization_failed` row with its interruption atomically.
    /// Rows owned by another live runtime in this process are left untouched.
    pub(crate) async fn reconcile_unowned_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
        requesting_runtime: &crate::identity::RuntimeKey,
    ) -> Result<Option<SubagentRecord>> {
        self.store
            .reconcile_finalization_failed_subagent(
                parent_session_id,
                id,
                requesting_runtime,
                &reconciliation_failure_outcome(),
            )
            .await
    }

    async fn reconcile_subagents(&self, parent_session_id: &str) -> Result<()> {
        let entries = self
            .store
            .load_reconcilable_subagents(parent_session_id)
            .await?;
        for entry in entries {
            let ordinal = entry.ordinal();
            let subagent_id = entry
                .id()
                .map(SubagentId::as_str)
                .unwrap_or("<invalid>")
                .to_string();
            let child = match entry.into_record() {
                Ok(child) => child,
                Err(error) => {
                    tracing::error!(
                        subagent_id = %subagent_id,
                        ordinal,
                        %error,
                        "could not decode subagent row during boot reconciliation"
                    );
                    continue;
                }
            };
            if let Err(error) = self.reconcile_subagent(parent_session_id, child).await {
                tracing::error!(
                    subagent_id = %subagent_id,
                    ordinal,
                    %error,
                    "could not reconcile subagent during resume"
                );
            }
        }
        Ok(())
    }

    async fn reconcile_subagent(
        &self,
        parent_session_id: &str,
        child: SubagentRecord,
    ) -> Result<()> {
        let cause = match child.status {
            SubagentRecordStatus::FinalizationFailed => InterruptionCause::AgentFault,
            SubagentRecordStatus::Running | SubagentRecordStatus::Cancelling => {
                InterruptionCause::ProcessEnded
            }
            SubagentRecordStatus::Terminal(_) => return Ok(()),
        };
        let child_session_id = child.child_session_id.as_str();
        let state = self.get_state(child_session_id).await?;
        let unresolved = unresolved_calls(&state);
        if let Err(error) = self
            .finalize_interruption(child_session_id, &unresolved, cause)
            .await
        {
            self.mark_reconciliation_failed(parent_session_id, &child.id)
                .await;
            return Err(error);
        }

        let outcome = reconciliation_failure_outcome();
        let now = SystemTime::now();
        let terminal_write = match self
            .store
            .finish_subagent(
                parent_session_id,
                &child.id,
                SubagentTerminalUpdate {
                    status: SubagentTerminalStatus::Failed,
                    outcome,
                    input_tokens: None,
                    output_tokens: None,
                    ended_at: now,
                    retired_at: now,
                },
            )
            .await
        {
            Ok(terminal_write) => terminal_write,
            Err(error) => {
                self.mark_reconciliation_failed(parent_session_id, &child.id)
                    .await;
                return Err(error);
            }
        };
        match terminal_write {
            SubagentTerminalWrite::Applied
            | SubagentTerminalWrite::AlreadyApplied
            | SubagentTerminalWrite::AlreadyTerminal(_) => Ok(()),
            SubagentTerminalWrite::NotFound => Err(HistoryError::InvalidSubagentRecord {
                subagent_id: child.id.as_str().to_string(),
                detail: "row disappeared during boot reconciliation".to_string(),
            }),
        }
    }

    async fn mark_reconciliation_failed(&self, parent_session_id: &str, id: &SubagentId) {
        match self
            .store
            .mark_subagent_finalization_failed(parent_session_id, id)
            .await
        {
            Ok(Some(SubagentRecord {
                status: SubagentRecordStatus::Terminal(_),
                ..
            })) => {}
            Ok(Some(_)) => {}
            Ok(None) => tracing::warn!(
                subagent_id = %id.as_str(),
                "subagent row disappeared while recording finalization failure"
            ),
            Err(error) => tracing::warn!(
                subagent_id = %id.as_str(),
                %error,
                "could not record subagent finalization failure"
            ),
        }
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

fn reconciliation_failure_outcome() -> serde_json::Value {
    serde_json::json!({
        "status": "failed",
        "summary": "The child process ended before a durable result was recorded.",
        "changed_files": {
            "tracked": [],
            "shared": [],
            "untracked_writes_possible": true,
            "truncated": true
        },
        "verification": [],
        "unresolved": ["The child process ended before its changes and verification could be recorded; inspect the workspace before relying on the result."],
        "truncation": {
            "summary": false,
            "verification": false,
            "unresolved": false
        }
    })
}

pub(crate) fn unresolved_calls(state: &AgentState) -> Vec<ToolCallId> {
    match state {
        AgentState::AwaitingApproval { calls, .. } => {
            calls.iter().map(|call| call.id.clone()).collect()
        }
        AgentState::ExecutingTools { pending } => pending.iter().cloned().collect(),
        AgentState::AwaitingLlm { .. }
        | AgentState::AwaitingChildren
        | AgentState::Faulted(_)
        | AgentState::Idle => Vec::new(),
    }
}

#[async_trait::async_trait]
impl crate::store::HistoryStore for History {
    async fn load_identified_entries(
        &self,
        session_id: &str,
    ) -> Result<Vec<IdentifiedHistoryEntry>> {
        self.store.load_identified_entries(session_id).await
    }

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

    async fn load_tool_result(
        &self,
        session_id: &str,
        id: MessageId,
    ) -> Result<Option<crate::store::StoredToolResult>> {
        self.store.load_tool_result(session_id, id).await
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

    async fn append_message_identified(
        &self,
        session_id: &str,
        message: Message,
    ) -> Result<MessageId> {
        self.store
            .append_message_identified(session_id, message)
            .await
    }

    async fn save_attached_result(
        &self,
        session_id: &str,
        result: Message,
        tool_call_id: &ToolCallId,
        attachment: &str,
    ) -> Result<()> {
        self.store
            .save_attached_result(session_id, result, tool_call_id, attachment)
            .await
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

    async fn register_subagent(
        &self,
        registration: SubagentRegistration,
    ) -> Result<SubagentRegistrationResult> {
        self.store.register_subagent(registration).await
    }

    async fn get_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        self.store.get_subagent(parent_session_id, id).await
    }

    async fn get_subagent_by_occurrence(
        &self,
        occurrence: &ToolCallOccurrence,
    ) -> Result<Option<SubagentRecord>> {
        self.store.get_subagent_by_occurrence(occurrence).await
    }

    async fn list_subagents_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage> {
        self.store
            .list_subagents_page(parent_session_id, after_ordinal, high_water_ordinal, limit)
            .await
    }

    async fn list_operation_subagents_page(
        &self,
        scope: SubagentOperationScope<'_>,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage> {
        self.store
            .list_operation_subagents_page(scope, after_ordinal, high_water_ordinal, limit)
            .await
    }

    async fn mark_subagent_cancelling(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        self.store
            .mark_subagent_cancelling(parent_session_id, id)
            .await
    }

    async fn mark_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        self.store
            .mark_subagent_finalization_failed(parent_session_id, id)
            .await
    }

    async fn checkpoint_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<SubagentFinalizationCheckpoint> {
        self.store
            .checkpoint_subagent_finalization_failed(parent_session_id, id)
            .await
    }

    async fn finish_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
        update: SubagentTerminalUpdate,
    ) -> Result<SubagentTerminalWrite> {
        self.store
            .finish_subagent(parent_session_id, id, update)
            .await
    }

    async fn load_reconcilable_subagents(
        &self,
        parent_session_id: &str,
    ) -> Result<Vec<SubagentPageEntry>> {
        self.store
            .load_reconcilable_subagents(parent_session_id)
            .await
    }

    async fn insert_completion_notice(
        &self,
        parent_session_id: &str,
        notice_id: &NoticeId,
        message: Message,
    ) -> Result<DeliveryOutcome> {
        self.store
            .insert_completion_notice(parent_session_id, notice_id, message)
            .await
    }

    async fn list_pending_completion_notices_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<CompletionNoticePage> {
        self.store
            .list_pending_completion_notices_page(
                parent_session_id,
                after_ordinal,
                high_water_ordinal,
                limit,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        History, HistoryError, Message, Role, SessionSelector, SubagentPageEntry, WorkspaceKey,
    };
    use crate::agent::{AgentState, LlmPhase};
    use crate::history::{
        SubagentMode, SubagentRecordStatus, SubagentRegistration, ToolCallOccurrence,
    };
    use crate::identity::SubagentId;
    use crate::providers::{ToolCall, ToolCallId};
    use crate::store::HistoryStore as _;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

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

    #[tokio::test]
    async fn resume_reconciles_usable_children_and_restores_root_beside_a_corrupt_row() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.db");
        let database_path = database.to_str().unwrap();
        let history = History::connect(database_path).await.unwrap();
        let workspace = key("/projects/subagents");
        history.register_session("root", &workspace).await.unwrap();
        history
            .save_message(
                "root",
                Message {
                    role: Role::User,
                    content: "root request".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let tool_calls = (1..=4)
            .map(|number| ToolCall {
                id: ToolCallId::from(format!("call_{number}")),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            })
            .collect();
        let message_id = history
            .append_message_identified(
                "root",
                Message {
                    role: Role::Assistant,
                    content: "delegating".to_string(),
                    tool_call_id: None,
                    tool_calls,
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();

        let ids = (1..=4)
            .map(|number| {
                SubagentId::try_from(format!("sa_{number:032x}")).expect("fixture id is canonical")
            })
            .collect::<Vec<_>>();
        for number in 1..=4 {
            let child_session_id = format!("child-{number}");
            history
                .register_subagent(SubagentRegistration {
                    id: ids[number - 1].clone(),
                    child_session_id: child_session_id.clone(),
                    continuation_of: None,
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "root".to_string(),
                        issuing_message_id: message_id,
                        call_id: ToolCallId::from(format!("call_{number}")),
                    },
                    operation_id: Some("op-1".to_string()),
                    runtime_key: crate::identity::RuntimeKey::generate()
                        .expect("runtime key generates"),
                    agent: "build".to_string(),
                    model: "test-model".to_string(),
                    mode: SubagentMode::Spawn,
                    prompt: format!("child request {number}"),
                    title: format!("child {number}"),
                    started_at: SystemTime::now(),
                })
                .await
                .unwrap();
            history
                .save_message(
                    &child_session_id,
                    Message {
                        role: Role::User,
                        content: format!("child request {number}"),
                        tool_call_id: None,
                        tool_calls: Vec::new(),
                        reasoning: None,
                        tool_status: None,
                    },
                )
                .await
                .unwrap();
        }

        history
            .save_message(
                "child-3",
                Message {
                    role: Role::Assistant,
                    content: "running a nested tool".to_string(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: ToolCallId::from("nested-call"),
                        name: "bash".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        history
            .update_state(
                "child-3",
                AgentState::ExecutingTools {
                    pending: std::collections::HashSet::from([ToolCallId::from("nested-call")]),
                },
            )
            .await
            .unwrap();
        history
            .mark_subagent_finalization_failed("root", &ids[2])
            .await
            .unwrap();

        let killed = history
            .get_subagent("root", &ids[3])
            .await
            .unwrap()
            .unwrap();
        let ended_at = killed.started_at + Duration::from_millis(1);
        assert_eq!(
            history
                .finish_subagent(
                    "root",
                    &ids[3],
                    super::SubagentTerminalUpdate {
                        status: super::SubagentTerminalStatus::Killed,
                        outcome: serde_json::json!({
                            "status": "killed",
                            "summary": "stopped after cancellation grace period",
                            "changed_files": {
                                "tracked": [],
                                "shared": [],
                                "untracked_writes_possible": true,
                                "truncated": true
                            },
                            "verification": [],
                            "unresolved": ["The child was stopped before its work could be fully reviewed."],
                            "truncation": {
                                "summary": false,
                                "verification": false,
                                "unresolved": false
                            }
                        }),
                        input_tokens: None,
                        output_tokens: None,
                        ended_at,
                        retired_at: ended_at,
                    },
                )
                .await
                .unwrap(),
            super::SubagentTerminalWrite::Applied
        );

        let raw_pool = sqlx::SqlitePool::connect(database_path).await.unwrap();
        sqlx::query("UPDATE subagents SET outcome = '{\"status\":\"failed\"}' WHERE id = ?")
            .bind(ids[1].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);

        let resumed = history
            .resume(SessionSelector::LatestIn(workspace.clone()))
            .await
            .unwrap();
        assert_eq!(resumed.id, "root");
        assert!(resumed.entries.iter().any(|entry| {
            matches!(entry, super::HistoryEntry::Message(message) if message.content == "root request")
        }));
        assert_eq!(
            history
                .list_sessions()
                .await
                .unwrap()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["root"],
            "child transcripts must not appear as resumable root sessions"
        );
        for index in [0, 2] {
            assert_eq!(
                history
                    .get_subagent("root", &ids[index])
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                SubagentRecordStatus::Terminal(super::SubagentTerminalStatus::Failed)
            );
        }
        let child_entries = history.load_entries("child-3").await.unwrap();
        assert!(child_entries.iter().any(|entry| matches!(
            entry,
            super::HistoryEntry::ToolCancelled {
                tool_call_id,
                cause: super::InterruptionCause::AgentFault,
            } if tool_call_id.as_str() == "nested-call"
        )));
        assert_eq!(
            history
                .get_subagent("root", &ids[3])
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Terminal(super::SubagentTerminalStatus::Killed),
            "resume must preserve a durably finalized killed child"
        );
        assert!(matches!(
            history.get_subagent("root", &ids[1]).await,
            Err(HistoryError::InvalidSubagentRecord { .. })
        ));
        let page = history
            .list_subagents_page("root", None, None, 3)
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 3);
        assert!(matches!(
            &page.entries[1],
            SubagentPageEntry::Failure { id: Some(id), .. } if id == &ids[1]
        ));
    }

    #[tokio::test]
    async fn resume_skips_malformed_child_rows_without_losing_page_slots_or_healthy_siblings() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.db");
        let database_path = database.to_str().unwrap();
        let history = History::connect(database_path).await.unwrap();
        history
            .register_session("root", &key("/projects/subagents"))
            .await
            .unwrap();
        history
            .save_message(
                "root",
                Message {
                    role: Role::User,
                    content: "root request".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let tool_calls = (1..=6)
            .map(|number| ToolCall {
                id: ToolCallId::from(format!("call_{number}")),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            })
            .collect();
        let message_id = history
            .append_message_identified(
                "root",
                Message {
                    role: Role::Assistant,
                    content: "delegating".to_string(),
                    tool_call_id: None,
                    tool_calls,
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let ids = (1..=6)
            .map(|number| {
                SubagentId::try_from(format!("sa_{number:032x}")).expect("fixture id is canonical")
            })
            .collect::<Vec<_>>();
        for number in 1..=6 {
            history
                .register_subagent(SubagentRegistration {
                    id: ids[number - 1].clone(),
                    child_session_id: format!("child-{number}"),
                    continuation_of: None,
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "root".to_string(),
                        issuing_message_id: message_id,
                        call_id: ToolCallId::from(format!("call_{number}")),
                    },
                    operation_id: Some("op-1".to_string()),
                    runtime_key: crate::identity::RuntimeKey::generate()
                        .expect("runtime key generates"),
                    agent: "build".to_string(),
                    model: "test-model".to_string(),
                    mode: SubagentMode::Spawn,
                    prompt: format!("child request {number}"),
                    title: format!("child {number}"),
                    started_at: SystemTime::now(),
                })
                .await
                .unwrap();
        }

        let raw_pool = sqlx::SqlitePool::connect(database_path).await.unwrap();
        sqlx::query("UPDATE subagents SET id = ? WHERE id = ?")
            .bind("x".repeat(10_000))
            .bind(ids[1].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET ordinal = 0 WHERE id = ?")
            .bind(ids[2].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET ordinal = -1 WHERE id = ?")
            .bind(ids[4].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET ordinal = 70000 WHERE id = ?")
            .bind(ids[5].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);

        let first = history
            .list_subagents_page("root", None, None, 2)
            .await
            .unwrap();
        assert_eq!(first.high_water_ordinal, 70000);
        assert!(first.has_more);
        assert!(matches!(
            &first.entries[0],
            SubagentPageEntry::Failure {
                ordinal: -1,
                id: Some(id),
                ..
            } if id == &ids[4]
        ));
        assert!(matches!(
            &first.entries[1],
            SubagentPageEntry::Failure {
                ordinal: 0,
                id: Some(id),
                ..
            } if id == &ids[2]
        ));

        let second = history
            .list_subagents_page(
                "root",
                Some(first.entries[1].ordinal()),
                Some(first.high_water_ordinal),
                2,
            )
            .await
            .unwrap();
        assert!(second.has_more);
        assert!(matches!(
            &second.entries[0],
            SubagentPageEntry::Record(record) if record.id == ids[0]
        ));
        assert!(matches!(
            &second.entries[1],
            SubagentPageEntry::Failure {
                ordinal: 2,
                id: None,
                error: HistoryError::InvalidSubagentRecord { subagent_id, .. },
            } if subagent_id == "<invalid>"
        ));

        let third = history
            .list_subagents_page(
                "root",
                Some(second.entries[1].ordinal()),
                Some(second.high_water_ordinal),
                2,
            )
            .await
            .unwrap();
        assert!(!third.has_more);
        assert!(matches!(
            &third.entries[0],
            SubagentPageEntry::Record(record) if record.id == ids[3]
        ));
        assert!(matches!(
            &third.entries[1],
            SubagentPageEntry::Failure {
                ordinal: 70000,
                id: Some(id),
                ..
            } if id == &ids[5]
        ));

        let resumed = history
            .resume(SessionSelector::Id("root".to_string()))
            .await
            .unwrap();
        assert_eq!(resumed.id, "root");
        assert!(resumed.entries.iter().any(|entry| {
            matches!(entry, super::HistoryEntry::Message(message) if message.content == "root request")
        }));
        for index in [0, 3] {
            assert_eq!(
                history
                    .get_subagent("root", &ids[index])
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                SubagentRecordStatus::Terminal(super::SubagentTerminalStatus::Failed)
            );
        }
        assert!(
            history
                .get_subagent("root", &ids[1])
                .await
                .unwrap()
                .is_none()
        );
        for index in [2, 4, 5] {
            assert!(matches!(
                history.get_subagent("root", &ids[index]).await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));
        }
    }

    #[tokio::test]
    async fn cancelled_registration_rolls_back_before_reusing_the_store() {
        let history = std::sync::Arc::new(History::in_memory().await.unwrap());
        history
            .register_session("root", &key("/projects/subagent-abort"))
            .await
            .unwrap();
        let message_id = history
            .append_message_identified(
                "root",
                Message {
                    role: Role::Assistant,
                    content: "delegating".to_string(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: ToolCallId::from("call_1"),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let registration = SubagentRegistration {
            id: SubagentId::try_from("sa_00000000000000000000000000000001")
                .expect("fixture id is canonical"),
            child_session_id: "child".to_string(),
            continuation_of: None,
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: message_id,
                call_id: ToolCallId::from("call_1"),
            },
            operation_id: Some("op-1".to_string()),
            runtime_key: crate::identity::RuntimeKey::generate().expect("runtime key generates"),
            agent: "build".to_string(),
            model: "test-model".to_string(),
            mode: SubagentMode::Spawn,
            prompt: "child request".to_string(),
            title: "child".to_string(),
            started_at: SystemTime::now(),
        };
        let (entered, _release) = history.store.pause_next_registration_for_test();
        let retry_registration = registration.clone();
        let in_flight_history = std::sync::Arc::clone(&history);
        let in_flight =
            tokio::spawn(async move { in_flight_history.register_subagent(registration).await });
        entered.await.unwrap();
        in_flight.abort();
        assert!(
            in_flight
                .await
                .expect_err("registration task was aborted")
                .is_cancelled()
        );

        let child_id = SubagentId::try_from("sa_00000000000000000000000000000001")
            .expect("fixture id is canonical");
        assert!(
            history
                .get_subagent("root", &child_id)
                .await
                .unwrap()
                .is_none()
        );
        let retried = history
            .register_subagent(retry_registration)
            .await
            .expect("the rolled-back connection remains usable");
        assert!(retried.created);
        assert_eq!(retried.record.child_session_id, "child");
    }
}

#[cfg(test)]
mod completion_notice_tests {
    use super::{History, HistoryError, Message, NoticeId, PendingCompletionNotice, Role};
    use crate::history::{
        CompletionNoticeKind, DeliveryOutcome, MAX_COMPLETION_NOTICE_PAGE_SIZE, MAX_NOTICE_BYTES,
        MAX_NOTICE_TITLE_BYTES, NoticeState, SubagentMode, SubagentRecord, SubagentRecordStatus,
        SubagentRegistration, SubagentTerminalStatus, SubagentTerminalUpdate, ToolCallOccurrence,
    };
    use crate::identity::SubagentId;
    use crate::providers::{ToolCall, ToolCallId};
    use crate::store::{SubagentTerminalWrite, WorkspaceKey};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    const ROOT: &str = "notice-root";

    fn subagent_id(number: u8) -> SubagentId {
        SubagentId::try_from(format!("sa_{number:032x}")).expect("fixture id is canonical")
    }

    fn message(role: Role, content: &str, tool_calls: Vec<ToolCall>) -> Message {
        Message {
            role,
            content: content.to_string(),
            tool_call_id: None,
            tool_calls,
            reasoning: None,
            tool_status: None,
        }
    }

    async fn create_detached_children(
        history: &History,
        root: &str,
        count: u8,
        title: &str,
    ) -> Vec<SubagentId> {
        history
            .register_session(root, &WorkspaceKey::new(Path::new("/tmp/notice-tests")))
            .await
            .unwrap();
        let calls = (1..=count)
            .map(|number| ToolCall {
                id: ToolCallId::from(format!("delegate-{number}")),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            })
            .collect();
        let issuing_message_id = history
            .append_message_identified(root, message(Role::Assistant, "delegating", calls))
            .await
            .unwrap();

        let mut ids = Vec::new();
        for number in 1..=count {
            let id = subagent_id(number);
            let child_session_id = format!("{root}-child-{number}");
            let started_at = SystemTime::now()
                .checked_sub(Duration::from_secs(60))
                .expect("fixture time is after the epoch");
            let registration = SubagentRegistration {
                id: id.clone(),
                child_session_id,
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: root.to_string(),
                    issuing_message_id,
                    call_id: ToolCallId::from(format!("delegate-{number}")),
                },
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Detached,
                prompt: "inspect the fixture".to_string(),
                title: title.to_string(),
                started_at,
            };
            let registered = history.register_subagent(registration).await.unwrap();
            let ended_at = registered.record.started_at + Duration::from_millis(10);
            assert_eq!(
                history
                    .finish_subagent(
                        root,
                        &id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: serde_json::json!({
                                "status": "completed",
                                "summary": "PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED",
                                "changed_files": { "tracked": [], "shared": [] }
                            }),
                            input_tokens: Some(3),
                            output_tokens: Some(5),
                            ended_at,
                            retired_at: ended_at,
                        },
                    )
                    .await
                    .unwrap(),
                SubagentTerminalWrite::Applied
            );
            ids.push(id);
        }
        ids
    }

    async fn register_children_with_modes(
        history: &History,
        root: &str,
        modes: &[SubagentMode],
    ) -> Vec<SubagentRecord> {
        register_children_with_modes_and_titles(history, root, modes, |number| {
            format!("mode child {number}")
        })
        .await
    }

    async fn register_children_with_modes_and_titles(
        history: &History,
        root: &str,
        modes: &[SubagentMode],
        title_for_child: impl Fn(u8) -> String,
    ) -> Vec<SubagentRecord> {
        history
            .register_session(root, &WorkspaceKey::new(Path::new("/tmp/notice-tests")))
            .await
            .unwrap();
        let calls = modes
            .iter()
            .enumerate()
            .map(|(index, _)| ToolCall {
                id: ToolCallId::from(format!("mode-call-{}", index + 1)),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            })
            .collect();
        let issuing_message_id = history
            .append_message_identified(root, message(Role::Assistant, "delegating", calls))
            .await
            .unwrap();

        let mut records = Vec::with_capacity(modes.len());
        for (index, mode) in modes.iter().copied().enumerate() {
            let number = u8::try_from(index + 1).expect("fixture child id fits u8");
            let id = subagent_id(number);
            let started_at = SystemTime::UNIX_EPOCH
                + Duration::from_secs(10_000 + u64::try_from(index).unwrap());
            let registered = history
                .register_subagent(SubagentRegistration {
                    id,
                    child_session_id: format!("{root}-child-{number}"),
                    continuation_of: None,
                    occurrence: ToolCallOccurrence {
                        parent_session_id: root.to_string(),
                        issuing_message_id,
                        call_id: ToolCallId::from(format!("mode-call-{number}")),
                    },
                    operation_id: (mode != SubagentMode::Detached).then(|| "op-1".to_string()),
                    runtime_key: crate::identity::RuntimeKey::generate()
                        .expect("runtime key generates"),
                    agent: "build".to_string(),
                    model: "test-model".to_string(),
                    mode,
                    prompt: "inspect the fixture".to_string(),
                    title: title_for_child(number),
                    started_at,
                })
                .await
                .unwrap();
            records.push(registered.record);
        }
        records
    }

    async fn finish_completed_child(history: &History, record: &SubagentRecord) -> SubagentRecord {
        let ended_at = record.started_at + Duration::from_secs(10);
        assert_eq!(
            history
                .finish_subagent(
                    &record.parent_session_id,
                    &record.id,
                    SubagentTerminalUpdate {
                        status: SubagentTerminalStatus::Completed,
                        outcome: serde_json::json!({
                            "status": "completed",
                            "summary": "finished",
                            "changed_files": { "tracked": [], "shared": [] }
                        }),
                        input_tokens: Some(3),
                        output_tokens: Some(5),
                        ended_at,
                        retired_at: ended_at,
                    },
                )
                .await
                .unwrap(),
            SubagentTerminalWrite::Applied
        );
        history
            .get_subagent(&record.parent_session_id, &record.id)
            .await
            .unwrap()
            .unwrap()
    }

    async fn append_delegate_occurrence(
        history: &History,
        root: &str,
        call_id: &str,
    ) -> ToolCallOccurrence {
        let call_id = ToolCallId::from(call_id);
        let issuing_message_id = history
            .append_message_identified(
                root,
                message(
                    Role::Assistant,
                    "continuing a child",
                    vec![ToolCall {
                        id: call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                ),
            )
            .await
            .unwrap();
        ToolCallOccurrence {
            parent_session_id: root.to_string(),
            issuing_message_id,
            call_id,
        }
    }

    #[tokio::test]
    async fn continuations_reuse_history_and_register_only_after_the_thread_head_finishes() {
        let history = History::in_memory().await.unwrap();
        let source_id = create_detached_children(&history, ROOT, 1, "worker")
            .await
            .remove(0);
        let source = history
            .get_subagent(ROOT, &source_id)
            .await
            .unwrap()
            .unwrap();
        let prior_message_id = history
            .append_message_identified(
                &source.child_session_id,
                message(Role::Assistant, "earlier answer", Vec::new()),
            )
            .await
            .unwrap();
        let occurrence = append_delegate_occurrence(&history, ROOT, "continue_1").await;
        let first_follow_up_id = subagent_id(20);
        let registration = SubagentRegistration {
            id: first_follow_up_id.clone(),
            child_session_id: source.child_session_id.clone(),
            continuation_of: Some(source_id.clone()),
            occurrence,
            operation_id: Some("follow-up-op-1".to_string()),
            runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
            agent: source.agent.clone(),
            model: source.model.clone(),
            mode: SubagentMode::Spawn,
            prompt: "check the earlier answer".to_string(),
            title: source.title.clone(),
            started_at: SystemTime::now(),
        };

        let first_follow_up = history
            .register_subagent(registration.clone())
            .await
            .unwrap();
        assert!(first_follow_up.created);
        assert_eq!(
            first_follow_up.record.continuation_of,
            Some(source_id.clone())
        );
        assert_eq!(
            first_follow_up.record.child_session_id,
            source.child_session_id
        );
        assert_eq!(
            first_follow_up.record.history_start_message_id,
            prior_message_id
        );
        let replay = history.register_subagent(registration).await.unwrap();
        assert!(!replay.created);
        assert_eq!(replay.record.id, first_follow_up_id);

        let overlapping = SubagentRegistration {
            id: subagent_id(21),
            child_session_id: source.child_session_id.clone(),
            continuation_of: Some(source_id.clone()),
            occurrence: append_delegate_occurrence(&history, ROOT, "continue_2").await,
            operation_id: Some("follow-up-op-2".to_string()),
            runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
            agent: source.agent.clone(),
            model: source.model.clone(),
            mode: SubagentMode::Spawn,
            prompt: "another follow-up".to_string(),
            title: source.title.clone(),
            started_at: SystemTime::now(),
        };
        assert!(matches!(
            history.register_subagent(overlapping).await,
            Err(HistoryError::SubagentContinuationInProgress { subagent_id })
                if subagent_id == first_follow_up_id.as_str()
        ));

        finish_completed_child(&history, &first_follow_up.record).await;
        let newest_message_id = history
            .append_message_identified(
                &source.child_session_id,
                message(Role::Assistant, "follow-up answer", Vec::new()),
            )
            .await
            .unwrap();
        let second_follow_up = history
            .register_subagent(SubagentRegistration {
                id: subagent_id(22),
                child_session_id: source.child_session_id.clone(),
                continuation_of: Some(source_id),
                occurrence: append_delegate_occurrence(&history, ROOT, "continue_3").await,
                operation_id: Some("follow-up-op-3".to_string()),
                runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
                agent: source.agent,
                model: source.model,
                mode: SubagentMode::Spawn,
                prompt: "check the follow-up".to_string(),
                title: source.title,
                started_at: SystemTime::now(),
            })
            .await
            .unwrap();
        assert_eq!(
            second_follow_up.record.continuation_of,
            Some(first_follow_up_id)
        );
        assert_eq!(
            second_follow_up.record.history_start_message_id,
            newest_message_id
        );
        let child_history = history
            .load_entries(&second_follow_up.record.child_session_id)
            .await
            .unwrap();
        assert!(
            child_history
                .iter()
                .any(|entry| { entry.clone().into_message().content == "earlier answer" })
        );
        assert!(
            child_history
                .iter()
                .any(|entry| { entry.clone().into_message().content == "follow-up answer" })
        );
    }

    #[tokio::test]
    async fn failed_restart_reconciliation_recovers_via_row_reconciliation_once_store_returns() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.db");
        let database_path = database.to_str().unwrap();
        let history = History::connect(database_path).await.unwrap();
        history
            .register_session(
                ROOT,
                &WorkspaceKey::new(Path::new("/tmp/failed-reconciliation")),
            )
            .await
            .unwrap();
        let source_id = subagent_id(40);
        let source_registration = SubagentRegistration {
            id: source_id.clone(),
            child_session_id: "failed-reconciliation-child".to_string(),
            continuation_of: None,
            occurrence: append_delegate_occurrence(&history, ROOT, "reconcile-source").await,
            operation_id: Some("op-1".to_string()),
            runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
            agent: "build".to_string(),
            model: "test-model".to_string(),
            mode: SubagentMode::Spawn,
            prompt: "initial task".to_string(),
            title: "worker".to_string(),
            started_at: SystemTime::now(),
        };
        let source = history
            .register_subagent(source_registration)
            .await
            .unwrap()
            .record;
        history
            .append_message_identified(
                &source.child_session_id,
                message(Role::User, "initial task", Vec::new()),
            )
            .await
            .unwrap();
        let source = finish_completed_child(&history, &source).await;
        let interrupted = history
            .register_subagent(SubagentRegistration {
                id: subagent_id(41),
                child_session_id: source.child_session_id.clone(),
                continuation_of: Some(source_id.clone()),
                occurrence: append_delegate_occurrence(
                    &history,
                    ROOT,
                    "reconcile-interrupted-follow-up",
                )
                .await,
                operation_id: Some("op-2".to_string()),
                runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
                agent: source.agent.clone(),
                model: source.model.clone(),
                mode: SubagentMode::Spawn,
                prompt: "interrupted follow-up".to_string(),
                title: source.title.clone(),
                started_at: SystemTime::now(),
            })
            .await
            .unwrap()
            .record;
        drop(history);

        let controls = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(database_path)
                    .create_if_missing(false),
            )
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER block_reconciliation_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test reconciliation terminal persistence unavailable');
             END",
        )
        .execute(&controls)
        .await
        .unwrap();

        let history = History::connect(database_path).await.unwrap();
        let resumed = history
            .resume(super::SessionSelector::Id(ROOT.to_string()))
            .await
            .unwrap();
        assert_eq!(resumed.id, ROOT);
        assert_eq!(
            history
                .get_subagent(ROOT, &interrupted.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::FinalizationFailed
        );

        let continuation = SubagentRegistration {
            id: subagent_id(42),
            child_session_id: source.child_session_id.clone(),
            continuation_of: Some(source_id.clone()),
            occurrence: append_delegate_occurrence(&history, ROOT, "reconcile-follow-up").await,
            operation_id: Some("op-3".to_string()),
            runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
            agent: source.agent.clone(),
            model: source.model.clone(),
            mode: SubagentMode::Spawn,
            prompt: "follow up".to_string(),
            title: source.title.clone(),
            started_at: SystemTime::now(),
        };
        assert!(matches!(
            history.register_subagent(continuation.clone()).await,
            Err(HistoryError::SubagentContinuationInProgress { subagent_id })
                if subagent_id == interrupted.id.as_str()
        ));
        let requester = crate::identity::RuntimeKey::generate().unwrap();
        assert!(
            history
                .reconcile_unowned_subagent(ROOT, &interrupted.id, &requester)
                .await
                .is_err()
        );
        assert_eq!(
            history
                .get_subagent(ROOT, &interrupted.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::FinalizationFailed
        );

        sqlx::query("DROP TRIGGER block_reconciliation_terminal")
            .execute(&controls)
            .await
            .unwrap();
        assert!(matches!(
            history.register_subagent(continuation.clone()).await,
            Err(HistoryError::SubagentContinuationInProgress { subagent_id })
                if subagent_id == interrupted.id.as_str()
        ));
        let reconciled = history
            .reconcile_unowned_subagent(ROOT, &interrupted.id, &requester)
            .await
            .unwrap()
            .expect("retained row still exists");
        assert_eq!(
            reconciled.status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Failed)
        );
        let followed_up = history.register_subagent(continuation).await.unwrap();
        assert!(followed_up.created);
        assert_eq!(followed_up.record.child_session_id, source.child_session_id);
        assert_eq!(
            followed_up.record.continuation_of,
            Some(interrupted.id.clone())
        );

        let repeated = history
            .reconcile_unowned_subagent(ROOT, &interrupted.id, &requester)
            .await
            .unwrap()
            .expect("terminal row still exists");
        assert_eq!(repeated.id, interrupted.id);
        assert_eq!(
            repeated.status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Failed)
        );
        assert_eq!(
            history
                .load_entries(&source.child_session_id)
                .await
                .unwrap()
                .iter()
                .filter(|entry| { matches!(entry, super::HistoryEntry::TurnInterrupted { .. }) })
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn continuation_targets_must_be_finished_and_belong_to_the_parent() {
        let history = History::in_memory().await.unwrap();
        history
            .register_session(
                ROOT,
                &WorkspaceKey::new(Path::new("/tmp/continuation-tests")),
            )
            .await
            .unwrap();
        let source_id = subagent_id(30);
        let source = history
            .register_subagent(SubagentRegistration {
                id: source_id.clone(),
                child_session_id: "continuation-source-child".to_string(),
                continuation_of: None,
                occurrence: append_delegate_occurrence(&history, ROOT, "source-call").await,
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "initial task".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .unwrap()
            .record;
        let unfinished = history
            .register_subagent(SubagentRegistration {
                id: subagent_id(31),
                child_session_id: source.child_session_id.clone(),
                continuation_of: Some(source_id.clone()),
                occurrence: append_delegate_occurrence(&history, ROOT, "unfinished-call").await,
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
                agent: source.agent.clone(),
                model: source.model.clone(),
                mode: SubagentMode::Spawn,
                prompt: "follow up too early".to_string(),
                title: source.title.clone(),
                started_at: SystemTime::now(),
            })
            .await;
        assert!(matches!(
            unfinished,
            Err(HistoryError::SubagentContinuationNotFinished { subagent_id })
                if subagent_id == source_id.as_str()
        ));

        let source = finish_completed_child(&history, &source).await;
        history
            .register_session(
                "other-root",
                &WorkspaceKey::new(Path::new("/tmp/continuation-tests")),
            )
            .await
            .unwrap();
        let cross_root = history
            .register_subagent(SubagentRegistration {
                id: subagent_id(32),
                child_session_id: source.child_session_id,
                continuation_of: Some(source_id.clone()),
                occurrence: append_delegate_occurrence(&history, "other-root", "foreign-call")
                    .await,
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
                agent: source.agent,
                model: source.model,
                mode: SubagentMode::Spawn,
                prompt: "follow up from another root".to_string(),
                title: source.title,
                started_at: SystemTime::now(),
            })
            .await;
        assert!(matches!(
            cross_root,
            Err(HistoryError::SubagentContinuationUnavailable { subagent_id })
                if subagent_id == source_id.as_str()
        ));
    }

    async fn pending_notice(
        history: &History,
        root: &str,
        id: &SubagentId,
    ) -> PendingCompletionNotice {
        let page = history
            .list_pending_completion_notices_page(root, None, None, MAX_COMPLETION_NOTICE_PAGE_SIZE)
            .await
            .unwrap();
        page.entries
            .into_iter()
            .find(|entry| entry.subagent_id.as_ref() == Some(id))
            .expect("child has a pending notice")
            .notice
            .unwrap()
    }

    fn notice_message(notice: &PendingCompletionNotice) -> Message {
        notice.message()
    }

    fn matching_notices(entries: &[super::HistoryEntry], expected: &Message) -> usize {
        entries
            .iter()
            .filter(|entry| matches!(entry, super::HistoryEntry::Message(message) if message == expected))
            .count()
    }

    fn escaped_title_bytes(title: &str) -> usize {
        title
            .chars()
            .map(|character| character.len_utf8() + usize::from(matches!(character, '"' | '\\')))
            .sum()
    }

    async fn stored_notified_at(path: &str, id: &SubagentId) -> SystemTime {
        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        let milliseconds: i64 =
            sqlx::query_scalar("SELECT notified_at FROM subagents WHERE id = ?")
                .bind(id.as_str())
                .fetch_one(&raw_pool)
                .await
                .unwrap();
        drop(raw_pool);
        SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(milliseconds).unwrap())
    }

    async fn stored_runtime_key(path: &str, id: &SubagentId) -> Option<String> {
        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        let runtime_key: Option<String> =
            sqlx::query_scalar("SELECT runtime_key FROM subagents WHERE id = ?")
                .bind(id.as_str())
                .fetch_one(&raw_pool)
                .await
                .unwrap();
        drop(raw_pool);
        runtime_key
    }

    #[tokio::test]
    async fn aborted_delivery_rolls_back_then_reopen_and_replay_deliver_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = std::sync::Arc::new(History::connect(path).await.unwrap());
        let id = create_detached_children(&history, ROOT, 1, "child title")
            .await
            .remove(0);
        let notice = pending_notice(&history, ROOT, &id).await;
        let notice_id = notice.notice_id.clone();
        let message = notice_message(&notice);
        let (entered, _release) = history
            .store
            .pause_next_completion_notice_before_commit_for_test();
        let in_flight_history = std::sync::Arc::clone(&history);
        let in_flight_notice_id = notice_id.clone();
        let in_flight_message = message.clone();
        let in_flight = tokio::spawn(async move {
            in_flight_history
                .insert_completion_notice(ROOT, &in_flight_notice_id, in_flight_message)
                .await
        });
        entered.await.unwrap();
        assert_eq!(
            matching_notices(&history.load_entries(ROOT).await.unwrap(), &message),
            0
        );
        in_flight.abort();
        assert!(in_flight.await.unwrap_err().is_cancelled());

        let still_pending = history
            .list_pending_completion_notices_page(ROOT, None, None, 1)
            .await
            .unwrap();
        assert_eq!(still_pending.entries.len(), 1);
        drop(history);

        let reopened = History::connect(path).await.unwrap();
        let reopened_page = reopened
            .list_pending_completion_notices_page(ROOT, None, None, 1)
            .await
            .unwrap();
        assert_eq!(reopened_page.entries.len(), 1);
        assert_eq!(
            reopened
                .insert_completion_notice(ROOT, &notice_id, message.clone())
                .await
                .unwrap(),
            DeliveryOutcome::Delivered
        );
        assert_eq!(
            reopened
                .insert_completion_notice(ROOT, &notice_id, message.clone())
                .await
                .unwrap(),
            DeliveryOutcome::AlreadyDelivered
        );
        assert_eq!(
            matching_notices(&reopened.load_entries(ROOT).await.unwrap(), &message),
            1
        );
        assert!(
            reopened
                .list_pending_completion_notices_page(ROOT, None, None, 1)
                .await
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[tokio::test]
    async fn lost_commit_acknowledgement_is_confirmed_after_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let records = register_children_with_modes(
            &history,
            ROOT,
            &[SubagentMode::Detached, SubagentMode::Spawn],
        )
        .await;
        let mut delivered = Vec::with_capacity(records.len());
        for record in &records {
            finish_completed_child(&history, record).await;
            let notice = pending_notice(&history, ROOT, &record.id).await;
            let message = notice_message(&notice);
            history
                .store
                .lose_next_completion_notice_commit_reply_for_test();

            assert_eq!(
                history
                    .insert_completion_notice(ROOT, &notice.notice_id, message.clone())
                    .await
                    .unwrap(),
                DeliveryOutcome::AlreadyDelivered
            );
            let delivered_record = history
                .get_subagent(ROOT, &record.id)
                .await
                .unwrap()
                .unwrap();
            let delivered_notice = delivered_record.notice.clone();
            let stored_delivery_time = stored_notified_at(path, &record.id).await;
            assert_eq!(
                delivered_notice,
                NoticeState::Delivered {
                    kind: notice.kind,
                    notice_id: notice.notice_id.clone(),
                    notified_at: stored_delivery_time,
                }
            );
            delivered.push((record.id.clone(), notice, message, delivered_notice));
        }
        drop(history);

        let reopened = History::connect(path).await.unwrap();
        for (id, notice, message, delivered_notice) in delivered {
            let delivered_after_reopen = reopened.get_subagent(ROOT, &id).await.unwrap().unwrap();
            assert_eq!(delivered_after_reopen.notice, delivered_notice);
            assert_eq!(
                delivered_after_reopen.notice,
                NoticeState::Delivered {
                    kind: notice.kind,
                    notice_id: notice.notice_id.clone(),
                    notified_at: stored_notified_at(path, &id).await,
                }
            );
            assert_eq!(
                reopened
                    .insert_completion_notice(ROOT, &notice.notice_id, message.clone())
                    .await
                    .unwrap(),
                DeliveryOutcome::AlreadyDelivered
            );
            assert_eq!(
                matching_notices(&reopened.load_entries(ROOT).await.unwrap(), &message),
                1
            );
        }
    }

    #[tokio::test]
    async fn notice_state_decodes_modes_and_survives_delivery_reopen_and_replay() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let records = register_children_with_modes(
            &history,
            ROOT,
            &[
                SubagentMode::Await,
                SubagentMode::Spawn,
                SubagentMode::Detached,
            ],
        )
        .await;
        assert_eq!(records[0].notice, NoticeState::Ineligible);
        let spawn_id = records[1].id.clone();
        let spawn_notice_id = NoticeId::for_subagent(&spawn_id);
        assert_eq!(
            records[1].notice,
            NoticeState::Pending {
                kind: CompletionNoticeKind::Spawn,
                notice_id: spawn_notice_id.clone(),
            }
        );
        let detached_id = records[2].id.clone();
        let detached_notice_id = NoticeId::for_subagent(&detached_id);
        assert_eq!(
            records[2].notice,
            NoticeState::Pending {
                kind: CompletionNoticeKind::Detached,
                notice_id: detached_notice_id.clone(),
            }
        );
        for record in &records {
            let stored = history
                .get_subagent(ROOT, &record.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.notice, record.notice);
        }

        let awaited_id = NoticeId::for_subagent(&records[0].id);
        let terminal_await = finish_completed_child(&history, &records[0]).await;
        assert_eq!(terminal_await.notice, NoticeState::Ineligible);
        let forged_await_notice = PendingCompletionNotice {
            kind: CompletionNoticeKind::Detached,
            notice_id: awaited_id.clone(),
            subagent_id: records[0].id.clone(),
            ordinal: records[0].ordinal,
            title: records[0].title.clone(),
            status: SubagentTerminalStatus::Completed,
        };
        let forged_await_message = forged_await_notice.message();
        assert!(matches!(
            history
                .insert_completion_notice(ROOT, &awaited_id, forged_await_message.clone())
                .await,
            Err(HistoryError::UnknownCompletionNotice { .. })
        ));
        assert_eq!(
            matching_notices(
                &history.load_entries(ROOT).await.unwrap(),
                &forged_await_message
            ),
            0
        );
        assert!(
            history
                .list_pending_completion_notices_page(
                    ROOT,
                    None,
                    None,
                    MAX_COMPLETION_NOTICE_PAGE_SIZE
                )
                .await
                .unwrap()
                .entries
                .iter()
                .all(|entry| entry.subagent_id.as_ref() != Some(&records[0].id))
        );

        let spawned = finish_completed_child(&history, &records[1]).await;
        assert_eq!(
            spawned.notice,
            NoticeState::Pending {
                kind: CompletionNoticeKind::Spawn,
                notice_id: spawn_notice_id.clone(),
            }
        );
        let detached = finish_completed_child(&history, &records[2]).await;
        assert_eq!(
            detached.notice,
            NoticeState::Pending {
                kind: CompletionNoticeKind::Detached,
                notice_id: detached_notice_id.clone(),
            }
        );
        let spawn_notice = pending_notice(&history, ROOT, &spawn_id).await;
        let detached_notice = pending_notice(&history, ROOT, &detached_id).await;
        assert_eq!(spawn_notice.kind, CompletionNoticeKind::Spawn);
        assert_eq!(spawn_notice.ordinal, 2);
        assert_eq!(detached_notice.kind, CompletionNoticeKind::Detached);
        let spawn_message = notice_message(&spawn_notice);
        let detached_message = notice_message(&detached_notice);
        assert_eq!(
            detached_message.content,
            format!(
                "Detached subagent {detached_id} (\"mode child 3\") finished with status completed. Use subagent_result to read its report."
            )
        );
        assert_eq!(
            spawn_message.content,
            format!(
                "Spawned subagent {spawn_id} (#{}) (\"mode child 2\") finished with status completed. Retrieve its stored report with subagent_result using the explicit id above; it remains available after the original operation ends.",
                spawn_notice.ordinal
            )
        );
        assert!(!spawn_message.content.contains("changed_files"));
        assert!(spawn_message.content.len() <= MAX_NOTICE_BYTES);
        assert_eq!(
            history
                .insert_completion_notice(ROOT, &spawn_notice.notice_id, spawn_message.clone())
                .await
                .unwrap(),
            DeliveryOutcome::Delivered
        );
        assert_eq!(
            history
                .insert_completion_notice(
                    ROOT,
                    &detached_notice.notice_id,
                    detached_message.clone()
                )
                .await
                .unwrap(),
            DeliveryOutcome::Delivered
        );
        let delivered_spawn = history
            .get_subagent(ROOT, &spawn_id)
            .await
            .unwrap()
            .unwrap();
        let delivered_spawn_notice = delivered_spawn.notice.clone();
        let stored_spawn_delivery_time = stored_notified_at(path, &spawn_id).await;
        assert_eq!(
            delivered_spawn_notice,
            NoticeState::Delivered {
                kind: CompletionNoticeKind::Spawn,
                notice_id: spawn_notice.notice_id.clone(),
                notified_at: stored_spawn_delivery_time,
            }
        );
        let delivered = history
            .get_subagent(ROOT, &detached_id)
            .await
            .unwrap()
            .unwrap();
        let delivered_notice = delivered.notice.clone();
        let stored_delivery_time = stored_notified_at(path, &detached_id).await;
        assert_eq!(
            delivered_notice,
            NoticeState::Delivered {
                kind: CompletionNoticeKind::Detached,
                notice_id: detached_notice.notice_id.clone(),
                notified_at: stored_delivery_time,
            }
        );
        drop(history);

        let reopened = History::connect(path).await.unwrap();
        assert_eq!(
            reopened
                .get_subagent(ROOT, &records[0].id)
                .await
                .unwrap()
                .unwrap()
                .notice,
            NoticeState::Ineligible
        );
        let reopened_spawn = reopened
            .get_subagent(ROOT, &spawn_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reopened_spawn.notice, delivered_spawn_notice);
        assert_eq!(
            reopened_spawn.notice,
            NoticeState::Delivered {
                kind: CompletionNoticeKind::Spawn,
                notice_id: spawn_notice.notice_id.clone(),
                notified_at: stored_notified_at(path, &spawn_id).await,
            }
        );
        let reopened_delivered = reopened
            .get_subagent(ROOT, &detached_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reopened_delivered.notice, delivered_notice);
        assert_eq!(
            reopened_delivered.notice,
            NoticeState::Delivered {
                kind: CompletionNoticeKind::Detached,
                notice_id: detached_notice.notice_id.clone(),
                notified_at: stored_notified_at(path, &detached_id).await,
            }
        );
        assert_eq!(
            reopened
                .insert_completion_notice(ROOT, &spawn_notice.notice_id, spawn_message.clone())
                .await
                .unwrap(),
            DeliveryOutcome::AlreadyDelivered
        );
        assert_eq!(
            reopened
                .insert_completion_notice(
                    ROOT,
                    &detached_notice.notice_id,
                    detached_message.clone()
                )
                .await
                .unwrap(),
            DeliveryOutcome::AlreadyDelivered
        );
        let history_entries = reopened.load_entries(ROOT).await.unwrap();
        assert_eq!(matching_notices(&history_entries, &spawn_message), 1);
        assert_eq!(matching_notices(&history_entries, &detached_message), 1);
    }

    #[tokio::test]
    async fn spawned_notice_with_worst_case_escaped_title_stays_deliverable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let history = History::connect(&path).await.unwrap();
        let title = "\\\"".repeat(100);
        let records =
            register_children_with_modes_and_titles(&history, ROOT, &[SubagentMode::Spawn], |_| {
                title.clone()
            })
            .await;
        let child = &records[0];
        let raw_pool = sqlx::SqlitePool::connect(path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET ordinal = ? WHERE id = ?")
            .bind(i64::from(u16::MAX))
            .bind(child.id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);
        let ended_at = child.started_at + Duration::from_secs(10);
        assert_eq!(
            history
                .finish_subagent(
                    ROOT,
                    &child.id,
                    SubagentTerminalUpdate {
                        status: SubagentTerminalStatus::BudgetExhausted,
                        outcome: serde_json::json!({
                            "status": "budget_exhausted",
                            "summary": "PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED"
                        }),
                        input_tokens: Some(3),
                        output_tokens: Some(5),
                        ended_at,
                        retired_at: ended_at,
                    },
                )
                .await
                .unwrap(),
            SubagentTerminalWrite::Applied
        );

        let notice = pending_notice(&history, ROOT, &child.id).await;
        assert_eq!(notice.kind, CompletionNoticeKind::Spawn);
        assert_eq!(notice.ordinal, u16::MAX);
        assert_eq!(notice.status, SubagentTerminalStatus::BudgetExhausted);
        assert!(notice.title.ends_with('…'));
        assert!(escaped_title_bytes(&notice.title) <= MAX_NOTICE_TITLE_BYTES);
        let message = notice.message();
        assert!(message.content.len() <= MAX_NOTICE_BYTES);
        assert!(message.content.contains(child.id.as_str()));
        assert!(message.content.contains("(#65535)"));
        assert!(
            message
                .content
                .contains("subagent_result using the explicit id above")
        );
        assert!(
            message
                .content
                .contains("available after the original operation ends")
        );
        assert!(
            !message
                .content
                .contains("PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED")
        );
        assert_eq!(
            history
                .insert_completion_notice(ROOT, &notice.notice_id, message)
                .await
                .unwrap(),
            DeliveryOutcome::Delivered
        );
    }

    #[tokio::test]
    async fn detached_notice_keeps_its_preexisting_escaped_title_payload() {
        let history = History::in_memory().await.unwrap();
        let raw_title = "\"\\".repeat(100);
        let id = create_detached_children(&history, ROOT, 1, &raw_title)
            .await
            .remove(0);
        let notice = pending_notice(&history, ROOT, &id).await;
        // The detached bound remains 160 raw bytes before quote escaping.
        let expected_title = format!("{}\"…", "\"\\".repeat(78));
        assert_eq!(notice.title, expected_title);
        let escaped_title = expected_title.replace('\\', "\\\\").replace('"', "\\\"");
        let message = notice.message();
        assert_eq!(
            message.content,
            format!(
                "Detached subagent {id} (\"{escaped_title}\") finished with status completed. Use subagent_result to read its report."
            )
        );
        assert!(message.content.len() <= MAX_NOTICE_BYTES);
        assert_eq!(
            history
                .insert_completion_notice(ROOT, &notice.notice_id, message)
                .await
                .unwrap(),
            DeliveryOutcome::Delivered
        );
    }

    #[tokio::test]
    async fn migration_backfills_spawn_notice_ids_for_all_existing_statuses() {
        let directory = tempfile::tempdir().unwrap();
        let old_migrations = directory.path().join("migrations");
        std::fs::create_dir(&old_migrations).unwrap();
        for name in [
            "00000000000001_initial.sql",
            "00000000000002_permission_grants.sql",
            "00000000000003_context_checkpoints.sql",
            "00000000000004_message_timestamps.sql",
            "00000000000005_subagents.sql",
            "00000000000006_completion_notices.sql",
            "00000000000007_subagent_runtime_key.sql",
        ] {
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("migrations")
                    .join(name),
                old_migrations.join(name),
            )
            .unwrap();
        }

        let database = directory.path().join("history.db");
        let path = database.to_str().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&database)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate::Migrator::new(old_migrations.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions (session_id, workspace) VALUES (?, ?)")
            .bind(ROOT)
            .bind("/tmp/notice-migration")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, tool_calls_json)
             VALUES (?, 'assistant', 'legacy delegation', '[]')",
        )
        .bind(ROOT)
        .execute(&pool)
        .await
        .unwrap();

        let child_ids = [
            subagent_id(1),
            subagent_id(2),
            subagent_id(3),
            subagent_id(4),
        ];
        let fixture_rows = [
            (SubagentMode::Spawn, "running", None, None, None),
            (
                SubagentMode::Spawn,
                "completed",
                Some(r#"{"status":"completed","summary":"done"}"#),
                Some(2_000_i64),
                None,
            ),
            (
                SubagentMode::Spawn,
                "cancelled",
                Some(r#"{"status":"cancelled","reason":"fixture"}"#),
                Some(2_000_i64),
                None,
            ),
            (
                SubagentMode::Detached,
                "completed",
                Some(r#"{"status":"completed","summary":"detached"}"#),
                Some(2_000_i64),
                Some(NoticeId::for_subagent(&child_ids[3])),
            ),
        ];
        let expected_kinds = [
            CompletionNoticeKind::Spawn,
            CompletionNoticeKind::Spawn,
            CompletionNoticeKind::Spawn,
            CompletionNoticeKind::Detached,
        ];
        for (index, (mode, status, outcome, ended_at, notice_id)) in
            fixture_rows.into_iter().enumerate()
        {
            let id = &child_ids[index];
            sqlx::query(
                "INSERT INTO subagents (
                     id, parent_session_id, child_session_id, ordinal, issuing_message_id,
                     delegate_call_id, operation_id, agent, model, mode, prompt, title, status,
                     outcome, started_at, ended_at, retired_at, notice_id
                 ) VALUES (?, ?, ?, ?, 1, ?, ?, 'build', 'test-model', ?, 'legacy prompt',
                           ?, ?, ?, 1000, ?, ?, ?)",
            )
            .bind(id.as_str())
            .bind(ROOT)
            .bind(format!("legacy-child-{}", index + 1))
            .bind(i64::try_from(index + 1).unwrap())
            .bind(format!("legacy-call-{}", index + 1))
            .bind((mode == SubagentMode::Spawn).then_some("old-operation"))
            .bind(match mode {
                SubagentMode::Await => "await",
                SubagentMode::Spawn => "spawn",
                SubagentMode::Detached => "detached",
            })
            .bind(format!("legacy title {}", index + 1))
            .bind(status)
            .bind(outcome)
            .bind(ended_at)
            .bind(ended_at)
            .bind(notice_id.as_ref().map(NoticeId::as_str))
            .execute(&pool)
            .await
            .unwrap();
        }
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7]);
        let runtime_keys: Vec<Option<String>> =
            sqlx::query_scalar("SELECT runtime_key FROM subagents ORDER BY ordinal")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(runtime_keys, vec![None; child_ids.len()]);
        pool.close().await;

        let history = History::connect(path).await.unwrap();
        for (index, id) in child_ids.iter().enumerate() {
            let restored = history.get_subagent(ROOT, id).await.unwrap().unwrap();
            let expected_kind = expected_kinds[index];
            assert_eq!(
                restored.notice,
                NoticeState::Pending {
                    kind: expected_kind,
                    notice_id: NoticeId::for_subagent(id),
                }
            );
            assert_eq!(stored_runtime_key(path, id).await, runtime_keys[index]);
        }
        assert!(matches!(
            history
                .get_subagent(ROOT, &child_ids[0])
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Running
        ));
        assert!(matches!(
            history
                .get_subagent(ROOT, &child_ids[1])
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed)
        ));
        assert!(matches!(
            history
                .get_subagent(ROOT, &child_ids[2])
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Cancelled)
        ));

        let page = history
            .list_pending_completion_notices_page(ROOT, None, None, MAX_COMPLETION_NOTICE_PAGE_SIZE)
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 3);
        let notices: Vec<_> = page
            .entries
            .into_iter()
            .map(|entry| entry.notice.unwrap())
            .collect();
        assert_eq!(notices[0].kind, CompletionNoticeKind::Spawn);
        assert_eq!(notices[1].kind, CompletionNoticeKind::Spawn);
        assert_eq!(notices[2].kind, CompletionNoticeKind::Detached);
        let deliveries: Vec<_> = notices
            .into_iter()
            .map(|notice| {
                let message = notice.message();
                if notice.kind == CompletionNoticeKind::Spawn {
                    assert!(message.content.contains("using the explicit id above"));
                    assert!(message.content.contains(notice.subagent_id.as_str()));
                }
                (notice, message)
            })
            .collect();
        for (notice, message) in &deliveries {
            assert_eq!(
                history
                    .insert_completion_notice(ROOT, &notice.notice_id, message.clone())
                    .await
                    .unwrap(),
                DeliveryOutcome::Delivered
            );
        }
        drop(history);

        let reopened = History::connect(path).await.unwrap();
        for (notice, message) in deliveries {
            let restored = reopened
                .get_subagent(ROOT, &notice.subagent_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                restored.notice,
                NoticeState::Delivered {
                    kind: notice.kind,
                    notice_id: notice.notice_id.clone(),
                    notified_at: stored_notified_at(path, &notice.subagent_id).await,
                }
            );
            assert_eq!(
                reopened
                    .insert_completion_notice(ROOT, &notice.notice_id, message.clone())
                    .await
                    .unwrap(),
                DeliveryOutcome::AlreadyDelivered
            );
            assert_eq!(
                matching_notices(&reopened.load_entries(ROOT).await.unwrap(), &message),
                1
            );
        }
    }

    #[tokio::test]
    async fn corrupt_notice_columns_preserve_page_slots_and_reject_invalid_delivery_times() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let records = register_children_with_modes(
            &history,
            ROOT,
            &[
                SubagentMode::Detached,
                SubagentMode::Detached,
                SubagentMode::Detached,
                SubagentMode::Detached,
                SubagentMode::Await,
                SubagentMode::Spawn,
                SubagentMode::Detached,
                SubagentMode::Detached,
                SubagentMode::Detached,
                SubagentMode::Await,
                SubagentMode::Spawn,
                SubagentMode::Spawn,
                SubagentMode::Spawn,
            ],
        )
        .await;
        for record in &records {
            if record.id != records[7].id {
                finish_completed_child(&history, record).await;
            }
        }

        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        sqlx::query("UPDATE subagents SET notice_id = NULL WHERE id = ?")
            .bind(records[1].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = ? WHERE id = ?")
            .bind(NoticeId::for_subagent(&subagent_id(200)).as_str())
            .bind(records[2].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = 'not-a-notice' WHERE id = ?")
            .bind(records[3].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = ? WHERE id = ?")
            .bind(NoticeId::for_subagent(&records[4].id).as_str())
            .bind(records[4].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = ? WHERE id = ?")
            .bind(NoticeId::for_subagent(&subagent_id(201)).as_str())
            .bind(records[11].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = NULL WHERE id = ?")
            .bind(records[12].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = NULL WHERE id = ?")
            .bind(records[10].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        let nonterminal_started_at: i64 =
            sqlx::query_scalar("SELECT started_at FROM subagents WHERE id = ?")
                .bind(records[7].id.as_str())
                .fetch_one(&raw_pool)
                .await
                .unwrap();
        sqlx::query("UPDATE subagents SET notified_at = ? WHERE id = ?")
            .bind(nonterminal_started_at)
            .bind(records[7].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        let terminal_ended_at: i64 =
            sqlx::query_scalar("SELECT ended_at FROM subagents WHERE id = ?")
                .bind(records[8].id.as_str())
                .fetch_one(&raw_pool)
                .await
                .unwrap();
        sqlx::query("UPDATE subagents SET notified_at = ? WHERE id = ?")
            .bind(terminal_ended_at - 1)
            .bind(records[8].id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        for record in &records[9..11] {
            let started_at: i64 =
                sqlx::query_scalar("SELECT started_at FROM subagents WHERE id = ?")
                    .bind(record.id.as_str())
                    .fetch_one(&raw_pool)
                    .await
                    .unwrap();
            sqlx::query("UPDATE subagents SET notified_at = ? WHERE id = ?")
                .bind(started_at)
                .bind(record.id.as_str())
                .execute(&raw_pool)
                .await
                .unwrap();
        }
        drop(raw_pool);

        let page = history
            .list_pending_completion_notices_page(ROOT, None, None, 16)
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 8);
        assert_eq!(page.entries[0].subagent_id, Some(records[0].id.clone()));
        assert!(page.entries[0].notice.is_ok());
        for (entry, record) in page.entries[1..5].iter().zip(&records[1..5]) {
            assert_eq!(entry.subagent_id, Some(record.id.clone()));
            assert!(entry.notice.is_err());
        }
        assert_eq!(page.entries[5].subagent_id, Some(records[5].id.clone()));
        assert!(page.entries[5].notice.is_ok());
        assert_eq!(page.entries[6].subagent_id, Some(records[6].id.clone()));
        assert!(page.entries[6].notice.is_ok());
        assert_eq!(page.entries[7].subagent_id, Some(records[11].id.clone()));
        assert!(page.entries[7].notice.is_err());

        assert_eq!(
            records[5].notice,
            NoticeState::Pending {
                kind: CompletionNoticeKind::Spawn,
                notice_id: NoticeId::for_subagent(&records[5].id),
            }
        );

        for record in records[1..5].iter().chain(&records[7..]) {
            assert!(matches!(
                history.get_subagent(ROOT, &record.id).await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));
        }
    }

    #[tokio::test]
    async fn notice_delivery_timestamp_equal_to_completion_is_valid() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let records = register_children_with_modes(&history, ROOT, &[SubagentMode::Detached]).await;
        let terminal = finish_completed_child(&history, &records[0]).await;
        let ended_at = terminal.ended_at.unwrap();

        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        sqlx::query("UPDATE subagents SET notified_at = ended_at WHERE id = ?")
            .bind(terminal.id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);

        let delivered = history
            .get_subagent(ROOT, &terminal.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            delivered.notice,
            NoticeState::Delivered {
                kind: CompletionNoticeKind::Detached,
                notice_id: NoticeId::for_subagent(&terminal.id),
                notified_at: ended_at,
            }
        );
    }

    #[tokio::test]
    async fn simultaneous_delivery_callers_insert_one_message() {
        let history = std::sync::Arc::new(History::in_memory().await.unwrap());
        let id = create_detached_children(&history, ROOT, 1, "parallel title")
            .await
            .remove(0);
        let notice = pending_notice(&history, ROOT, &id).await;
        let message = notice_message(&notice);
        let notice_id = notice.notice_id.clone();
        let expected_message = message.clone();
        let first_history = std::sync::Arc::clone(&history);
        let second_history = std::sync::Arc::clone(&history);
        let first_id = notice_id.clone();
        let second_id = notice_id.clone();
        let first_message = message.clone();
        let first = tokio::spawn(async move {
            first_history
                .insert_completion_notice(ROOT, &first_id, first_message)
                .await
        });
        let second = tokio::spawn(async move {
            second_history
                .insert_completion_notice(ROOT, &second_id, message)
                .await
        });
        let outcomes = [
            first.await.unwrap().unwrap(),
            second.await.unwrap().unwrap(),
        ];
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == DeliveryOutcome::Delivered)
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == DeliveryOutcome::AlreadyDelivered)
                .count(),
            1
        );
        assert_eq!(
            matching_notices(
                &history.load_entries(ROOT).await.unwrap(),
                &expected_message
            ),
            1
        );
    }

    #[tokio::test]
    async fn delivery_rejects_wrong_scope_unfinished_children_and_oversized_messages() {
        let history = History::in_memory().await.unwrap();
        let ids = create_detached_children(&history, ROOT, 1, "scope title").await;
        let id = ids[0].clone();
        let notice = pending_notice(&history, ROOT, &id).await;
        history
            .register_session(
                "other-root",
                &WorkspaceKey::new(Path::new("/tmp/notice-other")),
            )
            .await
            .unwrap();
        assert!(matches!(
            history
                .insert_completion_notice("other-root", &notice.notice_id, notice.message())
                .await,
            Err(HistoryError::CompletionNoticeParentMismatch { .. })
        ));
        let child = history.get_subagent(ROOT, &id).await.unwrap().unwrap();
        let other_child_notice = PendingCompletionNotice {
            kind: notice.kind,
            notice_id: NoticeId::for_subagent(&id),
            subagent_id: id.clone(),
            ordinal: child.ordinal,
            title: child.title,
            status: SubagentTerminalStatus::Completed,
        };
        assert!(matches!(
            history
                .insert_completion_notice(
                    &child.child_session_id,
                    &notice.notice_id,
                    other_child_notice.message()
                )
                .await,
            Err(HistoryError::CompletionNoticeParentNotRoot { .. })
        ));

        let unknown_id = NoticeId::for_subagent(&subagent_id(8));
        let unknown_notice = PendingCompletionNotice {
            kind: CompletionNoticeKind::Detached,
            notice_id: unknown_id.clone(),
            subagent_id: subagent_id(8),
            ordinal: 8,
            title: "missing".to_string(),
            status: SubagentTerminalStatus::Completed,
        };
        assert!(matches!(
            history
                .insert_completion_notice(ROOT, &unknown_id, unknown_notice.message())
                .await,
            Err(HistoryError::UnknownCompletionNotice { .. })
        ));

        let running_id = subagent_id(2);
        let issuing_message_id = history
            .append_message_identified(
                ROOT,
                message(
                    Role::Assistant,
                    "another delegation",
                    vec![ToolCall {
                        id: ToolCallId::from("delegate-running"),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                ),
            )
            .await
            .unwrap();
        history
            .register_subagent(SubagentRegistration {
                id: running_id.clone(),
                child_session_id: "notice-root-running-child".to_string(),
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: ROOT.to_string(),
                    issuing_message_id,
                    call_id: ToolCallId::from("delegate-running"),
                },
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Detached,
                prompt: "running child".to_string(),
                title: "running".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .unwrap();
        let forged = PendingCompletionNotice {
            kind: CompletionNoticeKind::Detached,
            notice_id: NoticeId::for_subagent(&running_id),
            subagent_id: running_id,
            ordinal: 2,
            title: "running".to_string(),
            status: SubagentTerminalStatus::Completed,
        };
        assert!(matches!(
            history
                .insert_completion_notice(ROOT, &forged.notice_id, forged.message())
                .await,
            Err(HistoryError::CompletionNoticeNotTerminal { .. })
        ));

        let mut mismatched = notice.message();
        mismatched.content.push_str(" untrusted extra text");
        assert!(matches!(
            history
                .insert_completion_notice(ROOT, &notice.notice_id, mismatched)
                .await,
            Err(HistoryError::InvalidCompletionNotice { .. })
        ));

        let oversized = Message {
            role: Role::System,
            content: "x".repeat(MAX_NOTICE_BYTES + 1),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        };
        assert!(matches!(
            history
                .insert_completion_notice(ROOT, &notice.notice_id, oversized)
                .await,
            Err(HistoryError::CompletionNoticeTooLarge { .. })
        ));
        assert_eq!(
            matching_notices(
                &history.load_entries(ROOT).await.unwrap(),
                &notice.message()
            ),
            0
        );
        assert!(matches!(
            history
                .get_subagent(ROOT, &id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed)
        ));
    }

    #[tokio::test]
    async fn delivery_rejects_a_clock_before_terminal_time_without_inserting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let id = create_detached_children(&history, ROOT, 1, "future terminal")
            .await
            .remove(0);
        let notice = pending_notice(&history, ROOT, &id).await;

        let future_millis = SystemTime::now()
            .checked_add(Duration::from_secs(60))
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        sqlx::query("UPDATE subagents SET ended_at = ?, retired_at = ? WHERE id = ?")
            .bind(future_millis)
            .bind(future_millis)
            .bind(id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);

        assert!(matches!(
            history
                .insert_completion_notice(ROOT, &notice.notice_id, notice.message())
                .await,
            Err(HistoryError::InvalidCompletionNotice { .. })
        ));
        assert_eq!(
            matching_notices(
                &history.load_entries(ROOT).await.unwrap(),
                &notice.message()
            ),
            0
        );
        let record = history.get_subagent(ROOT, &id).await.unwrap().unwrap();
        assert!(record.ended_at.unwrap() > SystemTime::now());
    }

    #[tokio::test]
    async fn pending_pages_keep_corrupt_slots_and_never_copy_the_report() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let title = "\"\\\n😀".repeat(200);
        let ids = create_detached_children(&history, ROOT, 3, &title).await;
        let first = history
            .list_pending_completion_notices_page(ROOT, None, None, 2)
            .await
            .unwrap();
        assert_eq!(first.entries.len(), 2);
        assert!(first.has_more);
        assert!(first.entries[0].notice.is_ok());
        let message = first.entries[0].notice.as_ref().unwrap().message();
        assert_eq!(message.role, Role::System);
        assert!(message.content.len() <= MAX_NOTICE_BYTES);
        assert!(!message.content.contains('\n'));
        assert!(
            !message
                .content
                .contains("PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED")
        );
        assert!(message.content.contains(ids[0].as_str()));
        assert!(message.content.contains("completed"));
        assert!(message.content.contains("subagent_result"));
        let bounded_title = &first.entries[0].notice.as_ref().unwrap().title;
        assert!(bounded_title.len() <= MAX_NOTICE_TITLE_BYTES);

        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        sqlx::query("UPDATE subagents SET outcome = '{bad json' WHERE id = ?")
            .bind(ids[1].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);

        let first = history
            .list_pending_completion_notices_page(ROOT, None, None, 2)
            .await
            .unwrap();
        assert!(first.entries[0].notice.is_ok());
        assert!(first.entries[1].notice.is_err());
        let next = history
            .list_pending_completion_notices_page(
                ROOT,
                Some(first.entries[1].ordinal),
                Some(first.high_water_ordinal),
                2,
            )
            .await
            .unwrap();
        assert_eq!(next.entries.len(), 1);
        assert_eq!(next.entries[0].subagent_id, Some(ids[2].clone()));
        assert!(next.entries[0].notice.is_ok());
        assert!(!next.has_more);
    }

    #[tokio::test]
    async fn malformed_ids_and_ordinals_keep_slots_beside_valid_pages() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let ids = create_detached_children(&history, ROOT, 4, "page title").await;

        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        sqlx::query("UPDATE subagents SET id = 'invalid-id' WHERE id = ?")
            .bind(ids[1].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET ordinal = 70000 WHERE id = ?")
            .bind(ids[3].as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);

        let first = history
            .list_pending_completion_notices_page(ROOT, None, None, 2)
            .await
            .unwrap();
        assert_eq!(first.high_water_ordinal, 70000);
        assert_eq!(first.entries.len(), 2);
        assert_eq!(first.entries[0].subagent_id, Some(ids[0].clone()));
        assert!(first.entries[0].notice.is_ok());
        assert_eq!(first.entries[1].subagent_id, None);
        assert!(first.entries[1].notice.is_err());
        assert!(first.has_more);

        let next = history
            .list_pending_completion_notices_page(
                ROOT,
                Some(first.entries[1].ordinal),
                Some(first.high_water_ordinal),
                2,
            )
            .await
            .unwrap();
        assert_eq!(next.entries.len(), 2);
        assert_eq!(next.entries[0].subagent_id, Some(ids[2].clone()));
        assert!(next.entries[0].notice.is_ok());
        assert_eq!(next.entries[1].subagent_id, Some(ids[3].clone()));
        assert_eq!(next.entries[1].ordinal, 70000);
        assert!(next.entries[1].notice.is_err());
        assert!(!next.has_more);
    }

    #[tokio::test]
    async fn migration_six_backfills_stable_notice_ids_for_existing_detached_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let path = path.to_str().unwrap();
        let history = History::connect(path).await.unwrap();
        let id = create_detached_children(&history, ROOT, 1, "migrated title")
            .await
            .remove(0);

        let raw_pool = sqlx::SqlitePool::connect(path).await.unwrap();
        sqlx::query("DROP INDEX idx_subagents_notice_id")
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("DROP INDEX idx_subagents_pending_notices")
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subagents SET notice_id = NULL WHERE id = ?")
            .bind(id.as_str())
            .execute(&raw_pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 6")
            .execute(&raw_pool)
            .await
            .unwrap();
        drop(raw_pool);
        drop(history);

        let upgraded = History::connect(path).await.unwrap();
        let record = upgraded.get_subagent(ROOT, &id).await.unwrap().unwrap();
        assert_eq!(record.mode, SubagentMode::Detached);
        let pending = pending_notice(&upgraded, ROOT, &id).await;
        assert_eq!(pending.notice_id, NoticeId::for_subagent(&id));
    }

    #[tokio::test]
    async fn history_confirms_registration_and_terminal_commit_acknowledgement_loss() {
        let history = History::in_memory().await.unwrap();
        history
            .register_session(
                ROOT,
                &WorkspaceKey::new(Path::new("/tmp/notice-commit-tests")),
            )
            .await
            .unwrap();
        let issuing_message_id = history
            .append_message_identified(
                ROOT,
                message(
                    Role::Assistant,
                    "delegating",
                    vec![ToolCall {
                        id: ToolCallId::from("commit-call"),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                ),
            )
            .await
            .unwrap();
        let id = subagent_id(7);
        let registration = SubagentRegistration {
            id: id.clone(),
            child_session_id: "commit-child".to_string(),
            continuation_of: None,
            occurrence: ToolCallOccurrence {
                parent_session_id: ROOT.to_string(),
                issuing_message_id,
                call_id: ToolCallId::from("commit-call"),
            },
            operation_id: None,
            runtime_key: crate::identity::RuntimeKey::generate().expect("runtime key generates"),
            agent: "build".to_string(),
            model: "test-model".to_string(),
            mode: SubagentMode::Spawn,
            prompt: "commit test".to_string(),
            title: "commit test".to_string(),
            started_at: SystemTime::now(),
        };
        history.store.lose_next_registration_commit_reply_for_test();
        let registered = history
            .register_subagent(registration.clone())
            .await
            .unwrap();
        assert!(registered.created);
        assert_eq!(registered.record.id, id);
        assert!(
            !history
                .register_subagent(registration)
                .await
                .unwrap()
                .created
        );

        let ended_at = registered.record.started_at + Duration::from_millis(10);
        let update = SubagentTerminalUpdate {
            status: SubagentTerminalStatus::Completed,
            outcome: serde_json::json!({ "status": "completed", "summary": "done" }),
            input_tokens: None,
            output_tokens: None,
            ended_at,
            retired_at: ended_at,
        };
        history.store.lose_next_terminal_commit_reply_for_test();
        assert_eq!(
            history
                .finish_subagent(ROOT, &id, update.clone())
                .await
                .unwrap(),
            SubagentTerminalWrite::AlreadyApplied
        );
        assert_eq!(
            history
                .get_subagent(ROOT, &id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed)
        );
    }

    #[tokio::test]
    async fn concurrent_sibling_finishes_admit_writers_before_reading_rows() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("concurrent-terminal-writes.db");
        let history = std::sync::Arc::new(History::connect(&database).await.unwrap());
        history
            .register_session(
                ROOT,
                &WorkspaceKey::new(Path::new("/tmp/notice-terminal-concurrency")),
            )
            .await
            .unwrap();
        let issuing_message_id = history
            .append_message_identified(
                ROOT,
                message(
                    Role::Assistant,
                    "delegating",
                    (1..=2)
                        .map(|number| ToolCall {
                            id: ToolCallId::from(format!("delegate-{number}")),
                            name: "delegate".to_string(),
                            args: "{}".to_string().into(),
                        })
                        .collect(),
                ),
            )
            .await
            .unwrap();
        let child_ids = [subagent_id(21), subagent_id(22)];
        for (number, id) in child_ids.iter().enumerate() {
            history
                .register_subagent(SubagentRegistration {
                    id: id.clone(),
                    child_session_id: format!("{ROOT}-terminal-child-{number}"),
                    continuation_of: None,
                    occurrence: ToolCallOccurrence {
                        parent_session_id: ROOT.to_string(),
                        issuing_message_id,
                        call_id: ToolCallId::from(format!("delegate-{}", number + 1)),
                    },
                    operation_id: None,
                    runtime_key: crate::identity::RuntimeKey::generate()
                        .expect("runtime key generates"),
                    agent: "build".to_string(),
                    model: "test-model".to_string(),
                    mode: SubagentMode::Spawn,
                    prompt: "finish concurrently".to_string(),
                    title: format!("child {number}"),
                    started_at: SystemTime::UNIX_EPOCH,
                })
                .await
                .unwrap();
        }

        let (first_read, release_first) = history
            .store
            .pause_terminal_after_read_for_test(&child_ids[0]);
        let (second_read, release_second) = history
            .store
            .pause_terminal_after_read_for_test(&child_ids[1]);
        let make_update = || {
            let ended_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
            SubagentTerminalUpdate {
                status: SubagentTerminalStatus::Completed,
                outcome: serde_json::json!({
                    "status": "completed",
                    "summary": "finished",
                    "changed_files": {
                        "tracked": [],
                        "shared": [],
                        "untracked_writes_possible": false,
                        "truncated": false
                    },
                    "verification": [],
                    "unresolved": [],
                    "truncation": {
                        "summary": false,
                        "verification": false,
                        "unresolved": false
                    }
                }),
                input_tokens: None,
                output_tokens: None,
                ended_at,
                retired_at: ended_at,
            }
        };
        let first_history = std::sync::Arc::clone(&history);
        let first_id = child_ids[0].clone();
        let first_finish = tokio::spawn(async move {
            first_history
                .finish_subagent(ROOT, &first_id, make_update())
                .await
        });
        first_read.await.expect("first writer read its child row");

        let second_history = std::sync::Arc::clone(&history);
        let second_id = child_ids[1].clone();
        let second_finish = tokio::spawn(async move {
            second_history
                .finish_subagent(ROOT, &second_id, make_update())
                .await
        });
        let mut second_read = second_read;
        let second_read_before_first_commit =
            tokio::time::timeout(Duration::from_millis(500), &mut second_read)
                .await
                .is_ok_and(|result| result.is_ok());

        release_first
            .send(())
            .expect("first finish is waiting at its read checkpoint");
        release_second
            .send(())
            .expect("second finish will pass its read checkpoint");
        let first_result = first_finish.await.unwrap();
        let second_result = second_finish.await.unwrap();
        assert!(
            first_result.is_ok() && second_result.is_ok(),
            "terminal writers failed after concurrent row reads (second read before first commit: {second_read_before_first_commit}): first={first_result:?}, second={second_result:?}"
        );
        assert_eq!(
            first_result.unwrap(),
            SubagentTerminalWrite::Applied,
            "the first terminal row should commit"
        );
        assert_eq!(
            second_result.unwrap(),
            SubagentTerminalWrite::Applied,
            "the sibling terminal row should commit"
        );
        assert!(
            !second_read_before_first_commit,
            "a second terminal writer must reserve write access before taking its read snapshot"
        );
    }

    #[tokio::test]
    async fn interruption_finalization_waits_for_a_paused_terminal_writer() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("interruption-terminal-writer.db");
        let history = std::sync::Arc::new(History::connect(&database).await.unwrap());
        history
            .register_session(
                ROOT,
                &WorkspaceKey::new(Path::new("/tmp/notice-interruption-terminal")),
            )
            .await
            .unwrap();
        let issuing_message_id = history
            .append_message_identified(
                ROOT,
                message(
                    Role::Assistant,
                    "delegating",
                    vec![ToolCall {
                        id: ToolCallId::from("delegate-1"),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                ),
            )
            .await
            .unwrap();
        let id = subagent_id(23);
        history
            .register_subagent(SubagentRegistration {
                id: id.clone(),
                child_session_id: format!("{ROOT}-interruption-child"),
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: ROOT.to_string(),
                    issuing_message_id,
                    call_id: ToolCallId::from("delegate-1"),
                },
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "finish before interruption".to_string(),
                title: "terminal child".to_string(),
                started_at: SystemTime::UNIX_EPOCH,
            })
            .await
            .unwrap();

        let (read, release) = history.store.pause_terminal_after_read_for_test(&id);
        let terminal_history = std::sync::Arc::clone(&history);
        let terminal_id = id.clone();
        let terminal_finish = tokio::spawn(async move {
            terminal_history
                .finish_subagent(
                    ROOT,
                    &terminal_id,
                    SubagentTerminalUpdate {
                        status: SubagentTerminalStatus::Completed,
                        outcome: serde_json::json!({
                            "status": "completed",
                            "summary": "finished",
                            "changed_files": {
                                "tracked": [],
                                "shared": [],
                                "untracked_writes_possible": false,
                                "truncated": false
                            },
                            "verification": [],
                            "unresolved": [],
                            "truncation": {
                                "summary": false,
                                "verification": false,
                                "unresolved": false
                            }
                        }),
                        input_tokens: None,
                        output_tokens: None,
                        ended_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                        retired_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                    },
                )
                .await
        });
        read.await.expect("terminal transaction read the child row");

        let interruption_history = std::sync::Arc::clone(&history);
        let interruption = tokio::spawn(async move {
            interruption_history
                .finalize_interruption(ROOT, &[], super::InterruptionCause::ProcessEnded)
                .await
        });
        let mut interruption = interruption;
        let early_interruption =
            tokio::time::timeout(Duration::from_millis(500), &mut interruption)
                .await
                .ok();
        let interruption_finished_before_terminal_commit = early_interruption.is_some();
        release
            .send(())
            .expect("terminal transaction is waiting at its read checkpoint");
        let terminal_result = terminal_finish.await.unwrap();
        let interruption_result = match early_interruption {
            Some(result) => result.unwrap(),
            None => interruption.await.unwrap(),
        };
        assert!(
            terminal_result.is_ok() && interruption_result.is_ok(),
            "terminal/interruption writer errors (interruption finished before terminal commit: {interruption_finished_before_terminal_commit}): terminal={terminal_result:?}, interruption={interruption_result:?}"
        );
        assert_eq!(terminal_result.unwrap(), SubagentTerminalWrite::Applied);
        assert!(interruption_result.unwrap().is_empty());
        assert!(
            !interruption_finished_before_terminal_commit,
            "interruption must reserve write access before reading the session state"
        );
        assert_eq!(
            history
                .load_entries(ROOT)
                .await
                .unwrap()
                .iter()
                .filter(|entry| matches!(
                    entry,
                    crate::history::HistoryEntry::TurnInterrupted { .. }
                ))
                .count(),
            1
        );
    }
}
