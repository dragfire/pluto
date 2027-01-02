use async_trait::async_trait;
use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    types::Json,
};

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{
    agent::{AgentCapabilitySnapshot, AgentState, AgentTransition},
    history::{ToolCallOccurrence, unresolved_calls},
    identity::{NoticeId, RuntimeKey, SubagentId},
    providers::{ToolCall, ToolCallId},
    store::{
        Checkpoint, CompactedHistory, CompletionNoticeKind, CompletionNoticePage,
        CompletionNoticePageEntry, DeliveryOutcome, GrantId, HistoryEntry, HistoryError,
        HistoryStore, IdentifiedHistoryEntry, IdentifiedMessage, InterruptionCause,
        MAX_COMPLETION_NOTICE_PAGE_SIZE, MAX_NOTICE_BYTES, MAX_SUBAGENT_OUTCOME_BYTES,
        MAX_SUBAGENT_PAGE_SIZE, Message, MessageId, NoticeState, PendingCompletionNotice, Result,
        Role, SessionSummary, StoredGrant, StoredToolResult, SubagentFinalizationCheckpoint,
        SubagentMode, SubagentOperationScope, SubagentPage, SubagentPageEntry, SubagentRecord,
        SubagentRecordStatus, SubagentRegistration, SubagentRegistrationResult,
        SubagentTerminalStatus, SubagentTerminalUpdate, SubagentTerminalWrite, ToolOutcome,
        WorkspaceKey,
    },
    tools::{ApprovalReason, GrantKey, GrantScope, PermissionRule},
};
use serde_json::Value;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, sqlx::FromRow)]
struct RawSubagent {
    id: String,
    parent_session_id: String,
    child_session_id: String,
    continuation_of_id: Option<String>,
    history_start_message_id: i64,
    ordinal: i64,
    issuing_message_id: i64,
    delegate_call_id: String,
    operation_id: Option<String>,
    agent: String,
    model: String,
    mode: String,
    prompt: String,
    title: String,
    status: String,
    outcome: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    started_at: i64,
    ended_at: Option<i64>,
    retired_at: Option<i64>,
    notice_id: Option<String>,
    notified_at: Option<i64>,
}

#[cfg(test)]
#[derive(Debug)]
struct RegistrationPause {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[derive(Debug)]
struct CompletionNoticePause {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[derive(Debug)]
struct TerminalReadPause {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitReplyLossPoint {
    Registration,
    Terminal,
    CompletionNotice,
}

/// Private on-disk representation. The store owns this wire shape so the
/// provider-neutral history contract is not coupled to SQLite column names or
/// future serde changes in the domain types.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct AgentTransitionDto {
    before: AgentCapabilitySnapshotDto,
    after: AgentCapabilitySnapshotDto,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct AgentCapabilitySnapshotDto {
    agent: String,
    tools: Vec<String>,
}

impl From<&AgentTransition> for AgentTransitionDto {
    fn from(transition: &AgentTransition) -> Self {
        Self {
            before: AgentCapabilitySnapshotDto::from(&transition.before),
            after: AgentCapabilitySnapshotDto::from(&transition.after),
        }
    }
}

impl From<&AgentCapabilitySnapshot> for AgentCapabilitySnapshotDto {
    fn from(snapshot: &AgentCapabilitySnapshot) -> Self {
        Self {
            agent: snapshot.agent.clone(),
            tools: snapshot.tools.clone(),
        }
    }
}

impl AgentTransitionDto {
    fn into_domain(self, session_id: &str) -> Result<AgentTransition> {
        fn snapshot(
            snapshot: AgentCapabilitySnapshotDto,
            session_id: &str,
            side: &str,
        ) -> Result<AgentCapabilitySnapshot> {
            if snapshot.agent.trim().is_empty() {
                return Err(HistoryError::InvalidTransition {
                    session_id: session_id.to_string(),
                    detail: format!("{side} snapshot has an empty agent name"),
                });
            }
            if snapshot
                .tools
                .windows(2)
                .any(|window| window[0] >= window[1])
            {
                return Err(HistoryError::InvalidTransition {
                    session_id: session_id.to_string(),
                    detail: format!("{side} snapshot tools are not sorted and unique"),
                });
            }
            if snapshot.tools.iter().any(|tool| tool.trim().is_empty()) {
                return Err(HistoryError::InvalidTransition {
                    session_id: session_id.to_string(),
                    detail: format!("{side} snapshot contains an empty tool name"),
                });
            }
            Ok(AgentCapabilitySnapshot::new(snapshot.agent, snapshot.tools))
        }

        Ok(AgentTransition::new(
            snapshot(self.before, session_id, "before")?,
            snapshot(self.after, session_id, "after")?,
        ))
    }
}

/// Make the database and its WAL sidecars owner-only.
///
/// Transcripts hold whole files from the workspace, so the store is as
/// sensitive as the source it quotes. The database file itself is already
/// owner-only before SQLite sees it ([`prepare_database_file`]); this is the
/// sweep for the `-wal` and `-shm` sidecars, which only SQLite creates and
/// which it creates with the process umask.
///
/// A failure is logged rather than fatal: a session that cannot start because
/// a chmod failed is worse than one whose file is as private as the directory
/// above it, which `persist::create_private_dir` already restricts.
fn restrict_database_files(path: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if path == ":memory:" {
            return;
        }
        for suffix in ["", "-wal", "-shm"] {
            let sidecar = format!("{path}{suffix}");
            if !std::path::Path::new(&sidecar).exists() {
                continue;
            }
            if let Err(error) = std::fs::set_permissions(
                &sidecar,
                std::fs::Permissions::from_mode(crate::persist::OWNER_ONLY),
            ) {
                tracing::warn!(path = %sidecar, %error, "could not restrict the session database");
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Create the session database owner-only *before* SQLite opens it, and tighten
/// an existing file's mode in the same step.
///
/// SQLite creates a missing database with the process umask — `0644` on an
/// ordinary system — and [`restrict_database_files`] can only tighten it after
/// the pool has connected, switched to WAL, and migrated the schema. That
/// window covers writes into a file that may already hold a real transcript,
/// readable by any local user for the duration. `persist.rs` opens `config.toml`
/// and `credentials.toml` owner-only from the first byte; the session database,
/// the file that quotes workspace source, must not be the exception.
///
/// `OpenOptions::mode` applies only when the file is created, so an existing
/// file is chmodded explicitly. Neither path truncates or writes: SQLite still
/// owns every byte of it.
fn prepare_database_file(path: &str) -> Result<()> {
    if path == ":memory:" {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(crate::persist::OWNER_ONLY)
            .open(path)
            .map_err(sqlx::Error::from)?;
        file.set_permissions(std::fs::Permissions::from_mode(crate::persist::OWNER_ONLY))
            .map_err(sqlx::Error::from)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct SqliteStore {
    pool: SqlitePool,
    #[cfg(test)]
    registration_pause: std::sync::Mutex<Option<RegistrationPause>>,
    #[cfg(test)]
    completion_notice_pause: std::sync::Mutex<Option<CompletionNoticePause>>,
    #[cfg(test)]
    terminal_read_pauses: std::sync::Mutex<Vec<(SubagentId, TerminalReadPause)>>,
    #[cfg(test)]
    commit_reply_loss: std::sync::Mutex<Option<CommitReplyLossPoint>>,
}

impl SqliteStore {
    pub(crate) async fn connect(path: &str) -> Result<Self> {
        // Before the pool opens the file, not after the migrations: see
        // `prepare_database_file`.
        prepare_database_file(path)?;

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);

        // SQLite in-memory databases are scoped to one connection. A pool
        // with multiple connections would create a separate empty database
        // for each connection, making the schema appear to disappear.
        let max_connections = if path == ":memory:" { 1 } else { 10 };
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await?;

        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&pool)
            .await?;

        Self::reject_legacy_database(&pool).await?;
        MIGRATOR.run(&pool).await?;
        restrict_database_files(path);

        Ok(Self {
            pool,
            #[cfg(test)]
            registration_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            completion_notice_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            terminal_read_pauses: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            commit_reply_loss: std::sync::Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn pause_next_registration_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_sender, entered_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        *self
            .registration_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RegistrationPause {
            entered: entered_sender,
            release: release_receiver,
        });
        (entered_receiver, release_sender)
    }

    #[cfg(test)]
    pub(crate) fn pause_next_completion_notice_before_commit_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_sender, entered_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        *self
            .completion_notice_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CompletionNoticePause {
            entered: entered_sender,
            release: release_receiver,
        });
        (entered_receiver, release_sender)
    }

    #[cfg(test)]
    pub(crate) fn pause_terminal_after_read_for_test(
        &self,
        id: &SubagentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_sender, entered_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        self.terminal_read_pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                id.clone(),
                TerminalReadPause {
                    entered: entered_sender,
                    release: release_receiver,
                },
            ));
        (entered_receiver, release_sender)
    }

    #[cfg(test)]
    fn take_terminal_read_pause_for_test(&self, id: &SubagentId) -> Option<TerminalReadPause> {
        let mut pauses = self
            .terminal_read_pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pauses
            .iter()
            .position(|(paused_id, _)| paused_id == id)
            .map(|index| pauses.remove(index).1)
    }

    #[cfg(test)]
    pub(crate) fn lose_next_registration_commit_reply_for_test(&self) {
        self.set_commit_reply_loss_for_test(CommitReplyLossPoint::Registration);
    }

    #[cfg(test)]
    pub(crate) fn lose_next_terminal_commit_reply_for_test(&self) {
        self.set_commit_reply_loss_for_test(CommitReplyLossPoint::Terminal);
    }

    #[cfg(test)]
    pub(crate) fn lose_next_completion_notice_commit_reply_for_test(&self) {
        self.set_commit_reply_loss_for_test(CommitReplyLossPoint::CompletionNotice);
    }

    #[cfg(test)]
    fn set_commit_reply_loss_for_test(&self, point: CommitReplyLossPoint) {
        *self
            .commit_reply_loss
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(point);
    }

    #[cfg(test)]
    fn take_commit_reply_loss(&self, point: CommitReplyLossPoint) -> bool {
        let mut pending = self
            .commit_reply_loss
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *pending == Some(point) {
            *pending = None;
            true
        } else {
            false
        }
    }

    async fn get_completion_notice_delivery(
        &self,
        parent_session_id: &str,
        notice_id: &NoticeId,
    ) -> Result<Option<SubagentRecord>> {
        let mut connection = self.pool.acquire().await?;
        let notice = fetch_subagent_by_notice_id(&mut connection, notice_id).await?;
        match notice {
            Some(record) if record.parent_session_id == parent_session_id => Ok(Some(record)),
            Some(_) => Err(HistoryError::CompletionNoticeParentMismatch {
                notice_id: notice_id.as_str().to_string(),
            }),
            None => Ok(None),
        }
    }

    async fn reject_legacy_database(pool: &SqlitePool) -> Result<()> {
        let sqlx_migrations_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                  WHERE type = 'table' AND name = '_sqlx_migrations'
             )",
        )
        .fetch_one(pool)
        .await?;
        if sqlx_migrations_exists {
            return Ok(());
        }

        let legacy_table_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                  WHERE type = 'table'
                    AND name IN ('schema_meta', 'messages', 'agent_states', 'sessions')
             )",
        )
        .fetch_one(pool)
        .await?;
        if legacy_table_exists {
            return Err(HistoryError::LegacySchema);
        }

        Ok(())
    }
}

/// One `messages` row as SQLite hands it over, id included.
type RawEntry = (
    i64,
    Role,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// The column list every entry query selects, in the order [`RawEntry`]
/// destructures.
///
/// The macro expands to a literal for `concat!`; keeping this column list in
/// one place prevents the decoder order from drifting across queries.
macro_rules! entry_columns {
    () => {
        "id, role, content, tool_call_id, tool_calls_json, reasoning, tool_status, \
         entry_kind, interruption_cause, agent_transition_json, covers_through_id"
    };
}

fn decode_entry(session_id: &str, raw: RawEntry) -> Result<(MessageId, HistoryEntry)> {
    let (
        id,
        role,
        content,
        tool_call_id,
        tool_calls_json,
        reasoning,
        tool_status,
        entry_kind,
        interruption_cause,
        agent_transition_json,
        covers_through_id,
    ) = raw;
    let id = MessageId::from(id);
    let cause = || {
        interruption_cause
            .as_deref()
            .and_then(InterruptionCause::from_db_str)
            .ok_or_else(|| HistoryError::InvalidEntry {
                session_id: session_id.to_string(),
                detail: format!("unknown interruption cause {interruption_cause:?}"),
            })
    };
    if entry_kind == "turn_interrupted" {
        return Ok((id, HistoryEntry::TurnInterrupted { cause: cause()? }));
    }
    if entry_kind == "attachment" {
        let call_id = tool_call_id.ok_or_else(|| HistoryError::InvalidEntry {
            session_id: session_id.to_string(),
            detail: "attachment entry has no tool_call_id".to_string(),
        })?;
        return Ok((
            id,
            HistoryEntry::Attachment {
                tool_call_id: ToolCallId::new(call_id),
                content,
            },
        ));
    }
    if entry_kind == "tool_cancelled" {
        let call_id = tool_call_id.ok_or_else(|| HistoryError::InvalidEntry {
            session_id: session_id.to_string(),
            detail: "cancelled tool entry has no tool_call_id".to_string(),
        })?;
        return Ok((
            id,
            HistoryEntry::ToolCancelled {
                tool_call_id: ToolCallId::new(call_id),
                cause: cause()?,
            },
        ));
    }
    if entry_kind == "agent_transition" {
        let json = agent_transition_json.ok_or_else(|| HistoryError::InvalidTransition {
            session_id: session_id.to_string(),
            detail: "transition entry has no JSON payload".to_string(),
        })?;
        let dto: AgentTransitionDto =
            serde_json::from_str(&json).map_err(|source| HistoryError::InvalidTransition {
                session_id: session_id.to_string(),
                detail: source.to_string(),
            })?;
        return dto
            .into_domain(session_id)
            .map(|transition| (id, HistoryEntry::AgentTransition { transition }));
    }
    if entry_kind == "summary" {
        // A summary without its coverage is unusable, not merely incomplete:
        // nothing says which rows it stands in for, so it can neither be
        // applied nor safely ignored. Typed error rather than a silent skip.
        let covers = covers_through_id.ok_or_else(|| HistoryError::InvalidEntry {
            session_id: session_id.to_string(),
            detail: "summary entry has no covers_through_id".to_string(),
        })?;
        return Ok((
            id,
            HistoryEntry::Summary {
                covers_through_id: MessageId::from(covers),
                content,
            },
        ));
    }
    if entry_kind != "message" {
        return Err(HistoryError::InvalidEntry {
            session_id: session_id.to_string(),
            detail: format!("unknown entry kind {entry_kind:?}"),
        });
    }
    let tool_calls = tool_calls_json
        .map(|json| {
            serde_json::from_str(&json).map_err(|source| HistoryError::InvalidMessage {
                session_id: session_id.to_string(),
                source,
            })
        })
        .transpose()?
        .unwrap_or_default();
    let tool_status = tool_status
        .map(|status| match status.as_str() {
            "ok" => Ok(ToolOutcome::Ok),
            "err" => Ok(ToolOutcome::Err),
            "cancelled" => Ok(ToolOutcome::Cancelled),
            other => Err(HistoryError::InvalidEntry {
                session_id: session_id.to_string(),
                detail: format!("unknown tool status {other:?}"),
            }),
        })
        .transpose()?;
    Ok((
        id,
        HistoryEntry::Message(Message {
            role,
            content,
            tool_call_id,
            tool_calls,
            reasoning,
            tool_status,
        }),
    ))
}

async fn append_message_identified_to(
    connection: &mut sqlx::SqliteConnection,
    session_id: &str,
    message: &Message,
) -> Result<MessageId> {
    let tool_calls_json = if message.tool_calls.is_empty() {
        None
    } else {
        Some(
            serde_json::to_string(&message.tool_calls).map_err(|source| {
                HistoryError::Serialization {
                    kind: "tool calls",
                    source,
                }
            })?,
        )
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO messages
         (role, session_id, tool_call_id, content, tool_calls_json, reasoning, tool_status,
          created_at_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(&message.role)
    .bind(session_id)
    .bind(&message.tool_call_id)
    .bind(&message.content)
    .bind(tool_calls_json)
    .bind(&message.reasoning)
    .bind(message.tool_status.map(|status| match status {
        ToolOutcome::Ok => "ok",
        ToolOutcome::Err => "err",
        ToolOutcome::Cancelled => "cancelled",
    }))
    .bind(now_unix_millis())
    .fetch_one(&mut *connection)
    .await?;
    Ok(MessageId::from(id))
}

macro_rules! subagent_columns {
    () => {
        "id, parent_session_id, child_session_id, continuation_of_id, \
         history_start_message_id, ordinal, issuing_message_id, \
         delegate_call_id, operation_id, agent, model, mode, prompt, title, status, outcome, \
         input_tokens, output_tokens, started_at, ended_at, retired_at, notice_id, notified_at"
    };
}

fn invalid_subagent(id: &str, detail: impl Into<String>) -> HistoryError {
    HistoryError::InvalidSubagentRecord {
        subagent_id: id.to_string(),
        detail: detail.into(),
    }
}

fn mode_as_db_str(mode: SubagentMode) -> &'static str {
    match mode {
        SubagentMode::Await => "await",
        SubagentMode::Spawn => "spawn",
        SubagentMode::Detached => "detached",
    }
}

fn mode_from_db_str(id: &str, mode: &str) -> Result<SubagentMode> {
    match mode {
        "await" => Ok(SubagentMode::Await),
        "spawn" => Ok(SubagentMode::Spawn),
        "detached" => Ok(SubagentMode::Detached),
        other => Err(invalid_subagent(id, format!("unknown mode {other:?}"))),
    }
}

fn terminal_status_as_db_str(status: SubagentTerminalStatus) -> &'static str {
    match status {
        SubagentTerminalStatus::Completed => "completed",
        SubagentTerminalStatus::Cancelled => "cancelled",
        SubagentTerminalStatus::Killed => "killed",
        SubagentTerminalStatus::Failed => "failed",
        SubagentTerminalStatus::BudgetExhausted => "budget_exhausted",
    }
}

fn record_status_from_db_str(id: &str, status: &str) -> Result<SubagentRecordStatus> {
    match status {
        "running" => Ok(SubagentRecordStatus::Running),
        "cancelling" => Ok(SubagentRecordStatus::Cancelling),
        "finalization_failed" => Ok(SubagentRecordStatus::FinalizationFailed),
        "completed" => Ok(SubagentRecordStatus::Terminal(
            SubagentTerminalStatus::Completed,
        )),
        "cancelled" => Ok(SubagentRecordStatus::Terminal(
            SubagentTerminalStatus::Cancelled,
        )),
        "killed" => Ok(SubagentRecordStatus::Terminal(
            SubagentTerminalStatus::Killed,
        )),
        "failed" => Ok(SubagentRecordStatus::Terminal(
            SubagentTerminalStatus::Failed,
        )),
        "budget_exhausted" => Ok(SubagentRecordStatus::Terminal(
            SubagentTerminalStatus::BudgetExhausted,
        )),
        other => Err(invalid_subagent(id, format!("unknown status {other:?}"))),
    }
}

fn unix_millis(time: SystemTime, id: &str, field: &str) -> Result<i64> {
    let duration = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid_subagent(id, format!("{field} predates the Unix epoch")))?;
    i64::try_from(duration.as_millis())
        .map_err(|_| invalid_subagent(id, format!("{field} exceeds SQLite's integer range")))
}

fn from_unix_millis(value: i64, id: &str, field: &str) -> Result<SystemTime> {
    let millis =
        u64::try_from(value).map_err(|_| invalid_subagent(id, format!("{field} is negative")))?;
    UNIX_EPOCH
        .checked_add(Duration::from_millis(millis))
        .ok_or_else(|| invalid_subagent(id, format!("{field} exceeds the system time range")))
}

fn optional_from_unix_millis(
    value: Option<i64>,
    id: &str,
    field: &str,
) -> Result<Option<SystemTime>> {
    value
        .map(|value| from_unix_millis(value, id, field))
        .transpose()
}

fn decode_completion_notice(
    id: &SubagentId,
    id_text: &str,
    notice_id: Option<NoticeId>,
    notified_at: Option<SystemTime>,
    is_terminal: bool,
    ended_at: Option<SystemTime>,
    kind: CompletionNoticeKind,
) -> Result<NoticeState> {
    let expected_notice_id = NoticeId::for_subagent(id);
    let Some(notice_id) = notice_id.filter(|notice_id| notice_id == &expected_notice_id) else {
        let detail = match kind {
            CompletionNoticeKind::Detached => {
                "detached record has a mismatched completion notice id"
            }
            CompletionNoticeKind::Spawn => "spawned record has a mismatched completion notice id",
        };
        return Err(invalid_subagent(id_text, detail));
    };
    if !is_terminal && notified_at.is_some() {
        let detail = match kind {
            CompletionNoticeKind::Detached => {
                "nonterminal detached record is already marked notified"
            }
            CompletionNoticeKind::Spawn => "nonterminal spawned record is already marked notified",
        };
        return Err(invalid_subagent(id_text, detail));
    }
    if notified_at.is_some_and(|notified| ended_at.is_some_and(|ended| notified < ended)) {
        return Err(invalid_subagent(
            id_text,
            "completion notice predates terminal completion",
        ));
    }
    Ok(match notified_at {
        Some(notified_at) => NoticeState::Delivered {
            kind,
            notice_id,
            notified_at,
        },
        None => NoticeState::Pending { kind, notice_id },
    })
}

fn decode_subagent(raw: RawSubagent) -> Result<SubagentRecord> {
    let id_text = raw.id;
    let id = SubagentId::try_from(id_text.clone())
        .map_err(|_| invalid_subagent("<invalid>", "id is not canonical"))?;
    let ordinal = u16::try_from(raw.ordinal)
        .map_err(|_| invalid_subagent(&id_text, "ordinal is outside the supported range"))?;
    if ordinal == 0 {
        return Err(invalid_subagent(&id_text, "ordinal must be positive"));
    }
    let continuation_of = raw
        .continuation_of_id
        .as_deref()
        .map(|continuation_id| {
            SubagentId::try_from(continuation_id.to_string())
                .map_err(|_| invalid_subagent(&id_text, "continuation id is not canonical"))
        })
        .transpose()?;
    if continuation_of.as_ref() == Some(&id) {
        return Err(invalid_subagent(&id_text, "run cannot continue itself"));
    }
    if raw.history_start_message_id < 0 {
        return Err(invalid_subagent(
            &id_text,
            "history start message id is negative",
        ));
    }
    let history_start_message_id = MessageId::from(raw.history_start_message_id);
    let mode = mode_from_db_str(&id_text, &raw.mode)?;
    let status = record_status_from_db_str(&id_text, &raw.status)?;
    let outcome = raw
        .outcome
        .as_deref()
        .map(|json| decode_subagent_outcome(&id_text, &raw.status, json))
        .transpose()?;
    let input_tokens = raw
        .input_tokens
        .map(|value| {
            u64::try_from(value)
                .map_err(|_| invalid_subagent(&id_text, "input token count is negative"))
        })
        .transpose()?;
    let output_tokens = raw
        .output_tokens
        .map(|value| {
            u64::try_from(value)
                .map_err(|_| invalid_subagent(&id_text, "output token count is negative"))
        })
        .transpose()?;
    let started_at = from_unix_millis(raw.started_at, &id_text, "started_at")?;
    let ended_at = optional_from_unix_millis(raw.ended_at, &id_text, "ended_at")?;
    let retired_at = optional_from_unix_millis(raw.retired_at, &id_text, "retired_at")?;
    let notice_id = raw
        .notice_id
        .as_deref()
        .map(|notice_id| {
            NoticeId::try_from(notice_id)
                .map_err(|_| invalid_subagent(&id_text, "completion notice id is not canonical"))
        })
        .transpose()?;
    let notified_at = optional_from_unix_millis(raw.notified_at, &id_text, "notified_at")?;
    let is_terminal = matches!(status, SubagentRecordStatus::Terminal(_));
    if is_terminal {
        let (Some(ended_at_value), Some(retired_at_value)) = (ended_at, retired_at) else {
            return Err(invalid_subagent(
                &id_text,
                "terminal row is missing its outcome or lifecycle timestamps",
            ));
        };
        if outcome.is_none() {
            return Err(invalid_subagent(
                &id_text,
                "terminal row is missing its outcome or lifecycle timestamps",
            ));
        }
        if ended_at_value < started_at || retired_at_value < ended_at_value {
            return Err(invalid_subagent(
                &id_text,
                "terminal lifecycle timestamps are out of order",
            ));
        }
    } else if outcome.is_some()
        || input_tokens.is_some()
        || output_tokens.is_some()
        || ended_at.is_some()
        || retired_at.is_some()
    {
        return Err(invalid_subagent(
            &id_text,
            "nonterminal row contains terminal outcome data",
        ));
    }
    let notice = match mode {
        SubagentMode::Detached => decode_completion_notice(
            &id,
            &id_text,
            notice_id,
            notified_at,
            is_terminal,
            ended_at,
            CompletionNoticeKind::Detached,
        )?,
        SubagentMode::Spawn => decode_completion_notice(
            &id,
            &id_text,
            notice_id,
            notified_at,
            is_terminal,
            ended_at,
            CompletionNoticeKind::Spawn,
        )?,
        SubagentMode::Await => {
            if notice_id.is_some() || notified_at.is_some() {
                return Err(invalid_subagent(
                    &id_text,
                    "operation-owned record contains completion notice data",
                ));
            }
            NoticeState::Ineligible
        }
    };

    Ok(SubagentRecord {
        id,
        parent_session_id: raw.parent_session_id.clone(),
        child_session_id: raw.child_session_id,
        continuation_of,
        history_start_message_id,
        ordinal,
        occurrence: ToolCallOccurrence {
            parent_session_id: raw.parent_session_id,
            issuing_message_id: MessageId::from(raw.issuing_message_id),
            call_id: ToolCallId::new(raw.delegate_call_id),
        },
        operation_id: raw.operation_id,
        agent: raw.agent,
        model: raw.model,
        mode,
        notice,
        prompt: raw.prompt,
        title: raw.title,
        status,
        outcome,
        input_tokens,
        output_tokens,
        started_at,
        ended_at,
        retired_at,
    })
}

fn decode_subagent_outcome(id: &str, stored_status: &str, json: &str) -> Result<Value> {
    if json.len() > MAX_SUBAGENT_OUTCOME_BYTES {
        return Err(HistoryError::SubagentOutcomeTooLarge {
            actual_bytes: json.len(),
            max_bytes: MAX_SUBAGENT_OUTCOME_BYTES,
        });
    }
    let outcome: Value = serde_json::from_str(json)
        .map_err(|source| invalid_subagent(id, format!("invalid outcome JSON: {source}")))?;
    let status = outcome
        .as_object()
        .and_then(|object| object.get("status"))
        .and_then(Value::as_str);
    if status != Some(stored_status) {
        return Err(invalid_subagent(
            id,
            format!("outcome status does not match stored status {stored_status:?}"),
        ));
    }
    Ok(outcome)
}

fn encode_subagent_outcome(
    id: &SubagentId,
    status: SubagentTerminalStatus,
    outcome: &Value,
) -> Result<String> {
    let stored_status = terminal_status_as_db_str(status);
    let outcome_status = outcome
        .as_object()
        .and_then(|object| object.get("status"))
        .and_then(Value::as_str);
    if outcome_status != Some(stored_status) {
        return Err(invalid_subagent(
            id.as_str(),
            format!("outcome status must be {stored_status:?}"),
        ));
    }
    let encoded = serde_json::to_string(outcome).map_err(|source| HistoryError::Serialization {
        kind: "subagent outcome",
        source,
    })?;
    if encoded.len() > MAX_SUBAGENT_OUTCOME_BYTES {
        return Err(HistoryError::SubagentOutcomeTooLarge {
            actual_bytes: encoded.len(),
            max_bytes: MAX_SUBAGENT_OUTCOME_BYTES,
        });
    }
    Ok(encoded)
}

fn subagent_page_entry(raw: RawSubagent) -> SubagentPageEntry {
    let ordinal = raw.ordinal;
    let id = SubagentId::try_from(raw.id.clone()).ok();
    let Some(id) = id else {
        return SubagentPageEntry::Failure {
            ordinal,
            id: None,
            error: invalid_subagent("<invalid>", "id is not canonical"),
        };
    };
    let ordinal_error = if ordinal == 0 {
        Some("ordinal must be positive")
    } else if u16::try_from(ordinal).is_err() {
        Some("ordinal is outside the supported range")
    } else {
        None
    };
    if let Some(detail) = ordinal_error {
        let error = invalid_subagent(id.as_str(), detail);
        return SubagentPageEntry::Failure {
            ordinal,
            id: Some(id),
            error,
        };
    }
    match decode_subagent(raw) {
        Ok(record) => SubagentPageEntry::Record(Box::new(record)),
        Err(error) => SubagentPageEntry::Failure {
            ordinal,
            id: Some(id),
            error,
        },
    }
}

/// Builds a page from rows fetched with `LIMIT limit + 1`; the extra row only
/// proves a continuation exists and is never emitted.
fn subagent_page(rows: Vec<RawSubagent>, limit: u8, high_water_ordinal: i64) -> SubagentPage {
    let has_more = rows.len() > usize::from(limit);
    let entries = rows
        .into_iter()
        .take(usize::from(limit))
        .map(subagent_page_entry)
        .collect();
    SubagentPage {
        entries,
        high_water_ordinal,
        has_more,
    }
}

fn completion_notice_page_entry(raw: RawSubagent) -> CompletionNoticePageEntry {
    let id_text = raw.id.clone();
    let subagent_id = SubagentId::try_from(id_text.clone()).ok();
    let ordinal = raw.ordinal;
    let notice = match &subagent_id {
        None => Err(invalid_subagent("<invalid>", "id is not canonical")),
        Some(id) => u16::try_from(ordinal)
            .map_err(|_| invalid_subagent(id.as_str(), "ordinal is outside the supported range"))
            .and_then(|parsed| {
                if parsed == 0 {
                    Err(invalid_subagent(id.as_str(), "ordinal must be positive"))
                } else {
                    Ok(parsed)
                }
            })
            .and_then(|_| decode_subagent(raw))
            .and_then(|record| {
                let (kind, notice_id) = match record.notice {
                    NoticeState::Ineligible => {
                        return Err(HistoryError::CompletionNoticeIneligible {
                            notice_id: NoticeId::for_subagent(&record.id).as_str().to_string(),
                        });
                    }
                    NoticeState::Pending { kind, notice_id }
                    | NoticeState::Delivered {
                        kind, notice_id, ..
                    } => (kind, notice_id),
                };
                let SubagentRecordStatus::Terminal(status) = record.status else {
                    return Err(HistoryError::CompletionNoticeNotTerminal {
                        notice_id: notice_id.as_str().to_string(),
                    });
                };
                Ok(PendingCompletionNotice {
                    kind,
                    notice_id,
                    subagent_id: record.id,
                    ordinal: record.ordinal,
                    title: crate::store::bounded_notice_title(kind, &record.title),
                    status,
                })
            }),
    };
    CompletionNoticePageEntry {
        subagent_id,
        ordinal,
        notice,
    }
}

async fn update_subagent_finalization_failed(
    connection: &mut sqlx::SqliteConnection,
    parent_session_id: &str,
    id: &SubagentId,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE subagents SET status = 'finalization_failed'
          WHERE parent_session_id = ? AND id = ?
            AND status IN ('running', 'cancelling')",
    )
    .bind(parent_session_id)
    .bind(id.as_str())
    .execute(&mut *connection)
    .await?;
    Ok(())
}

async fn fetch_subagent_by_id(
    connection: &mut sqlx::SqliteConnection,
    parent_session_id: &str,
    id: &SubagentId,
) -> Result<Option<SubagentRecord>> {
    let raw = sqlx::query_as::<_, RawSubagent>(concat!(
        "SELECT ",
        subagent_columns!(),
        " FROM subagents WHERE parent_session_id = ? AND id = ?"
    ))
    .bind(parent_session_id)
    .bind(id.as_str())
    .fetch_optional(connection)
    .await?;
    raw.map(decode_subagent).transpose()
}

async fn fetch_subagent_by_notice_id(
    connection: &mut sqlx::SqliteConnection,
    notice_id: &NoticeId,
) -> Result<Option<SubagentRecord>> {
    let raw = sqlx::query_as::<_, RawSubagent>(concat!(
        "SELECT ",
        subagent_columns!(),
        " FROM subagents WHERE notice_id = ?"
    ))
    .bind(notice_id.as_str())
    .fetch_optional(connection)
    .await?;
    raw.map(decode_subagent).transpose()
}

async fn validate_completion_notice_root(
    connection: &mut sqlx::SqliteConnection,
    parent_session_id: &str,
) -> Result<()> {
    let session: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT parent_session_id, subagent_id FROM sessions WHERE session_id = ?")
            .bind(parent_session_id)
            .fetch_optional(&mut *connection)
            .await?;
    match session {
        None => Err(HistoryError::UnknownSession {
            session_id: parent_session_id.to_string(),
        }),
        Some((None, None)) => Ok(()),
        Some(_) => Err(HistoryError::CompletionNoticeParentNotRoot {
            session_id: parent_session_id.to_string(),
        }),
    }
}

async fn fetch_subagent_by_occurrence(
    connection: &mut sqlx::SqliteConnection,
    occurrence: &ToolCallOccurrence,
) -> Result<Option<SubagentRecord>> {
    let raw = sqlx::query_as::<_, RawSubagent>(concat!(
        "SELECT ",
        subagent_columns!(),
        " FROM subagents WHERE parent_session_id = ? AND issuing_message_id = ? ",
        "AND delegate_call_id = ?"
    ))
    .bind(&occurrence.parent_session_id)
    .bind(occurrence.issuing_message_id.as_i64())
    .bind(occurrence.call_id.as_str())
    .fetch_optional(connection)
    .await?;
    raw.map(decode_subagent).transpose()
}

async fn validate_subagent_occurrence(
    connection: &mut sqlx::SqliteConnection,
    occurrence: &ToolCallOccurrence,
) -> Result<()> {
    let raw: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT role, entry_kind, tool_calls_json FROM messages
          WHERE session_id = ? AND id = ?",
    )
    .bind(&occurrence.parent_session_id)
    .bind(occurrence.issuing_message_id.as_i64())
    .fetch_optional(&mut *connection)
    .await?;
    let valid = match raw {
        Some((role, entry_kind, Some(json))) if role == "assistant" && entry_kind == "message" => {
            let calls: Vec<ToolCall> =
                serde_json::from_str(&json).map_err(|source| HistoryError::InvalidMessage {
                    session_id: occurrence.parent_session_id.clone(),
                    source,
                })?;
            calls.iter().any(|call| call.id == occurrence.call_id)
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(HistoryError::InvalidSubagentOccurrence {
            parent_session_id: occurrence.parent_session_id.clone(),
            issuing_message_id: occurrence.issuing_message_id.as_i64(),
        })
    }
}

async fn register_subagent_in_transaction(
    connection: &mut sqlx::SqliteConnection,
    registration: &SubagentRegistration,
    #[cfg(test)] registration_pause: Option<RegistrationPause>,
) -> Result<SubagentRegistrationResult> {
    let occurrence = &registration.occurrence;
    validate_subagent_occurrence(connection, occurrence).await?;

    if let Some(record) = fetch_subagent_by_occurrence(connection, occurrence).await? {
        return Ok(SubagentRegistrationResult {
            record,
            created: false,
        });
    }

    let parent: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT workspace FROM sessions
          WHERE session_id = ? AND parent_session_id IS NULL AND subagent_id IS NULL",
    )
    .bind(&occurrence.parent_session_id)
    .fetch_optional(&mut *connection)
    .await?;
    let Some((parent_workspace,)) = parent else {
        return Err(HistoryError::UnknownSession {
            session_id: occurrence.parent_session_id.clone(),
        });
    };

    let id_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM subagents WHERE id = ?)")
        .bind(registration.id.as_str())
        .fetch_one(&mut *connection)
        .await?;
    if id_exists {
        return Err(HistoryError::SubagentIdentityConflict {
            subagent_id: registration.id.as_str().to_string(),
        });
    }

    let (continuation_of, history_start_message_id) = match &registration.continuation_of {
        None => {
            let session_exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE session_id = ?)")
                    .bind(&registration.child_session_id)
                    .fetch_one(&mut *connection)
                    .await?;
            if session_exists {
                return Err(HistoryError::SubagentIdentityConflict {
                    subagent_id: registration.id.as_str().to_string(),
                });
            }
            let high_water: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(id), 0) FROM messages WHERE session_id = ?",
            )
            .bind(&registration.child_session_id)
            .fetch_one(&mut *connection)
            .await?;
            (None, high_water)
        }
        Some(source_id) => {
            let source: Option<(String, String, String)> = sqlx::query_as(
                "SELECT child_session_id, status, agent FROM subagents
                  WHERE id = ? AND parent_session_id = ?",
            )
            .bind(source_id.as_str())
            .bind(&occurrence.parent_session_id)
            .fetch_optional(&mut *connection)
            .await?;
            let Some((source_session, source_status, source_agent)) = source else {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            };
            if source_session != registration.child_session_id || source_agent != registration.agent
            {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            }
            if !matches!(
                source_status.as_str(),
                "completed" | "cancelled" | "killed" | "failed" | "budget_exhausted"
            ) {
                return Err(HistoryError::SubagentContinuationNotFinished {
                    subagent_id: source_id.as_str().to_string(),
                });
            }

            let session_owner: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT parent_session_id, subagent_id FROM sessions WHERE session_id = ?",
            )
            .bind(&registration.child_session_id)
            .fetch_optional(&mut *connection)
            .await?;
            let Some((Some(parent_session_id), Some(session_subagent_id))) = session_owner else {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            };
            if parent_session_id != occurrence.parent_session_id {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            }
            let session_owner_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM subagents
                 WHERE id = ? AND parent_session_id = ? AND child_session_id = ?)",
            )
            .bind(&session_subagent_id)
            .bind(&occurrence.parent_session_id)
            .bind(&registration.child_session_id)
            .fetch_one(&mut *connection)
            .await?;
            if !session_owner_exists {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            }

            let active_run: Option<(String,)> = sqlx::query_as(
                "SELECT id FROM subagents WHERE child_session_id = ?
                   AND status IN ('running', 'cancelling', 'finalization_failed')
                  ORDER BY ordinal DESC LIMIT 1",
            )
            .bind(&registration.child_session_id)
            .fetch_optional(&mut *connection)
            .await?;
            if let Some((subagent_id,)) = active_run {
                return Err(HistoryError::SubagentContinuationInProgress { subagent_id });
            }

            let head: Option<(String, String, String)> = sqlx::query_as(
                "SELECT id, status, agent FROM subagents
                  WHERE child_session_id = ? AND parent_session_id = ?
                  ORDER BY ordinal DESC LIMIT 1",
            )
            .bind(&registration.child_session_id)
            .bind(&occurrence.parent_session_id)
            .fetch_optional(&mut *connection)
            .await?;
            let Some((head_id, head_status, head_agent)) = head else {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            };
            if !matches!(
                head_status.as_str(),
                "completed" | "cancelled" | "killed" | "failed" | "budget_exhausted"
            ) {
                return Err(HistoryError::SubagentContinuationNotFinished {
                    subagent_id: head_id,
                });
            }
            if head_agent != registration.agent {
                return Err(HistoryError::SubagentContinuationUnavailable {
                    subagent_id: source_id.as_str().to_string(),
                });
            }
            let head_id = SubagentId::try_from(head_id)
                .map_err(|_| invalid_subagent(source_id.as_str(), "thread head id is invalid"))?;
            let high_water: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(id), 0) FROM messages WHERE session_id = ?",
            )
            .bind(&registration.child_session_id)
            .fetch_one(&mut *connection)
            .await?;
            (Some(head_id), high_water)
        }
    };

    let next_ordinal: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM subagents WHERE parent_session_id = ?",
    )
    .bind(&occurrence.parent_session_id)
    .fetch_one(&mut *connection)
    .await?;
    let ordinal =
        u16::try_from(next_ordinal).map_err(|_| HistoryError::SubagentOrdinalExhausted {
            parent_session_id: occurrence.parent_session_id.clone(),
        })?;
    let started_at = unix_millis(
        registration.started_at,
        registration.id.as_str(),
        "started_at",
    )?;
    let notice_id = match registration.mode {
        SubagentMode::Await => None,
        SubagentMode::Spawn | SubagentMode::Detached => {
            Some(NoticeId::for_subagent(&registration.id))
        }
    };

    if registration.continuation_of.is_none() {
        sqlx::query(
            "INSERT INTO sessions (session_id, workspace, parent_session_id, subagent_id)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&registration.child_session_id)
        .bind(parent_workspace)
        .bind(&occurrence.parent_session_id)
        .bind(registration.id.as_str())
        .execute(&mut *connection)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(database) if database.is_unique_violation() => {
                HistoryError::SubagentIdentityConflict {
                    subagent_id: registration.id.as_str().to_string(),
                }
            }
            _ => HistoryError::Database(error),
        })?;
    }

    #[cfg(test)]
    if let Some(pause) = registration_pause {
        if pause.entered.send(()).is_err() {
            return Err(invalid_subagent(
                registration.id.as_str(),
                "registration test checkpoint observer dropped",
            ));
        }
        if pause.release.await.is_err() {
            tracing::debug!(
                subagent_id = %registration.id.as_str(),
                "registration checkpoint released without a waiter"
            );
        }
    }

    sqlx::query(
        "INSERT INTO subagents (
             id, parent_session_id, child_session_id, continuation_of_id,
             history_start_message_id, ordinal, issuing_message_id,
             delegate_call_id, operation_id, runtime_key, agent, model, mode, prompt, title,
             status, started_at, notice_id
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?, ?)",
    )
    .bind(registration.id.as_str())
    .bind(&occurrence.parent_session_id)
    .bind(&registration.child_session_id)
    .bind(continuation_of.as_ref().map(SubagentId::as_str))
    .bind(history_start_message_id)
    .bind(i64::from(ordinal))
    .bind(occurrence.issuing_message_id.as_i64())
    .bind(occurrence.call_id.as_str())
    .bind(&registration.operation_id)
    .bind(registration.runtime_key.as_str())
    .bind(&registration.agent)
    .bind(&registration.model)
    .bind(mode_as_db_str(registration.mode))
    .bind(&registration.prompt)
    .bind(&registration.title)
    .bind(started_at)
    .bind(notice_id.as_ref().map(NoticeId::as_str))
    .execute(&mut *connection)
    .await
    .map_err(|error| match &error {
        sqlx::Error::Database(database) if database.is_unique_violation() => {
            HistoryError::SubagentIdentityConflict {
                subagent_id: registration.id.as_str().to_string(),
            }
        }
        _ => HistoryError::Database(error),
    })?;

    let record = fetch_subagent_by_id(connection, &occurrence.parent_session_id, &registration.id)
        .await?
        .ok_or_else(|| {
            invalid_subagent(registration.id.as_str(), "inserted row could not be read")
        })?;
    Ok(SubagentRegistrationResult {
        record,
        created: true,
    })
}

fn same_terminal_write(
    record: &SubagentRecord,
    status: SubagentTerminalStatus,
    outcome: &Value,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    ended_at: SystemTime,
    retired_at: SystemTime,
) -> bool {
    record.status == SubagentRecordStatus::Terminal(status)
        && record.outcome.as_ref() == Some(outcome)
        && record.input_tokens == input_tokens
        && record.output_tokens == output_tokens
        && record.ended_at == Some(ended_at)
        && record.retired_at == Some(retired_at)
}

impl SqliteStore {
    /// Every entry with its id, oldest first.
    async fn load_identified(&self, session_id: &str) -> Result<Vec<(MessageId, HistoryEntry)>> {
        let rows: Vec<RawEntry> = sqlx::query_as(concat!(
            "SELECT ",
            entry_columns!(),
            " FROM messages WHERE session_id = ? ORDER BY id"
        ))
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|raw| decode_entry(session_id, raw))
            .collect()
    }

    /// Atomically reconciles one `finalization_failed` row with its child
    /// interruption. Rows owned by another live runtime in this process are
    /// left untouched so their owner can finish its own terminal write.
    pub(crate) async fn reconcile_finalization_failed_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
        requesting_runtime: &RuntimeKey,
        outcome: &Value,
    ) -> Result<Option<SubagentRecord>> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = fetch_subagent_by_id(&mut transaction, parent_session_id, id).await?
        else {
            transaction.rollback().await?;
            return Ok(None);
        };
        if current.status != SubagentRecordStatus::FinalizationFailed {
            transaction.rollback().await?;
            return Ok(Some(current));
        }
        let owner_key: Option<String> = sqlx::query_scalar(
            "SELECT runtime_key FROM subagents WHERE parent_session_id = ? AND id = ?",
        )
        .bind(parent_session_id)
        .bind(id.as_str())
        .fetch_one(&mut *transaction)
        .await?;
        if let Some(owner_key) = owner_key.as_deref()
            && crate::identity::is_other_live_runtime(owner_key, requesting_runtime)
        {
            transaction.rollback().await?;
            return Ok(Some(current));
        }

        let state_json: Option<String> =
            sqlx::query_scalar("SELECT state_json FROM agent_states WHERE session_id = ?")
                .bind(&current.child_session_id)
                .fetch_optional(&mut *transaction)
                .await?;
        let state = match state_json {
            Some(json) => {
                serde_json::from_str(&json).map_err(|source| HistoryError::InvalidState {
                    session_id: current.child_session_id.clone(),
                    source,
                })?
            }
            None => AgentState::Idle,
        };
        let unresolved = unresolved_calls(&state);
        finalize_interruption_in_transaction(
            &mut transaction,
            &current.child_session_id,
            &unresolved,
            InterruptionCause::AgentFault,
        )
        .await?;

        let outcome_json = encode_subagent_outcome(id, SubagentTerminalStatus::Failed, outcome)?;
        let now = SystemTime::now();
        let ended_millis = unix_millis(now, id.as_str(), "ended_at")?;
        let retired_millis = unix_millis(now, id.as_str(), "retired_at")?;
        sqlx::query(
            "UPDATE subagents
                SET status = ?, outcome = ?, input_tokens = NULL, output_tokens = NULL,
                    ended_at = ?, retired_at = ?
              WHERE parent_session_id = ? AND id = ? AND status = 'finalization_failed'",
        )
        .bind(terminal_status_as_db_str(SubagentTerminalStatus::Failed))
        .bind(&outcome_json)
        .bind(ended_millis)
        .bind(retired_millis)
        .bind(parent_session_id)
        .bind(id.as_str())
        .execute(&mut *transaction)
        .await?;
        let reconciled = fetch_subagent_by_id(&mut transaction, parent_session_id, id)
            .await?
            .ok_or_else(|| {
                invalid_subagent(id.as_str(), "reconciled subagent row could not be read")
            })?;
        transaction.commit().await?;
        Ok(Some(reconciled))
    }
}

async fn finalize_interruption_in_transaction(
    connection: &mut sqlx::SqliteConnection,
    session_id: &str,
    unresolved: &[ToolCallId],
    cause: InterruptionCause,
) -> Result<Vec<ToolCallId>> {
    let already_interrupted: bool = sqlx::query_scalar(
        "SELECT COALESCE((SELECT entry_kind = 'turn_interrupted'
            FROM messages WHERE session_id = ? ORDER BY id DESC LIMIT 1), 0)",
    )
    .bind(session_id)
    .fetch_one(&mut *connection)
    .await?;
    if already_interrupted {
        return Ok(Vec::new());
    }

    // Provider call ids are request-local in practice. A model may reuse
    // `call_1` on a later request, so a session-wide existence check would
    // mistake the earlier result for the current occurrence and leave the
    // later assistant tool call without a reply. Locate the newest
    // assistant message that issued the unresolved calls and only inspect
    // results written after that row.
    let issuing_assistant_id = if unresolved.is_empty() {
        0
    } else {
        let assistant_rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, tool_calls_json
               FROM messages
              WHERE session_id = ? AND role = 'assistant' AND entry_kind = 'message'
                AND tool_calls_json IS NOT NULL
              ORDER BY id DESC",
        )
        .bind(session_id)
        .fetch_all(&mut *connection)
        .await?;
        assistant_rows
            .into_iter()
            .find_map(|(id, tool_calls_json)| {
                let calls = serde_json::from_str::<Vec<ToolCall>>(&tool_calls_json).ok()?;
                calls
                    .iter()
                    .any(|call| unresolved.contains(&call.id))
                    .then_some(id)
            })
            .unwrap_or_else(|| {
                // Zero admits every row, so the search stays session-wide.
                // That is the safe direction of the two: a stale match only
                // suppresses a cancellation record, where too narrow a
                // window writes a second reply for a call that already has
                // one.
                tracing::warn!(
                    session_id,
                    unresolved = unresolved.len(),
                    "no assistant message issues the unresolved tool calls; \
                     falling back to a session-wide result search"
                );
                0
            })
    };

    let cause_text = cause.as_db_str();
    // One reading for the whole interruption, so a fault's cancelled tool
    // rows and its closing marker carry the same time.
    let interrupted_at_ms = now_unix_millis();
    let mut cancelled = Vec::new();
    for id in unresolved {
        let has_result: bool = sqlx::query_scalar(
            "SELECT COUNT(*) > 0 FROM messages
             WHERE session_id = ? AND id > ? AND tool_call_id = ?
               AND (role = 'tool' OR entry_kind = 'tool_cancelled')",
        )
        .bind(session_id)
        .bind(issuing_assistant_id)
        .bind(id.as_str())
        .fetch_one(&mut *connection)
        .await?;
        if !has_result {
            sqlx::query(
                "INSERT INTO messages
                 (session_id, role, content, tool_call_id, entry_kind, interruption_cause,
                  created_at_ms)
                 VALUES (?, 'tool', '', ?, 'tool_cancelled', ?, ?)",
            )
            .bind(session_id)
            .bind(id.as_str())
            .bind(cause_text)
            .bind(interrupted_at_ms)
            .execute(&mut *connection)
            .await?;
            cancelled.push(id.clone());
        }
    }
    sqlx::query(
        "INSERT INTO messages
         (session_id, role, content, entry_kind, interruption_cause, created_at_ms)
         VALUES (?, 'system', '', 'turn_interrupted', ?, ?)",
    )
    .bind(session_id)
    .bind(cause_text)
    .bind(interrupted_at_ms)
    .execute(&mut *connection)
    .await?;
    sqlx::query(
        "INSERT INTO agent_states (session_id, state_json) VALUES (?, ?)
         ON CONFLICT(session_id) DO UPDATE SET state_json = excluded.state_json",
    )
    .bind(session_id)
    .bind(Json(AgentState::Idle))
    .execute(&mut *connection)
    .await?;
    Ok(cancelled)
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn load_identified_entries(
        &self,
        session_id: &str,
    ) -> Result<Vec<IdentifiedHistoryEntry>> {
        Ok(self
            .load_identified(session_id)
            .await?
            .into_iter()
            .map(|(id, entry)| IdentifiedHistoryEntry { id, entry })
            .collect())
    }

    async fn load_entries_span(
        &self,
        session_id: &str,
        after: Option<MessageId>,
        through: MessageId,
    ) -> Result<Vec<IdentifiedHistoryEntry>> {
        let rows: Vec<RawEntry> = sqlx::query_as(concat!(
            "SELECT ",
            entry_columns!(),
            " FROM messages WHERE session_id = ? AND id <= ? AND entry_kind != 'summary'",
            " AND (? IS NULL OR id > ?) ORDER BY id"
        ))
        .bind(session_id)
        .bind(through.as_i64())
        .bind(after.map(MessageId::as_i64))
        .bind(after.map(MessageId::as_i64))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|raw| {
                let (id, entry) = decode_entry(session_id, raw)?;
                Ok(IdentifiedHistoryEntry { id, entry })
            })
            .collect()
    }

    async fn load_compacted(&self, session_id: &str) -> Result<CompactedHistory> {
        // Deterministic even when two summaries share a boundary, which a
        // retried compaction produces: coverage first, then the row's own id.
        // `ORDER BY covers_through_id DESC` alone leaves the choice to SQLite.
        let checkpoint: Option<RawEntry> = sqlx::query_as(concat!(
            "SELECT ",
            entry_columns!(),
            " FROM messages WHERE session_id = ? AND entry_kind = 'summary'
              ORDER BY covers_through_id DESC, id DESC LIMIT 1"
        ))
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;

        let checkpoint = checkpoint
            .map(|raw| decode_entry(session_id, raw))
            .transpose()?
            .map(|(id, entry)| match entry {
                HistoryEntry::Summary {
                    covers_through_id,
                    content,
                } => Ok(Checkpoint {
                    id,
                    covers_through_id,
                    content,
                }),
                HistoryEntry::Message(_)
                | HistoryEntry::ToolCancelled { .. }
                | HistoryEntry::TurnInterrupted { .. }
                | HistoryEntry::AgentTransition { .. }
                | HistoryEntry::Attachment { .. } => Err(HistoryError::InvalidEntry {
                    session_id: session_id.to_string(),
                    detail: "checkpoint query decoded a non-summary entry".to_string(),
                }),
            })
            .transpose()?;

        let Some(checkpoint) = checkpoint else {
            let tail = self.load_identified_entries(session_id).await?;
            let durable_history_bytes = tail
                .iter()
                .map(|identified| crate::context::history_entry_bytes(&identified.entry))
                .sum();
            return Ok(CompactedHistory {
                checkpoint: None,
                pinned: Vec::new(),
                tail,
                covered: Vec::new(),
                durable_history_bytes,
                active_summary_covered_entries: None,
            });
        };

        // Summaries are excluded from both halves: the active one is returned
        // separately, and a superseded one is not conversation. Including them
        // in the tail would put the active checkpoint in its own tail.
        let (covered, tail): (Vec<_>, Vec<_>) = self
            .load_identified_entries(session_id)
            .await?
            .into_iter()
            .filter(|identified| !identified.entry.is_summary())
            .partition(|identified| identified.id <= checkpoint.covers_through_id);

        let active_summary_covered_entries = Some(covered.len() as u64);
        let durable_history_bytes = covered
            .iter()
            .chain(tail.iter())
            .map(|identified| crate::context::history_entry_bytes(&identified.entry))
            .sum();

        let mut covered_prompts = covered
            .iter()
            .filter_map(|identified| match &identified.entry {
                HistoryEntry::Message(message) if message.role == Role::User => {
                    Some(IdentifiedMessage {
                        id: Some(identified.id),
                        message: message.clone(),
                    })
                }
                HistoryEntry::Message(_)
                | HistoryEntry::ToolCancelled { .. }
                | HistoryEntry::TurnInterrupted { .. }
                | HistoryEntry::AgentTransition { .. }
                | HistoryEntry::Summary { .. }
                | HistoryEntry::Attachment { .. } => None,
            });
        let first_prompt = covered_prompts.next();
        let last_prompt = covered_prompts.next_back();
        let mut pinned = match (first_prompt, last_prompt) {
            (Some(first), Some(last)) if first.id != last.id => vec![first, last],
            (Some(only), _) => vec![only],
            (None, _) => Vec::new(),
        };
        if tail.iter().any(|identified| {
            matches!(&identified.entry, HistoryEntry::Message(message) if message.role == Role::User)
        }) {
            pinned.truncate(1);
        }

        Ok(CompactedHistory {
            checkpoint: Some(checkpoint),
            pinned,
            tail,
            covered,
            durable_history_bytes,
            active_summary_covered_entries,
        })
    }

    async fn load_tool_result(
        &self,
        session_id: &str,
        id: MessageId,
    ) -> Result<Option<StoredToolResult>> {
        let row: Option<RawEntry> = sqlx::query_as(concat!(
            "SELECT ",
            entry_columns!(),
            " FROM messages WHERE session_id = ? AND id = ?",
            " AND role = 'tool' AND entry_kind = 'message'"
        ))
        .bind(session_id)
        .bind(id.as_i64())
        .fetch_optional(&self.pool)
        .await?;
        let Some((_, HistoryEntry::Message(message))) =
            row.map(|raw| decode_entry(session_id, raw)).transpose()?
        else {
            return Ok(None);
        };
        let Some(call_id) = message.tool_call_id.as_deref() else {
            return Ok(None);
        };
        let call_rows: Vec<(String,)> = sqlx::query_as(
            "SELECT tool_calls_json
               FROM messages
              WHERE session_id = ? AND id < ? AND role = 'assistant'
                AND entry_kind = 'message' AND tool_calls_json IS NOT NULL
              ORDER BY id DESC",
        )
        .bind(session_id)
        .bind(id.as_i64())
        .fetch_all(&self.pool)
        .await?;
        for (raw_calls,) in call_rows {
            let calls: Vec<ToolCall> = serde_json::from_str(&raw_calls).map_err(|source| {
                HistoryError::InvalidMessage {
                    session_id: session_id.to_string(),
                    source,
                }
            })?;
            if let Some(call) = calls.iter().find(|call| call.id.as_str() == call_id) {
                return Ok(Some(StoredToolResult {
                    message,
                    tool_name: call.name.clone(),
                }));
            }
        }
        Ok(None)
    }

    async fn save_checkpoint(
        &self,
        session_id: &str,
        covers_through_id: MessageId,
        content: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO messages
             (session_id, role, content, entry_kind, covers_through_id, created_at_ms)
             VALUES (?, 'system', ?, 'summary', ?, ?)",
        )
        .bind(session_id)
        .bind(content)
        .bind(covers_through_id.as_i64())
        .bind(now_unix_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn covered_tool_call_ids(
        &self,
        session_id: &str,
        boundary: MessageId,
    ) -> Result<Vec<String>> {
        let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT tool_calls_json, tool_call_id FROM messages
             WHERE session_id = ? AND id <= ? AND entry_kind != 'summary'",
        )
        .bind(session_id)
        .bind(boundary.as_i64())
        .fetch_all(&self.pool)
        .await?;

        let mut ids = Vec::new();
        for (tool_calls_json, tool_call_id) in rows {
            ids.extend(tool_call_id);
            if let Some(json) = tool_calls_json {
                let calls: Vec<ToolCall> =
                    serde_json::from_str(&json).map_err(|source| HistoryError::InvalidMessage {
                        session_id: session_id.to_string(),
                        source,
                    })?;
                ids.extend(calls.into_iter().map(|call| call.id.as_str().to_string()));
            }
        }
        Ok(ids)
    }

    async fn checkpoint_boundary(
        &self,
        session_id: &str,
        keep_recent: usize,
    ) -> Result<Option<MessageId>> {
        let entries: Vec<(MessageId, HistoryEntry)> = self
            .load_identified(session_id)
            .await?
            .into_iter()
            .filter(|(_, entry)| !entry.is_summary())
            .collect();

        // One past the newest entry a boundary may sit at. `keep_recent`
        // entries stay out of every summary so the working set is never
        // described in prose while it is still being worked on.
        let ceiling = entries.len().saturating_sub(keep_recent);

        let mut pending: HashSet<String> = HashSet::new();
        let mut boundary = None;
        for (index, (id, entry)) in entries.iter().enumerate() {
            match entry {
                HistoryEntry::Message(message) => {
                    for call in &message.tool_calls {
                        pending.insert(call.id.as_str().to_string());
                    }
                    if let Some(call_id) = &message.tool_call_id {
                        pending.remove(call_id);
                    }
                }
                HistoryEntry::ToolCancelled { tool_call_id, .. } => {
                    pending.remove(tool_call_id.as_str());
                }
                HistoryEntry::TurnInterrupted { .. }
                | HistoryEntry::AgentTransition { .. }
                | HistoryEntry::Attachment { .. } => {}
                HistoryEntry::Summary { .. } => continue,
            }
            // Recorded only where no call is outstanding, which is what keeps a
            // boundary from splitting a tool-call group and opening the tail
            // with a result whose call is gone. Nor may it part a result from
            // its attachment.
            let attachment_follows = matches!(
                entries.get(index + 1),
                Some((_, HistoryEntry::Attachment { .. }))
            );
            if index < ceiling && pending.is_empty() && !attachment_follows {
                boundary = Some(*id);
            }
        }
        Ok(boundary)
    }

    async fn append_message_identified(&self, session_id: &str, msg: Message) -> Result<MessageId> {
        let mut connection = self.pool.acquire().await?;
        append_message_identified_to(&mut connection, session_id, &msg).await
    }

    async fn save_attached_result(
        &self,
        session_id: &str,
        result: Message,
        tool_call_id: &ToolCallId,
        attachment: &str,
    ) -> Result<()> {
        // Immediate, so no other writer's row can land between the two.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        append_message_identified_to(&mut transaction, session_id, &result).await?;
        sqlx::query(
            "INSERT INTO messages
             (session_id, role, content, tool_call_id, entry_kind, created_at_ms)
             VALUES (?, 'system', ?, ?, 'attachment', ?)",
        )
        .bind(session_id)
        .bind(attachment)
        .bind(tool_call_id.as_str())
        .bind(now_unix_millis())
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn save_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        // One reading for the batch: its rows are written together.
        let created_at_ms = now_unix_millis();
        let mut transaction = self.pool.begin().await?;
        for msg in messages {
            sqlx::query(
                "INSERT INTO messages
                 (role, session_id, tool_call_id, content, tool_calls_json, reasoning, tool_status,
                  created_at_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&msg.role)
            .bind(session_id)
            .bind(&msg.tool_call_id)
            .bind(&msg.content)
            .bind(if msg.tool_calls.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&msg.tool_calls).map_err(|source| {
                    HistoryError::Serialization {
                        kind: "tool calls",
                        source,
                    }
                })?)
            })
            .bind(&msg.reasoning)
            .bind(msg.tool_status.map(|status| match status {
                ToolOutcome::Ok => "ok",
                ToolOutcome::Err => "err",
                ToolOutcome::Cancelled => "cancelled",
            }))
            .bind(created_at_ms)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn save_agent_transition(
        &self,
        session_id: &str,
        transition: AgentTransition,
    ) -> Result<()> {
        let json =
            serde_json::to_string(&AgentTransitionDto::from(&transition)).map_err(|source| {
                HistoryError::Serialization {
                    kind: "agent transition",
                    source,
                }
            })?;
        sqlx::query(
            "INSERT INTO messages
             (session_id, role, content, entry_kind, agent_transition_json, created_at_ms)
             VALUES (?, 'system', '', 'agent_transition', ?, ?)",
        )
        .bind(session_id)
        .bind(json)
        .bind(now_unix_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_state(&self, session_id: &str) -> Result<AgentState> {
        let row_opt: Option<String> =
            sqlx::query_scalar("SELECT state_json FROM agent_states WHERE session_id = ?")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await?;

        row_opt
            .map(|row| {
                serde_json::from_str(&row).map_err(|source| HistoryError::InvalidState {
                    session_id: session_id.to_string(),
                    source,
                })
            })
            .unwrap_or(Ok(AgentState::Idle))
    }

    async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()> {
        sqlx::query(
            "INSERT INTO agent_states (session_id, state_json) VALUES (?, ?) ON
  CONFLICT(session_id) DO UPDATE SET state_json = excluded.state_json",
        )
        .bind(session_id)
        .bind(Json(state))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn finalize_interruption(
        &self,
        session_id: &str,
        unresolved: &[ToolCallId],
        cause: InterruptionCause,
    ) -> Result<Vec<ToolCallId>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let cancelled =
            finalize_interruption_in_transaction(&mut tx, session_id, unresolved, cause).await?;
        tx.commit().await?;
        Ok(cancelled)
    }

    async fn register_session(&self, session_id: &str, workspace: &WorkspaceKey) -> Result<()> {
        // `DO NOTHING`, not `DO UPDATE`: the binding records where the session
        // was born. Resuming it from another directory must be reportable as a
        // mismatch, which it cannot be once the row has been overwritten.
        sqlx::query("INSERT INTO sessions (session_id, workspace) VALUES (?, ?) ON CONFLICT(session_id) DO NOTHING")
            .bind(session_id)
            .bind(workspace.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        // The opening prompt comes from the session's lowest-id user message,
        // which is the request that started it; ordering is by highest id, the
        // most recent activity.
        //
        // The scalar lookup is deliberately nullable: callers may write a
        // transcript before registering its workspace, so the session remains
        // listable without inventing an origin.
        let rows: Vec<(String, i64, Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT m.session_id,
                    COUNT(*),
                    (SELECT content FROM messages
                      WHERE session_id = m.session_id AND role = 'user'
                      ORDER BY id LIMIT 1),
                    (SELECT workspace FROM sessions WHERE session_id = m.session_id),
                    MAX(m.created_at_ms)
               FROM messages m
              LEFT JOIN sessions s ON s.session_id = m.session_id
              WHERE s.parent_session_id IS NULL
              GROUP BY m.session_id
              ORDER BY MAX(m.id) DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(
                |(id, messages, opening_prompt, workspace, last_active_ms)| SessionSummary {
                    id,
                    messages: usize::try_from(messages.max(0)).unwrap_or(usize::MAX),
                    opening_prompt: opening_prompt.unwrap_or_default(),
                    workspace: workspace.map(WorkspaceKey::from),
                    last_active_ms,
                },
            )
            .collect())
    }

    async fn save_grant(&self, workspace: &WorkspaceKey, rule: &PermissionRule) -> Result<GrantId> {
        let GrantScope::Workspace { expires_at } = rule.scope() else {
            return Err(HistoryError::InvalidGrant {
                detail: "a session grant has no expiry and cannot be persisted".to_string(),
            });
        };
        let (key_kind, key_json) = GrantKeyDto::encode(rule.key())?;

        let id: i64 = sqlx::query_scalar(
            "INSERT INTO permission_grants
                 (workspace, tool, reason, key_kind, key_json, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(workspace.as_str())
        .bind(rule.tool())
        .bind(ApprovalReasonDto::encode(rule.reason()))
        .bind(key_kind)
        .bind(key_json)
        .bind(unix_seconds(expires_at))
        .fetch_one(&self.pool)
        .await?;

        Ok(GrantId::new(id))
    }

    async fn load_grants(
        &self,
        workspace: &WorkspaceKey,
        now: SystemTime,
    ) -> Result<Vec<StoredGrant>> {
        let now_seconds = unix_seconds(now);

        // Prune first, so the read below cannot return a row this call is
        // about to delete and the two can never disagree about what is live.
        sqlx::query("DELETE FROM permission_grants WHERE workspace = ? AND expires_at <= ?")
            .bind(workspace.as_str())
            .bind(now_seconds)
            .execute(&self.pool)
            .await?;

        let rows: Vec<(i64, String, String, String, String, i64)> = sqlx::query_as(
            "SELECT id, tool, reason, key_kind, key_json, expires_at
               FROM permission_grants
              WHERE workspace = ?
              ORDER BY id",
        )
        .bind(workspace.as_str())
        .fetch_all(&self.pool)
        .await?;

        let mut grants = Vec::with_capacity(rows.len());
        for (id, tool, reason, key_kind, key_json, expires_at) in rows {
            // A row that will not decode is skipped, not fatal: it is one
            // grant the user has to give again, and failing the load instead
            // would cost them every working grant beside it. Warn rather than
            // discard silently — the row is still there on the next load.
            let decoded = ApprovalReasonDto::decode(&reason).and_then(|reason| {
                if !reason.may_found_rule() {
                    return Err(HistoryError::InvalidGrant {
                        detail: format!(
                            "approval reason {:?} allows no stored grant",
                            ApprovalReasonDto::encode(reason)
                        ),
                    });
                }
                let key = GrantKeyDto::decode(&key_kind, &key_json)?;
                PermissionRule::from_call(
                    tool.clone(),
                    reason,
                    key,
                    GrantScope::Workspace {
                        expires_at: from_unix_seconds(expires_at),
                    },
                )
                .ok_or_else(|| HistoryError::InvalidGrant {
                    detail: "stored grant describes no reusable call".to_string(),
                })
            });

            match decoded {
                Ok(rule) => grants.push(StoredGrant {
                    id: GrantId::new(id),
                    rule,
                }),
                Err(error) => tracing::warn!(
                    grant_id = id,
                    %tool,
                    %error,
                    "skipping an unusable permission grant"
                ),
            }
        }
        Ok(grants)
    }

    async fn revoke_grant(&self, id: GrantId) -> Result<()> {
        sqlx::query("DELETE FROM permission_grants WHERE id = ?")
            .bind(id.get())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn register_subagent(
        &self,
        registration: SubagentRegistration,
    ) -> Result<SubagentRegistrationResult> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        #[cfg(test)]
        let registration_pause = self
            .registration_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let result = register_subagent_in_transaction(
            &mut transaction,
            &registration,
            #[cfg(test)]
            registration_pause,
        )
        .await;
        match result {
            Ok(result) => {
                let created_by_this_transaction = result.created;
                let commit_result = transaction.commit().await;
                #[cfg(test)]
                let commit_result = if commit_result.is_ok()
                    && self.take_commit_reply_loss(CommitReplyLossPoint::Registration)
                {
                    Err(sqlx::Error::Protocol(
                        "test-only lost registration commit acknowledgement".to_string(),
                    ))
                } else {
                    commit_result
                };
                match commit_result {
                    Ok(()) => Ok(result),
                    Err(commit_error) => {
                        match self
                            .get_subagent_by_occurrence(&registration.occurrence)
                            .await
                        {
                            Ok(Some(record)) => {
                                let created = created_by_this_transaction
                                    && record.id == registration.id
                                    && record.child_session_id == registration.child_session_id;
                                tracing::warn!(
                                    subagent_id = %record.id.as_str(),
                                    created,
                                    %commit_error,
                                    "subagent registration commit failed but its occurrence was found"
                                );
                                Ok(SubagentRegistrationResult { record, created })
                            }
                            Ok(None) => Err(HistoryError::Database(commit_error)),
                            Err(reread_error) => {
                                tracing::error!(
                                    subagent_id = %registration.id.as_str(),
                                    %commit_error,
                                    %reread_error,
                                    "subagent registration commit and occurrence confirmation both failed"
                                );
                                Err(HistoryError::Database(commit_error))
                            }
                        }
                    }
                }
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    tracing::warn!(
                        subagent_id = %registration.id.as_str(),
                        %rollback_error,
                        "could not roll back failed subagent registration"
                    );
                }
                Err(error)
            }
        }
    }

    async fn get_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        let mut connection = self.pool.acquire().await?;
        fetch_subagent_by_id(&mut connection, parent_session_id, id).await
    }

    async fn get_subagent_by_occurrence(
        &self,
        occurrence: &ToolCallOccurrence,
    ) -> Result<Option<SubagentRecord>> {
        let mut connection = self.pool.acquire().await?;
        fetch_subagent_by_occurrence(&mut connection, occurrence).await
    }

    async fn list_subagents_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage> {
        if !(1..=MAX_SUBAGENT_PAGE_SIZE).contains(&limit) {
            return Err(HistoryError::InvalidSubagentPageLimit {
                requested: limit,
                max: MAX_SUBAGENT_PAGE_SIZE,
            });
        }

        let high_water_ordinal =
            match high_water_ordinal {
                Some(high_water_ordinal) => high_water_ordinal,
                None => sqlx::query_scalar(
                    "SELECT COALESCE(MAX(ordinal), 0) FROM subagents WHERE parent_session_id = ?",
                )
                .bind(parent_session_id)
                .fetch_one(&self.pool)
                .await?,
            };

        let rows: Vec<RawSubagent> = sqlx::query_as(concat!(
            "SELECT ",
            subagent_columns!(),
            " FROM subagents WHERE parent_session_id = ? AND (? IS NULL OR ordinal > ?) ",
            "AND ordinal <= ? ",
            "ORDER BY ordinal LIMIT ?"
        ))
        .bind(parent_session_id)
        .bind(after_ordinal)
        .bind(after_ordinal)
        .bind(high_water_ordinal)
        .bind(i64::from(limit) + 1)
        .fetch_all(&self.pool)
        .await?;

        Ok(subagent_page(rows, limit, high_water_ordinal))
    }

    async fn list_operation_subagents_page(
        &self,
        scope: SubagentOperationScope<'_>,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage> {
        if !(1..=MAX_SUBAGENT_PAGE_SIZE).contains(&limit) {
            return Err(HistoryError::InvalidSubagentPageLimit {
                requested: limit,
                max: MAX_SUBAGENT_PAGE_SIZE,
            });
        }

        let high_water_ordinal = match high_water_ordinal {
            Some(high_water_ordinal) => high_water_ordinal,
            None => {
                sqlx::query_scalar(concat!(
                    "SELECT COALESCE(MAX(ordinal), 0) FROM subagents ",
                    "WHERE parent_session_id = ? AND operation_id = ? AND runtime_key = ?"
                ))
                .bind(scope.parent_session_id)
                .bind(scope.operation_id)
                .bind(scope.runtime_key.as_str())
                .fetch_one(&self.pool)
                .await?
            }
        };

        let rows: Vec<RawSubagent> = sqlx::query_as(concat!(
            "SELECT ",
            subagent_columns!(),
            " FROM subagents WHERE parent_session_id = ? AND operation_id = ? ",
            "AND runtime_key = ? AND (? IS NULL OR ordinal > ?) AND ordinal <= ? ",
            "ORDER BY ordinal LIMIT ?"
        ))
        .bind(scope.parent_session_id)
        .bind(scope.operation_id)
        .bind(scope.runtime_key.as_str())
        .bind(after_ordinal)
        .bind(after_ordinal)
        .bind(high_water_ordinal)
        .bind(i64::from(limit) + 1)
        .fetch_all(&self.pool)
        .await?;

        Ok(subagent_page(rows, limit, high_water_ordinal))
    }

    async fn mark_subagent_cancelling(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        let mut connection = self.pool.acquire().await?;
        sqlx::query(
            "UPDATE subagents SET status = 'cancelling'
              WHERE parent_session_id = ? AND id = ? AND status = 'running'",
        )
        .bind(parent_session_id)
        .bind(id.as_str())
        .execute(&mut *connection)
        .await?;
        fetch_subagent_by_id(&mut connection, parent_session_id, id).await
    }

    async fn mark_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>> {
        let mut connection = self.pool.acquire().await?;
        update_subagent_finalization_failed(&mut connection, parent_session_id, id).await?;
        fetch_subagent_by_id(&mut connection, parent_session_id, id).await
    }

    async fn checkpoint_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<SubagentFinalizationCheckpoint> {
        let mut connection = self.pool.acquire().await?;
        update_subagent_finalization_failed(&mut connection, parent_session_id, id).await?;
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM subagents WHERE parent_session_id = ? AND id = ?",
        )
        .bind(parent_session_id)
        .bind(id.as_str())
        .fetch_optional(&mut *connection)
        .await?;
        let Some(status) = status else {
            return Ok(SubagentFinalizationCheckpoint::Missing);
        };
        match record_status_from_db_str(id.as_str(), &status)? {
            SubagentRecordStatus::FinalizationFailed => Ok(SubagentFinalizationCheckpoint::Marked),
            SubagentRecordStatus::Terminal(_) => {
                Ok(SubagentFinalizationCheckpoint::AlreadyTerminal)
            }
            SubagentRecordStatus::Running | SubagentRecordStatus::Cancelling => {
                Err(HistoryError::SubagentTerminalCommitUnconfirmed {
                    subagent_id: id.as_str().to_string(),
                })
            }
        }
    }

    async fn finish_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
        update: SubagentTerminalUpdate,
    ) -> Result<SubagentTerminalWrite> {
        let outcome_json = encode_subagent_outcome(id, update.status, &update.outcome)?;
        if update.retired_at < update.ended_at {
            return Err(invalid_subagent(
                id.as_str(),
                "retired_at precedes ended_at",
            ));
        }
        let input_tokens = update
            .input_tokens
            .map(|tokens| {
                i64::try_from(tokens).map_err(|_| {
                    invalid_subagent(
                        id.as_str(),
                        "input token count exceeds SQLite's integer range",
                    )
                })
            })
            .transpose()?;
        let output_tokens = update
            .output_tokens
            .map(|tokens| {
                i64::try_from(tokens).map_err(|_| {
                    invalid_subagent(
                        id.as_str(),
                        "output token count exceeds SQLite's integer range",
                    )
                })
            })
            .transpose()?;
        let ended_millis = unix_millis(update.ended_at, id.as_str(), "ended_at")?;
        let retired_millis = unix_millis(update.retired_at, id.as_str(), "retired_at")?;
        let ended_at = from_unix_millis(ended_millis, id.as_str(), "ended_at")?;
        let retired_at = from_unix_millis(retired_millis, id.as_str(), "retired_at")?;
        if retired_at < ended_at {
            return Err(invalid_subagent(
                id.as_str(),
                "retired_at precedes ended_at",
            ));
        }

        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = fetch_subagent_by_id(&mut transaction, parent_session_id, id).await?
        else {
            transaction.rollback().await?;
            return Ok(SubagentTerminalWrite::NotFound);
        };
        #[cfg(test)]
        if let Some(pause) = self.take_terminal_read_pause_for_test(id) {
            if pause.entered.send(()).is_err() {
                return Err(invalid_subagent(
                    id.as_str(),
                    "terminal test checkpoint observer dropped",
                ));
            }
            if pause.release.await.is_err() {
                tracing::debug!(
                    subagent_id = %id.as_str(),
                    "terminal test checkpoint released without a waiter"
                );
            }
        }
        if let SubagentRecordStatus::Terminal(_) = current.status {
            transaction.rollback().await?;
            return if same_terminal_write(
                &current,
                update.status,
                &update.outcome,
                input_tokens.map(|value| value as u64),
                output_tokens.map(|value| value as u64),
                ended_at,
                retired_at,
            ) {
                Ok(SubagentTerminalWrite::AlreadyApplied)
            } else {
                Ok(SubagentTerminalWrite::AlreadyTerminal(Box::new(current)))
            };
        }
        if update.ended_at < current.started_at {
            transaction.rollback().await?;
            return Err(invalid_subagent(
                id.as_str(),
                "ended_at precedes started_at",
            ));
        }

        let result = sqlx::query(
            "UPDATE subagents
                SET status = ?, outcome = ?, input_tokens = ?, output_tokens = ?,
                    ended_at = ?, retired_at = ?
              WHERE parent_session_id = ? AND id = ?
                AND status IN ('running', 'cancelling', 'finalization_failed')",
        )
        .bind(terminal_status_as_db_str(update.status))
        .bind(&outcome_json)
        .bind(input_tokens)
        .bind(output_tokens)
        .bind(ended_millis)
        .bind(retired_millis)
        .bind(parent_session_id)
        .bind(id.as_str())
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            let latest = fetch_subagent_by_id(&mut transaction, parent_session_id, id).await?;
            transaction.rollback().await?;
            return match latest {
                Some(record) if matches!(record.status, SubagentRecordStatus::Terminal(_)) => {
                    if same_terminal_write(
                        &record,
                        update.status,
                        &update.outcome,
                        input_tokens.map(|value| value as u64),
                        output_tokens.map(|value| value as u64),
                        ended_at,
                        retired_at,
                    ) {
                        Ok(SubagentTerminalWrite::AlreadyApplied)
                    } else {
                        Ok(SubagentTerminalWrite::AlreadyTerminal(Box::new(record)))
                    }
                }
                Some(_) => Err(HistoryError::SubagentTerminalCommitUnconfirmed {
                    subagent_id: id.as_str().to_string(),
                }),
                None => Ok(SubagentTerminalWrite::NotFound),
            };
        }

        let commit_result = transaction.commit().await;
        #[cfg(test)]
        let commit_result = if commit_result.is_ok()
            && self.take_commit_reply_loss(CommitReplyLossPoint::Terminal)
        {
            Err(sqlx::Error::Protocol(
                "test-only lost terminal commit acknowledgement".to_string(),
            ))
        } else {
            commit_result
        };
        match commit_result {
            Ok(()) => Ok(SubagentTerminalWrite::Applied),
            Err(commit_error) => match self.get_subagent(parent_session_id, id).await {
                Ok(Some(record))
                    if same_terminal_write(
                        &record,
                        update.status,
                        &update.outcome,
                        input_tokens.map(|value| value as u64),
                        output_tokens.map(|value| value as u64),
                        ended_at,
                        retired_at,
                    ) =>
                {
                    Ok(SubagentTerminalWrite::AlreadyApplied)
                }
                Ok(Some(record)) if matches!(record.status, SubagentRecordStatus::Terminal(_)) => {
                    Ok(SubagentTerminalWrite::AlreadyTerminal(Box::new(record)))
                }
                Ok(_) => {
                    tracing::error!(
                        subagent_id = %id.as_str(),
                        %commit_error,
                        "terminal subagent commit could not be confirmed after reread"
                    );
                    Err(HistoryError::SubagentTerminalCommitUnconfirmed {
                        subagent_id: id.as_str().to_string(),
                    })
                }
                Err(read_error) => {
                    tracing::error!(
                        subagent_id = %id.as_str(),
                        %commit_error,
                        %read_error,
                        "terminal subagent commit and confirmation reread both failed"
                    );
                    Err(HistoryError::SubagentTerminalCommitUnconfirmed {
                        subagent_id: id.as_str().to_string(),
                    })
                }
            },
        }
    }

    async fn load_reconcilable_subagents(
        &self,
        parent_session_id: &str,
    ) -> Result<Vec<SubagentPageEntry>> {
        let rows: Vec<RawSubagent> = sqlx::query_as(concat!(
            "SELECT ",
            subagent_columns!(),
            " FROM subagents WHERE parent_session_id = ? ",
            "AND status IN ('running', 'cancelling', 'finalization_failed') ORDER BY ordinal"
        ))
        .bind(parent_session_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(subagent_page_entry).collect())
    }

    async fn insert_completion_notice(
        &self,
        parent_session_id: &str,
        notice_id: &NoticeId,
        message: Message,
    ) -> Result<DeliveryOutcome> {
        if message.content.len() > MAX_NOTICE_BYTES {
            return Err(HistoryError::CompletionNoticeTooLarge {
                actual_bytes: message.content.len(),
                max_bytes: MAX_NOTICE_BYTES,
            });
        }

        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        validate_completion_notice_root(&mut transaction, parent_session_id).await?;
        let Some(record) = fetch_subagent_by_notice_id(&mut transaction, notice_id).await? else {
            return Err(HistoryError::UnknownCompletionNotice {
                notice_id: notice_id.as_str().to_string(),
            });
        };
        if record.parent_session_id != parent_session_id {
            return Err(HistoryError::CompletionNoticeParentMismatch {
                notice_id: notice_id.as_str().to_string(),
            });
        }
        let (kind, validated_notice_id, already_delivered) = match &record.notice {
            NoticeState::Ineligible => {
                return Err(HistoryError::CompletionNoticeIneligible {
                    notice_id: notice_id.as_str().to_string(),
                });
            }
            NoticeState::Pending { kind, notice_id } => (kind, notice_id, false),
            NoticeState::Delivered {
                kind, notice_id, ..
            } => (kind, notice_id, true),
        };
        let SubagentRecordStatus::Terminal(status) = record.status else {
            return Err(HistoryError::CompletionNoticeNotTerminal {
                notice_id: validated_notice_id.as_str().to_string(),
            });
        };
        let expected_message = PendingCompletionNotice {
            kind: *kind,
            notice_id: validated_notice_id.clone(),
            subagent_id: record.id.clone(),
            ordinal: record.ordinal,
            title: crate::store::bounded_notice_title(*kind, &record.title),
            status,
        }
        .message();
        if message != expected_message {
            return Err(HistoryError::InvalidCompletionNotice {
                notice_id: validated_notice_id.as_str().to_string(),
                detail:
                    "message must be the bounded id, title, status, and result-retrieval notice"
                        .to_string(),
            });
        }
        if already_delivered {
            transaction.rollback().await?;
            return Ok(DeliveryOutcome::AlreadyDelivered);
        }

        let now = SystemTime::now();
        let notified_at = unix_millis(now, validated_notice_id.as_str(), "notified_at")?;
        let ended_at = record
            .ended_at
            .ok_or_else(|| HistoryError::InvalidCompletionNotice {
                notice_id: validated_notice_id.as_str().to_string(),
                detail: "terminal child is missing its end time".to_string(),
            })?;
        let ended_at = unix_millis(ended_at, validated_notice_id.as_str(), "ended_at")?;
        if notified_at < ended_at {
            return Err(HistoryError::InvalidCompletionNotice {
                notice_id: validated_notice_id.as_str().to_string(),
                detail: "delivery clock is before the child terminal time".to_string(),
            });
        }

        append_message_identified_to(&mut transaction, parent_session_id, &message).await?;
        let update = sqlx::query(
            "UPDATE subagents SET notified_at = ?
              WHERE parent_session_id = ? AND notice_id = ? AND mode IN ('detached', 'spawn')
                AND notified_at IS NULL
                AND status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')",
        )
        .bind(notified_at)
        .bind(parent_session_id)
        .bind(validated_notice_id.as_str())
        .execute(&mut *transaction)
        .await?;
        if update.rows_affected() != 1 {
            return Err(HistoryError::CompletionNoticeDeliveryUnconfirmed {
                notice_id: validated_notice_id.as_str().to_string(),
            });
        }

        #[cfg(test)]
        {
            let pause = self
                .completion_notice_pause
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(pause) = pause {
                if pause.entered.send(()).is_err() {
                    return Err(HistoryError::InvalidCompletionNotice {
                        notice_id: validated_notice_id.as_str().to_string(),
                        detail: "delivery test checkpoint observer dropped".to_string(),
                    });
                }
                if pause.release.await.is_err() {
                    tracing::debug!(
                        notice_id = %validated_notice_id.as_str(),
                        "completion notice checkpoint released without a waiter"
                    );
                }
            }
        }

        let commit_result = transaction.commit().await;
        #[cfg(test)]
        let commit_result = if commit_result.is_ok()
            && self.take_commit_reply_loss(CommitReplyLossPoint::CompletionNotice)
        {
            Err(sqlx::Error::Protocol(
                "test-only lost completion notice commit acknowledgement".to_string(),
            ))
        } else {
            commit_result
        };
        match commit_result {
            Ok(()) => Ok(DeliveryOutcome::Delivered),
            Err(commit_error) => {
                match self
                    .get_completion_notice_delivery(parent_session_id, validated_notice_id)
                    .await
                {
                    Ok(Some(record)) => {
                        let confirmed = match record.notice {
                            NoticeState::Ineligible | NoticeState::Pending { .. } => false,
                            NoticeState::Delivered {
                                kind: delivered_kind,
                                notice_id: delivered_notice_id,
                                ..
                            } => {
                                delivered_kind == *kind
                                    && &delivered_notice_id == validated_notice_id
                            }
                        };
                        if confirmed {
                            Ok(DeliveryOutcome::AlreadyDelivered)
                        } else {
                            tracing::error!(
                                notice_id = %validated_notice_id.as_str(),
                                %commit_error,
                                "completion notice commit could not be confirmed after reread"
                            );
                            Err(HistoryError::Database(commit_error))
                        }
                    }
                    Ok(None) => {
                        tracing::error!(
                            notice_id = %validated_notice_id.as_str(),
                            %commit_error,
                            "completion notice commit could not be confirmed after reread"
                        );
                        Err(HistoryError::Database(commit_error))
                    }
                    Err(read_error) => {
                        tracing::error!(
                            notice_id = %validated_notice_id.as_str(),
                            %commit_error,
                            %read_error,
                            "completion notice commit and confirmation reread both failed"
                        );
                        Err(HistoryError::Database(commit_error))
                    }
                }
            }
        }
    }

    async fn list_pending_completion_notices_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<CompletionNoticePage> {
        if !(1..=MAX_COMPLETION_NOTICE_PAGE_SIZE).contains(&limit) {
            return Err(HistoryError::InvalidCompletionNoticePageLimit {
                requested: limit,
                max: MAX_COMPLETION_NOTICE_PAGE_SIZE,
            });
        }

        let mut connection = self.pool.acquire().await?;
        validate_completion_notice_root(&mut connection, parent_session_id).await?;
        let high_water_ordinal = match high_water_ordinal {
            Some(high_water_ordinal) => high_water_ordinal,
            None => {
                let max_ordinal: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(MAX(ordinal), 0) FROM subagents
                      WHERE parent_session_id = ? AND notified_at IS NULL
                        AND (mode = 'detached' OR notice_id IS NOT NULL)
                        AND status NOT IN ('running', 'cancelling', 'finalization_failed')",
                )
                .bind(parent_session_id)
                .fetch_one(&mut *connection)
                .await?;
                max_ordinal
            }
        };

        let rows: Vec<RawSubagent> = sqlx::query_as(concat!(
            "SELECT ",
            subagent_columns!(),
            " FROM subagents WHERE parent_session_id = ? AND notified_at IS NULL ",
            "AND (mode = 'detached' OR notice_id IS NOT NULL) ",
            "AND status NOT IN ('running', 'cancelling', 'finalization_failed') ",
            "AND (? IS NULL OR ordinal > ?) AND ordinal <= ? ",
            "ORDER BY ordinal LIMIT ?"
        ))
        .bind(parent_session_id)
        .bind(after_ordinal)
        .bind(after_ordinal)
        .bind(high_water_ordinal)
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *connection)
        .await?;

        let has_more = rows.len() > usize::from(limit);
        let entries = rows
            .into_iter()
            .take(usize::from(limit))
            .map(completion_notice_page_entry)
            .collect::<Vec<_>>();
        Ok(CompletionNoticePage {
            entries,
            high_water_ordinal,
            has_more,
        })
    }
}

/// Seconds since the epoch, saturating rather than failing.
///
/// Sub-second precision is dropped, which moves an expiry up to a second
/// *earlier* — toward asking the user again, never toward a grant outliving
/// what was granted. That direction is why truncation is acceptable here.
///
/// A pre-epoch instant is not representable and is already expired by any
/// reading, so clamping to 0 lands it on the same side.
fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Now, as `messages.created_at_ms`.
///
/// `None` when the clock is before the epoch or past `i64` milliseconds: the
/// column is nullable precisely so that an unknown time is stored as unknown
/// rather than as a number that asserts one.
fn now_unix_millis() -> Option<i64> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
}

fn from_unix_seconds(seconds: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.max(0) as u64)
}

/// On-disk spelling of [`ApprovalReason`].
///
/// Written out rather than derived through serde so the column's vocabulary is
/// a decision in this file. The reason is half of a grant's identity, and a
/// rename upstream that silently stopped matching stored rows would turn every
/// existing grant into a prompt with no error anywhere.
struct ApprovalReasonDto;

impl ApprovalReasonDto {
    const EXPLICIT_HOST_REQUEST: &'static str = "explicit_host_request";
    const SANDBOX_UNAVAILABLE: &'static str = "sandbox_unavailable";
    const EXTERNAL_NETWORK_REQUEST: &'static str = "external_network_request";
    const MCP_TOOL_CALL: &'static str = "mcp_tool_call";
    const EXTERNAL_FILE_READ: &'static str = "external_file_read";
    const EXTERNAL_FILE_WRITE: &'static str = "external_file_write";

    fn encode(reason: ApprovalReason) -> &'static str {
        match reason {
            ApprovalReason::ExplicitHostRequest => Self::EXPLICIT_HOST_REQUEST,
            ApprovalReason::SandboxUnavailable => Self::SANDBOX_UNAVAILABLE,
            ApprovalReason::ExternalNetworkRequest => Self::EXTERNAL_NETWORK_REQUEST,
            ApprovalReason::McpToolCall => Self::MCP_TOOL_CALL,
            ApprovalReason::ExternalFileRead => Self::EXTERNAL_FILE_READ,
            ApprovalReason::ExternalFileWrite => Self::EXTERNAL_FILE_WRITE,
        }
    }

    fn decode(stored: &str) -> Result<ApprovalReason> {
        match stored {
            Self::EXPLICIT_HOST_REQUEST => Ok(ApprovalReason::ExplicitHostRequest),
            Self::SANDBOX_UNAVAILABLE => Ok(ApprovalReason::SandboxUnavailable),
            Self::EXTERNAL_NETWORK_REQUEST => Ok(ApprovalReason::ExternalNetworkRequest),
            Self::MCP_TOOL_CALL => Ok(ApprovalReason::McpToolCall),
            Self::EXTERNAL_FILE_READ => Ok(ApprovalReason::ExternalFileRead),
            Self::EXTERNAL_FILE_WRITE => Ok(ApprovalReason::ExternalFileWrite),
            other => Err(HistoryError::InvalidGrant {
                detail: format!("unknown approval reason {other:?}"),
            }),
        }
    }
}

/// On-disk spelling of [`GrantKey`].
///
/// The kind is a column of its own rather than something inferred from the
/// payload. An argv prefix is compared positionally and an exact command only
/// by equality, so a decoder that guessed at the shape would be one ambiguity
/// away from prefix-comparing a command that must never be prefix-compared.
struct GrantKeyDto;

impl GrantKeyDto {
    const ARGV: &'static str = "argv";
    const EXACT: &'static str = "exact";

    fn encode(key: &GrantKey) -> Result<(&'static str, String)> {
        fn to_json<T: serde::Serialize>(value: &T) -> Result<String> {
            serde_json::to_string(value).map_err(|source| HistoryError::Serialization {
                kind: "grant key",
                source,
            })
        }
        match key {
            GrantKey::Argv(argv) => Ok((Self::ARGV, to_json(argv)?)),
            GrantKey::Exact(command) => Ok((Self::EXACT, to_json(command)?)),
            // Unreachable through `PermissionRule`, which refuses to be built
            // from an opaque key. Refused here too rather than assumed: this
            // is the boundary that would otherwise write a row matching
            // nothing, indistinguishable in `/permissions` from one that works.
            GrantKey::Opaque => Err(HistoryError::InvalidGrant {
                detail: "an opaque grant key describes no reusable call".to_string(),
            }),
        }
    }

    fn decode(kind: &str, json: &str) -> Result<GrantKey> {
        let invalid = |source: serde_json::Error| HistoryError::InvalidGrant {
            detail: format!("grant key payload did not parse: {source}"),
        };
        match kind {
            Self::ARGV => serde_json::from_str(json)
                .map(GrantKey::Argv)
                .map_err(invalid),
            Self::EXACT => serde_json::from_str(json)
                .map(GrantKey::Exact)
                .map_err(invalid),
            other => Err(HistoryError::InvalidGrant {
                detail: format!("unknown grant key kind {other:?}"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApprovalReasonDto, GrantKeyDto, Migrator, SqliteConnectOptions, SqlitePoolOptions,
        SqliteStore,
    };
    use crate::agent::AgentState;
    use crate::store::{
        HistoryEntry, HistoryError, HistoryStore, InterruptionCause, Message, MessageId, Role,
        WorkspaceKey,
    };
    use crate::tools::{ApprovalReason, GrantKey, GrantScope, PermissionRule};
    use std::time::{Duration, SystemTime};

    mod subagents {
        use super::super::SqliteStore;
        use crate::{
            history::ToolCallOccurrence,
            identity::{RuntimeKey, SubagentId},
            providers::{ToolCall, ToolCallId},
            store::{
                HistoryError, HistoryStore, MAX_SUBAGENT_OUTCOME_BYTES, MAX_SUBAGENT_PAGE_SIZE,
                Message, MessageId, Role, SubagentFinalizationCheckpoint, SubagentMode,
                SubagentOperationScope, SubagentPage, SubagentPageEntry, SubagentRecordStatus,
                SubagentRegistration, SubagentTerminalStatus, SubagentTerminalUpdate,
                SubagentTerminalWrite, WorkspaceKey,
            },
        };
        use std::time::{Duration, SystemTime};

        const ROOT: &str = "root";

        fn id(number: u8) -> SubagentId {
            let text = format!("sa_{number:032x}");
            SubagentId::try_from(text).expect("fixture id is canonical")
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

        fn tool_call(id: &str) -> ToolCall {
            ToolCall {
                id: ToolCallId::from(id),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            }
        }

        fn registration(
            id: SubagentId,
            child_session_id: &str,
            message_id: MessageId,
            call_id: &str,
            started_at: SystemTime,
        ) -> SubagentRegistration {
            SubagentRegistration {
                id,
                child_session_id: child_session_id.to_string(),
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: ROOT.to_string(),
                    issuing_message_id: message_id,
                    call_id: ToolCallId::from(call_id),
                },
                operation_id: Some("op-1".to_string()),
                runtime_key: crate::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "inspect the fixture".to_string(),
                title: "fixture".to_string(),
                started_at,
            }
        }

        fn outcome(status: &str) -> serde_json::Value {
            serde_json::json!({
                "status": status,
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
            })
        }

        async fn seeded() -> (SqliteStore, MessageId) {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            store
                .register_session(ROOT, &WorkspaceKey::from("/tmp/subagents".to_string()))
                .await
                .unwrap();
            store
                .save_message(ROOT, message(Role::User, "root task", Vec::new()))
                .await
                .unwrap();
            let message_id = store
                .append_message_identified(
                    ROOT,
                    message(
                        Role::Assistant,
                        "delegating",
                        vec![
                            tool_call("call_1"),
                            tool_call("call_2"),
                            tool_call("call_3"),
                        ],
                    ),
                )
                .await
                .unwrap();
            (store, message_id)
        }

        async fn register(
            store: &SqliteStore,
            message_id: MessageId,
            number: u8,
            call_id: &str,
        ) -> SubagentRegistrationResult {
            store
                .register_subagent(registration(
                    id(number),
                    &format!("child-{number}"),
                    message_id,
                    call_id,
                    SystemTime::now(),
                ))
                .await
                .unwrap()
        }

        use crate::store::SubagentRegistrationResult;

        #[tokio::test]
        async fn registration_validates_and_replays_the_exact_occurrence() {
            let (store, message_id) = seeded().await;
            let first = register(&store, message_id, 1, "call_1").await;
            assert!(first.created);
            assert_eq!(first.record.ordinal, 1);

            let replay = store
                .register_subagent(registration(
                    id(9),
                    "unused-child",
                    message_id,
                    "call_1",
                    SystemTime::now() + Duration::from_secs(10),
                ))
                .await
                .unwrap();
            assert!(!replay.created);
            assert_eq!(replay.record, first.record);

            let invalid = store
                .register_subagent(registration(
                    id(2),
                    "invalid-child",
                    message_id,
                    "unknown-call",
                    SystemTime::now(),
                ))
                .await
                .expect_err("a non-issued call cannot own a child");
            assert!(matches!(
                invalid,
                HistoryError::InvalidSubagentOccurrence { .. }
            ));
            let child_count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE parent_session_id = ?")
                    .bind(ROOT)
                    .fetch_one(&store.pool)
                    .await
                    .unwrap();
            assert_eq!(child_count, 1, "invalid registration must be atomic");
        }

        #[tokio::test]
        async fn identified_append_and_full_load_keep_the_database_row_id() {
            let (store, message_id) = seeded().await;
            let identified = store.load_identified_entries(ROOT).await.unwrap();

            assert!(identified.iter().any(|entry| {
                entry.id == message_id
                    && matches!(&entry.entry, crate::store::HistoryEntry::Message(message)
                        if message.content == "delegating")
            }));
            let flattened = store.load_entries(ROOT).await.unwrap();
            assert!(flattened.iter().any(|entry| {
                matches!(entry, crate::store::HistoryEntry::Message(message)
                    if message.content == "delegating")
            }));
        }

        #[tokio::test]
        async fn provider_call_id_reuse_is_scoped_to_its_message_row() {
            let (store, first_message) = seeded().await;
            let first = register(&store, first_message, 1, "call_1").await;
            let second_message = store
                .append_message_identified(
                    ROOT,
                    message(Role::Assistant, "later call", vec![tool_call("call_1")]),
                )
                .await
                .unwrap();
            let second = store
                .register_subagent(registration(
                    id(2),
                    "child-2",
                    second_message,
                    "call_1",
                    SystemTime::now(),
                ))
                .await
                .unwrap();

            let first_occurrence = ToolCallOccurrence {
                parent_session_id: ROOT.to_string(),
                issuing_message_id: first_message,
                call_id: ToolCallId::from("call_1"),
            };
            let second_occurrence = ToolCallOccurrence {
                issuing_message_id: second_message,
                ..first_occurrence.clone()
            };
            assert_eq!(
                store
                    .get_subagent_by_occurrence(&first_occurrence)
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                first.record.id
            );
            assert_eq!(
                store
                    .get_subagent_by_occurrence(&second_occurrence)
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                second.record.id
            );
            assert_ne!(first.record.ordinal, second.record.ordinal);
        }

        #[tokio::test]
        async fn keyset_pages_keep_corrupt_rows_as_slots_and_obey_high_water() {
            let (store, message_id) = seeded().await;
            for (number, call_id) in [(1, "call_1"), (2, "call_2"), (3, "call_3")] {
                register(&store, message_id, number, call_id).await;
            }
            let page_one = store
                .list_subagents_page(ROOT, None, None, 2)
                .await
                .unwrap();
            assert_eq!(page_one.entries.len(), 2);
            assert!(page_one.has_more);
            assert_eq!(page_one.high_water_ordinal, 3);
            assert_eq!(page_one.entries[0].ordinal(), 1);
            assert_eq!(page_one.entries[1].ordinal(), 2);
            assert!(matches!(&page_one.entries[1], SubagentPageEntry::Record(_)));

            sqlx::query("UPDATE subagents SET outcome = '{bad json' WHERE ordinal = 2")
                .execute(&store.pool)
                .await
                .unwrap();
            let page_one = store
                .list_subagents_page(ROOT, None, None, 2)
                .await
                .unwrap();
            assert!(matches!(&page_one.entries[0], SubagentPageEntry::Record(_)));
            assert!(matches!(
                &page_one.entries[1],
                SubagentPageEntry::Failure {
                    ordinal: 2,
                    id: Some(found),
                    ..
                } if found == &id(2)
            ));

            let page_two = store
                .list_subagents_page(ROOT, Some(2), Some(page_one.high_water_ordinal), 2)
                .await
                .unwrap();
            assert_eq!(page_two.entries.len(), 1);
            assert_eq!(page_two.entries[0].ordinal(), 3);

            store
                .append_message_identified(
                    ROOT,
                    message(Role::Assistant, "later", vec![tool_call("call_4")]),
                )
                .await
                .unwrap();
            let later_message: i64 = sqlx::query_scalar(
                "SELECT id FROM messages WHERE session_id = ? AND content = 'later'",
            )
            .bind(ROOT)
            .fetch_one(&store.pool)
            .await
            .unwrap();
            let later_message = MessageId::from(later_message);
            store
                .register_subagent(registration(
                    id(4),
                    "child-4",
                    later_message,
                    "call_4",
                    SystemTime::now(),
                ))
                .await
                .unwrap();
            assert!(
                store
                    .list_subagents_page(ROOT, Some(3), Some(page_one.high_water_ordinal), 2)
                    .await
                    .unwrap()
                    .entries
                    .is_empty()
            );
            let later_page = store
                .list_subagents_page(ROOT, Some(3), None, 2)
                .await
                .unwrap();
            let expected_id = id(4);
            assert_eq!(later_page.entries[0].id(), Some(&expected_id));
        }

        async fn seeded_with_calls(count: u8) -> (SqliteStore, MessageId) {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            store
                .register_session(ROOT, &WorkspaceKey::from("/tmp/subagents".to_string()))
                .await
                .unwrap();
            let calls = (1..=count)
                .map(|number| tool_call(&format!("call_{number}")))
                .collect();
            let message_id = store
                .append_message_identified(ROOT, message(Role::Assistant, "delegating", calls))
                .await
                .unwrap();
            (store, message_id)
        }

        async fn register_scoped(
            store: &SqliteStore,
            message_id: MessageId,
            number: u8,
            operation: Option<&str>,
            key: &RuntimeKey,
        ) {
            store
                .register_subagent(SubagentRegistration {
                    operation_id: operation.map(str::to_string),
                    runtime_key: key.clone(),
                    ..registration(
                        id(number),
                        &format!("child-{number}"),
                        message_id,
                        &format!("call_{number}"),
                        SystemTime::now(),
                    )
                })
                .await
                .unwrap();
        }

        fn operation_scope<'a>(
            operation: &'a str,
            key: &'a RuntimeKey,
        ) -> SubagentOperationScope<'a> {
            SubagentOperationScope {
                parent_session_id: ROOT,
                operation_id: operation,
                runtime_key: key,
            }
        }

        fn ordinals(page: &SubagentPage) -> Vec<i64> {
            page.entries
                .iter()
                .map(SubagentPageEntry::ordinal)
                .collect()
        }

        #[tokio::test]
        async fn operation_pages_select_only_the_operation_and_runtime_rows() {
            let (store, message_id) = seeded_with_calls(6).await;
            let current = RuntimeKey::generate().unwrap();
            let prior = RuntimeKey::generate().unwrap();
            for (number, operation, key) in [
                (1, Some("op-1"), &current),
                (2, Some("op-2"), &current),
                (3, Some("op-1"), &prior),
                (4, None, &current),
                (5, Some("op-1"), &current),
                (6, Some("op-1"), &current),
            ] {
                register_scoped(&store, message_id, number, operation, key).await;
            }
            sqlx::query("UPDATE subagents SET runtime_key = NULL WHERE ordinal = 6")
                .execute(&store.pool)
                .await
                .unwrap();

            let page = store
                .list_operation_subagents_page(operation_scope("op-1", &current), None, None, 32)
                .await
                .unwrap();
            assert_eq!(ordinals(&page), vec![1, 5]);
            assert_eq!(page.high_water_ordinal, 5);
            assert!(!page.has_more);

            let prior_page = store
                .list_operation_subagents_page(operation_scope("op-1", &prior), None, None, 32)
                .await
                .unwrap();
            assert_eq!(ordinals(&prior_page), vec![3]);

            let other_root = store
                .list_operation_subagents_page(
                    SubagentOperationScope {
                        parent_session_id: "other-root",
                        ..operation_scope("op-1", &current)
                    },
                    None,
                    None,
                    32,
                )
                .await
                .unwrap();
            assert!(other_root.entries.is_empty());
            assert_eq!(other_root.high_water_ordinal, 0);
        }

        #[tokio::test]
        async fn operation_pages_fetch_one_extra_row_and_keep_the_captured_high_water() {
            let (store, message_id) = seeded_with_calls(6).await;
            let key = RuntimeKey::generate().unwrap();
            for number in 1..=5 {
                register_scoped(&store, message_id, number, Some("op-1"), &key).await;
            }
            let scope = operation_scope("op-1", &key);

            let first = store
                .list_operation_subagents_page(scope, None, None, 2)
                .await
                .unwrap();
            assert_eq!(ordinals(&first), vec![1, 2]);
            assert!(first.has_more);
            assert_eq!(first.high_water_ordinal, 5);

            let exact = store
                .list_operation_subagents_page(scope, None, None, 5)
                .await
                .unwrap();
            assert_eq!(ordinals(&exact), vec![1, 2, 3, 4, 5]);
            assert!(!exact.has_more, "a page that ends the scope has no cursor");

            register_scoped(&store, message_id, 6, Some("op-1"), &key).await;

            let mut seen = ordinals(&first);
            let mut cursor = (first.entries[1].ordinal(), first.high_water_ordinal);
            loop {
                let page = store
                    .list_operation_subagents_page(scope, Some(cursor.0), Some(cursor.1), 2)
                    .await
                    .unwrap();
                seen.extend(ordinals(&page));
                match page.entries.last() {
                    Some(last) if page.has_more => cursor.0 = last.ordinal(),
                    Some(_) | None => break,
                }
            }
            assert_eq!(seen, vec![1, 2, 3, 4, 5]);

            let fresh = store
                .list_operation_subagents_page(scope, None, None, 32)
                .await
                .unwrap();
            assert_eq!(ordinals(&fresh), vec![1, 2, 3, 4, 5, 6]);
            assert_eq!(fresh.high_water_ordinal, 6);
        }

        #[tokio::test]
        async fn operation_pages_keep_malformed_ordinals_as_slots() {
            let (store, message_id) = seeded_with_calls(4).await;
            let key = RuntimeKey::generate().unwrap();
            for number in 1..=4 {
                register_scoped(&store, message_id, number, Some("op-1"), &key).await;
            }
            for (number, ordinal) in [(1_u8, -3_i64), (2, 0), (4, 70_000)] {
                sqlx::query("UPDATE subagents SET ordinal = ? WHERE id = ?")
                    .bind(ordinal)
                    .bind(id(number).as_str())
                    .execute(&store.pool)
                    .await
                    .unwrap();
            }
            let scope = operation_scope("op-1", &key);

            let first = store
                .list_operation_subagents_page(scope, None, None, 2)
                .await
                .unwrap();
            assert_eq!(ordinals(&first), vec![-3, 0]);
            assert!(first.has_more);
            assert_eq!(first.high_water_ordinal, 70_000);
            let second = store
                .list_operation_subagents_page(scope, Some(0), Some(first.high_water_ordinal), 2)
                .await
                .unwrap();
            assert_eq!(ordinals(&second), vec![3, 70_000]);
            assert!(!second.has_more);
        }

        #[tokio::test]
        async fn operation_pages_reject_a_limit_outside_the_page_bounds() {
            let (store, _) = seeded_with_calls(1).await;
            let key = RuntimeKey::generate().unwrap();
            for limit in [0, MAX_SUBAGENT_PAGE_SIZE + 1] {
                assert!(matches!(
                    store
                        .list_operation_subagents_page(
                            operation_scope("op-1", &key),
                            None,
                            None,
                            limit
                        )
                        .await,
                    Err(HistoryError::InvalidSubagentPageLimit { .. })
                ));
            }
        }

        #[tokio::test]
        async fn terminal_writes_are_bounded_conditional_and_immutable() {
            let (store, message_id) = seeded().await;
            let record = register(&store, message_id, 1, "call_1").await.record;
            let started_at = record.started_at;
            let ended_at = started_at + Duration::from_millis(3);
            let retired_at = ended_at + Duration::from_millis(2);
            assert_eq!(
                store
                    .mark_subagent_cancelling(ROOT, &record.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                SubagentRecordStatus::Cancelling
            );
            assert!(matches!(
                store
                    .finish_subagent(
                        ROOT,
                        &record.id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: outcome("completed"),
                            input_tokens: None,
                            output_tokens: None,
                            ended_at,
                            retired_at: ended_at - Duration::from_millis(1),
                        },
                    )
                    .await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));
            assert!(matches!(
                store
                    .finish_subagent(
                        ROOT,
                        &record.id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: outcome("completed"),
                            input_tokens: None,
                            output_tokens: None,
                            ended_at: started_at - Duration::from_millis(1),
                            retired_at,
                        },
                    )
                    .await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));
            assert_eq!(
                store
                    .get_subagent(ROOT, &record.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                SubagentRecordStatus::Cancelling
            );
            let terminal_outcome = outcome("completed");
            assert_eq!(
                store
                    .finish_subagent(
                        ROOT,
                        &record.id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: terminal_outcome.clone(),
                            input_tokens: Some(7),
                            output_tokens: Some(11),
                            ended_at,
                            retired_at,
                        },
                    )
                    .await
                    .unwrap(),
                SubagentTerminalWrite::Applied
            );
            assert_eq!(
                store
                    .finish_subagent(
                        ROOT,
                        &record.id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: terminal_outcome.clone(),
                            input_tokens: Some(7),
                            output_tokens: Some(11),
                            ended_at,
                            retired_at,
                        },
                    )
                    .await
                    .unwrap(),
                SubagentTerminalWrite::AlreadyApplied
            );
            assert!(matches!(
                store
                    .finish_subagent(
                        ROOT,
                        &record.id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Failed,
                            outcome: outcome("failed"),
                            input_tokens: None,
                            output_tokens: None,
                            ended_at,
                            retired_at,
                        },
                    )
                    .await
                    .unwrap(),
                SubagentTerminalWrite::AlreadyTerminal(_)
            ));
            assert_eq!(
                store
                    .mark_subagent_finalization_failed(ROOT, &record.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed)
            );

            let too_large = serde_json::json!({
                "status": "failed",
                "padding": "x".repeat(MAX_SUBAGENT_OUTCOME_BYTES)
            });
            assert!(matches!(
                store
                    .finish_subagent(
                        ROOT,
                        &id(2),
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Failed,
                            outcome: too_large,
                            input_tokens: None,
                            output_tokens: None,
                            ended_at,
                            retired_at,
                        },
                    )
                    .await,
                Err(HistoryError::SubagentOutcomeTooLarge { .. })
            ));
            assert_eq!(
                store
                    .finish_subagent(
                        "other-root",
                        &record.id,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: terminal_outcome,
                            input_tokens: Some(7),
                            output_tokens: Some(11),
                            ended_at,
                            retired_at,
                        },
                    )
                    .await
                    .unwrap(),
                SubagentTerminalWrite::NotFound
            );
            assert!(matches!(
                store
                    .list_subagents_page(ROOT, None, None, MAX_SUBAGENT_PAGE_SIZE + 1)
                    .await,
                Err(HistoryError::InvalidSubagentPageLimit { .. })
            ));
        }

        #[tokio::test]
        async fn finalization_checkpoint_uses_raw_status_and_confirms_safe_retirement() {
            let (store, message_id) = seeded().await;
            let marked = register(&store, message_id, 1, "call_1").await.record;
            sqlx::query("UPDATE subagents SET outcome = ? WHERE id = ?")
                .bind("not-json")
                .bind(marked.id.as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            assert_eq!(
                store
                    .checkpoint_subagent_finalization_failed(ROOT, &marked.id)
                    .await
                    .unwrap(),
                SubagentFinalizationCheckpoint::Marked
            );

            sqlx::query("UPDATE subagents SET status = 'completed' WHERE id = ?")
                .bind(marked.id.as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            assert_eq!(
                store
                    .checkpoint_subagent_finalization_failed(ROOT, &marked.id)
                    .await
                    .unwrap(),
                SubagentFinalizationCheckpoint::AlreadyTerminal
            );
            sqlx::query("DELETE FROM subagents WHERE parent_session_id = ? AND id = ?")
                .bind(ROOT)
                .bind(marked.id.as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            assert_eq!(
                store
                    .checkpoint_subagent_finalization_failed(ROOT, &marked.id)
                    .await
                    .unwrap(),
                SubagentFinalizationCheckpoint::Missing
            );

            let rewritten = register(&store, message_id, 2, "call_2").await.record;
            sqlx::query(
                "CREATE TRIGGER rewrite_finalization_checkpoint_status
                 AFTER UPDATE OF status ON subagents
                 WHEN NEW.status = 'finalization_failed'
                 BEGIN
                     UPDATE subagents SET status = 'running'
                      WHERE parent_session_id = NEW.parent_session_id AND id = NEW.id;
                 END",
            )
            .execute(&store.pool)
            .await
            .unwrap();
            assert!(matches!(
                store
                    .checkpoint_subagent_finalization_failed(ROOT, &rewritten.id)
                    .await,
                Err(HistoryError::SubagentTerminalCommitUnconfirmed { .. })
            ));
            sqlx::query("DROP TRIGGER rewrite_finalization_checkpoint_status")
                .execute(&store.pool)
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn terminal_decoder_checks_semantics_without_map_order_assumptions() {
            let (store, message_id) = seeded().await;
            let record = register(&store, message_id, 1, "call_1").await.record;
            let now =
                super::super::unix_millis(SystemTime::now(), record.id.as_str(), "test").unwrap();
            sqlx::query(
                "UPDATE subagents SET status = 'completed', outcome = ?, ended_at = ?, retired_at = ? WHERE id = ?",
            )
            .bind(r#"{"summary":"done","status":"completed"}"#)
            .bind(now)
            .bind(now)
            .bind(record.id.as_str())
            .execute(&store.pool)
            .await
            .unwrap();
            assert!(
                store
                    .get_subagent(ROOT, &record.id)
                    .await
                    .unwrap()
                    .is_some()
            );

            sqlx::query("UPDATE subagents SET outcome = ? WHERE id = ?")
                .bind(r#"{"status":"failed"}"#)
                .bind(record.id.as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            assert!(matches!(
                store.get_subagent(ROOT, &record.id).await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));

            sqlx::query("UPDATE subagents SET outcome = NULL WHERE id = ?")
                .bind(record.id.as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            assert!(matches!(
                store.get_subagent(ROOT, &record.id).await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));
            sqlx::query(
                "UPDATE subagents SET status = 'running', outcome = NULL, ended_at = NULL, retired_at = NULL WHERE id = ?",
            )
            .bind(record.id.as_str())
            .execute(&store.pool)
            .await
            .unwrap();
            sqlx::query("UPDATE subagents SET outcome = ? WHERE id = ?")
                .bind(r#"{"status":"completed"}"#)
                .bind(record.id.as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            assert!(matches!(
                store.get_subagent(ROOT, &record.id).await,
                Err(HistoryError::InvalidSubagentRecord { .. })
            ));
        }

        #[tokio::test]
        async fn malformed_identity_and_ordinals_remain_page_slots() {
            let (store, message_id) = seeded().await;
            for number in 1..=3 {
                register(&store, message_id, number, &format!("call_{number}")).await;
            }
            let later_message = store
                .append_message_identified(
                    ROOT,
                    message(
                        Role::Assistant,
                        "more delegations",
                        vec![
                            tool_call("call_4"),
                            tool_call("call_5"),
                            tool_call("call_6"),
                        ],
                    ),
                )
                .await
                .unwrap();
            for number in 4..=6 {
                register(&store, later_message, number, &format!("call_{number}")).await;
            }

            sqlx::query("UPDATE subagents SET id = ? WHERE ordinal = 2")
                .bind("x".repeat(10_000))
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE subagents SET ordinal = 0 WHERE id = ?")
                .bind(id(3).as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE subagents SET ordinal = -1 WHERE id = ?")
                .bind(id(5).as_str())
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE subagents SET ordinal = 70000 WHERE id = ?")
                .bind(id(6).as_str())
                .execute(&store.pool)
                .await
                .unwrap();

            let first = store
                .list_subagents_page(ROOT, None, None, 2)
                .await
                .unwrap();
            assert_eq!(first.high_water_ordinal, 70000);
            assert!(first.has_more);
            assert!(matches!(
                &first.entries[0],
                SubagentPageEntry::Failure {
                    ordinal: -1,
                    id: Some(found),
                    error: HistoryError::InvalidSubagentRecord { subagent_id, .. },
                } if found == &id(5) && subagent_id == id(5).as_str()
            ));
            assert!(matches!(
                &first.entries[1],
                SubagentPageEntry::Failure {
                    ordinal: 0,
                    id: Some(found),
                    error: HistoryError::InvalidSubagentRecord { subagent_id, detail },
                } if found == &id(3)
                    && subagent_id == id(3).as_str()
                    && detail == "ordinal must be positive"
            ));

            let second = store
                .list_subagents_page(
                    ROOT,
                    Some(first.entries[1].ordinal()),
                    Some(first.high_water_ordinal),
                    2,
                )
                .await
                .unwrap();
            assert!(second.has_more);
            assert!(matches!(&second.entries[0], SubagentPageEntry::Record(_)));
            assert!(matches!(
                &second.entries[1],
                SubagentPageEntry::Failure {
                    ordinal: 2,
                    id: None,
                    error: HistoryError::InvalidSubagentRecord { subagent_id, .. },
                } if subagent_id == "<invalid>"
            ));
            let error = match &second.entries[1] {
                SubagentPageEntry::Failure { error, .. } => error,
                SubagentPageEntry::Record(_) => panic!("invalid id must remain a failure slot"),
            };
            assert!(error.to_string().len() < 128);

            let third = store
                .list_subagents_page(
                    ROOT,
                    Some(second.entries[1].ordinal()),
                    Some(second.high_water_ordinal),
                    2,
                )
                .await
                .unwrap();
            assert!(!third.has_more);
            assert!(matches!(&third.entries[0], SubagentPageEntry::Record(_)));
            assert!(matches!(
                &third.entries[1],
                SubagentPageEntry::Failure {
                    ordinal: 70000,
                    id: Some(found),
                    ..
                } if found == &id(6)
            ));
        }

        #[tokio::test]
        async fn registration_accepts_a_root_with_no_workspace_binding() {
            let (store, message_id) = seeded().await;
            sqlx::query(
                "CREATE TABLE sessions_nullable (
                    session_id TEXT PRIMARY KEY,
                    workspace TEXT,
                    parent_session_id TEXT,
                    subagent_id TEXT
                 )",
            )
            .execute(&store.pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO sessions_nullable (session_id, workspace, parent_session_id, subagent_id)
                 SELECT session_id, workspace, parent_session_id, subagent_id FROM sessions",
            )
            .execute(&store.pool)
            .await
            .unwrap();
            sqlx::query("DROP TABLE sessions")
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("ALTER TABLE sessions_nullable RENAME TO sessions")
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE sessions SET workspace = NULL WHERE session_id = ?")
                .bind(ROOT)
                .execute(&store.pool)
                .await
                .unwrap();

            let child = register(&store, message_id, 1, "call_1").await;
            let workspace: Option<String> =
                sqlx::query_scalar("SELECT workspace FROM sessions WHERE session_id = ?")
                    .bind(&child.record.child_session_id)
                    .fetch_one(&store.pool)
                    .await
                    .unwrap();
            assert_eq!(workspace, None);
        }
    }

    fn workspace_rule(command: &str, expires_in: Duration, now: SystemTime) -> PermissionRule {
        PermissionRule::from_call(
            "bash",
            ApprovalReason::SandboxUnavailable,
            GrantKey::for_shell_command(command),
            GrantScope::Workspace {
                expires_at: now + expires_in,
            },
        )
        .expect("a plain command is describable")
    }

    #[tokio::test]
    async fn a_saved_grant_reloads_with_its_key_reason_and_expiry_intact() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();
        let rule = workspace_rule("cargo test", Duration::from_secs(3600), now);

        let id = store.save_grant(&workspace, &rule).await.unwrap();
        let loaded = store.load_grants(&workspace, now).await.unwrap();

        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, id);
        assert_eq!(loaded[0].rule.tool(), rule.tool());
        assert_eq!(loaded[0].rule.reason(), rule.reason());
        assert_eq!(loaded[0].rule.key(), rule.key());

        // Storage is second-granular, so the reloaded expiry may sit up to a
        // second earlier than the one saved. Earlier is the safe direction —
        // it asks the user again — so the assertion is one-sided.
        let (
            GrantScope::Workspace { expires_at: saved },
            GrantScope::Workspace { expires_at: got },
        ) = (rule.scope(), loaded[0].rule.scope())
        else {
            panic!("a persisted grant is workspace-scoped");
        };
        assert!(
            got <= saved,
            "a reloaded grant must not outlive the saved one"
        );
        assert!(saved.duration_since(got).unwrap() < Duration::from_secs(1));
    }

    /// The exact kind must survive the round trip. A decoder that inferred the
    /// kind from the payload could bring an exact command back as an argv and
    /// start prefix-comparing a command that must never be prefix-compared.
    #[tokio::test]
    async fn an_exact_key_does_not_come_back_as_an_argv() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();
        let rule = workspace_rule("cargo test && ./deploy.sh", Duration::from_secs(3600), now);
        assert!(matches!(rule.key(), GrantKey::Exact(_)));

        store.save_grant(&workspace, &rule).await.unwrap();
        let loaded = store.load_grants(&workspace, now).await.unwrap();

        assert_eq!(loaded[0].rule.key(), rule.key());
        assert!(matches!(loaded[0].rule.key(), GrantKey::Exact(_)));
    }

    #[tokio::test]
    async fn grants_do_not_leak_between_workspaces() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let mine = WorkspaceKey::from("/tmp/mine".to_string());
        let theirs = WorkspaceKey::from("/tmp/theirs".to_string());
        let now = SystemTime::now();

        store
            .save_grant(
                &mine,
                &workspace_rule("cargo test", Duration::from_secs(60), now),
            )
            .await
            .unwrap();

        assert_eq!(store.load_grants(&mine, now).await.unwrap().len(), 1);
        assert!(store.load_grants(&theirs, now).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_expired_grant_is_neither_returned_nor_left_behind() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();
        let later = now + Duration::from_secs(120);

        store
            .save_grant(
                &workspace,
                &workspace_rule("cargo test", Duration::from_secs(60), now),
            )
            .await
            .unwrap();

        assert!(
            store
                .load_grants(&workspace, later)
                .await
                .unwrap()
                .is_empty()
        );
        // Pruned, not merely filtered: a load at a time the row was still live
        // must not resurrect it.
        assert!(store.load_grants(&workspace, now).await.unwrap().is_empty());
    }

    /// The store and `PermissionRule::is_expired` must agree at the instant a
    /// grant expires, or a row one calls dead is still handed to the other as
    /// live. Both treat the expiry instant itself as past.
    #[tokio::test]
    async fn a_grant_is_dead_at_its_expiry_instant_not_after_it() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();
        let rule = workspace_rule("cargo test", Duration::ZERO, now);
        assert!(rule.is_expired(now), "the domain type calls this expired");

        store.save_grant(&workspace, &rule).await.unwrap();

        assert!(
            store.load_grants(&workspace, now).await.unwrap().is_empty(),
            "the store must call it expired too"
        );
    }

    #[tokio::test]
    async fn a_revoked_grant_is_gone_and_revoking_twice_is_not_an_error() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();
        let id = store
            .save_grant(
                &workspace,
                &workspace_rule("cargo test", Duration::from_secs(60), now),
            )
            .await
            .unwrap();

        store.revoke_grant(id).await.unwrap();
        assert!(store.load_grants(&workspace, now).await.unwrap().is_empty());
        store
            .revoke_grant(id)
            .await
            .expect("revoking twice is a no-op");
    }

    /// A session grant has no expiry, and this schema has no column that can
    /// hold one. Persisting it would invent an end date nobody chose.
    #[tokio::test]
    async fn a_session_grant_cannot_be_persisted() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let rule = PermissionRule::from_call(
            "bash",
            ApprovalReason::SandboxUnavailable,
            GrantKey::for_shell_command("cargo test"),
            GrantScope::Session,
        )
        .unwrap();

        assert!(matches!(
            store.save_grant(&workspace, &rule).await,
            Err(HistoryError::InvalidGrant { .. })
        ));
    }

    /// One unusable row must not cost the user the working grants beside it.
    #[tokio::test]
    async fn an_undecodable_row_is_skipped_and_its_neighbours_survive() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();
        let expires_at = super::unix_seconds(now + Duration::from_secs(600));

        for (kind, json) in [
            ("argv", r#"["cargo","test"]"#),
            ("no_such_kind", r#"["cargo","build"]"#),
            ("argv", "{not json"),
            ("argv", r#"["cargo","check"]"#),
        ] {
            sqlx::query(
                "INSERT INTO permission_grants
                     (workspace, tool, reason, key_kind, key_json, expires_at)
                 VALUES (?, 'bash', 'sandbox_unavailable', ?, ?, ?)",
            )
            .bind(workspace.as_str())
            .bind(kind)
            .bind(json)
            .bind(expires_at)
            .execute(&store.pool)
            .await
            .unwrap();
        }

        let loaded = store.load_grants(&workspace, now).await.unwrap();
        assert_eq!(loaded.len(), 2, "the two decodable rows must survive");
        assert_eq!(
            loaded[0].rule.key(),
            &GrantKey::Argv(vec!["cargo".to_string(), "test".to_string()])
        );
        assert_eq!(
            loaded[1].rule.key(),
            &GrantKey::Argv(vec!["cargo".to_string(), "check".to_string()])
        );
    }

    /// The session database must be owner-only from the moment it exists.
    ///
    /// `restrict_database_files` runs only after the pool has connected and
    /// migrated, so it cannot cover a fresh database until then. A transcript
    /// quotes workspace source; another local user MUST NOT be able to read it
    /// even for the length of a migration.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_database_is_owner_only_from_the_moment_it_exists() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path = path.to_str().unwrap();

        let store = SqliteStore::connect(path).await.unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        drop(store);

        assert_eq!(mode, crate::persist::OWNER_ONLY, "mode was {mode:o}");
    }

    /// A database an earlier run left world-readable is tightened before the
    /// pool opens it, and keeps what it held.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_existing_world_readable_database_is_tightened_by_connect() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path = path.to_str().unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();

        let store = SqliteStore::connect(path).await.unwrap();
        store
            .save_grant(
                &workspace,
                &workspace_rule("cargo test", Duration::from_secs(3600), now),
            )
            .await
            .unwrap();
        drop(store);

        // Whatever an earlier run — or an older Pluto — left behind.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(before, 0o644, "setup mode was {before:o}");

        let reopened = SqliteStore::connect(path).await.unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, crate::persist::OWNER_ONLY, "mode was {mode:o}");

        let loaded = reopened.load_grants(&workspace, now).await.unwrap();
        assert_eq!(loaded.len(), 1);
    }

    /// A grant outlives the connection that wrote it.
    ///
    /// File-backed and reopened, so the assertion is about bytes on disk
    /// rather than a live pool. This is not the whole restart claim — that
    /// needs a second Pluto process, and lives with the frontend that owns
    /// startup — but it is the part this layer is responsible for.
    #[tokio::test]
    async fn a_grant_survives_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path = path.to_str().unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();

        let store = SqliteStore::connect(path).await.unwrap();
        store
            .save_grant(
                &workspace,
                &workspace_rule("cargo test", Duration::from_secs(3600), now),
            )
            .await
            .unwrap();
        drop(store);

        let reopened = SqliteStore::connect(path).await.unwrap();
        let loaded = reopened.load_grants(&workspace, now).await.unwrap();

        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded[0].rule.key(),
            &GrantKey::Argv(vec!["cargo".to_string(), "test".to_string()])
        );
    }

    /// A database written before this table existed gains it on the next open,
    /// and keeps everything it already held.
    #[tokio::test]
    async fn a_pre_grants_database_upgrades_without_losing_its_transcript() {
        use crate::store::{Message, Role};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path = path.to_str().unwrap();
        let workspace = WorkspaceKey::from("/tmp/project".to_string());
        let now = SystemTime::now();

        // Stand up the v1 schema exactly as the first migration leaves it,
        // then write a transcript into it.
        let store = SqliteStore::connect(path).await.unwrap();
        sqlx::query("DROP TABLE permission_grants")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 2")
            .execute(&store.pool)
            .await
            .unwrap();
        store
            .save_message(
                "old-session",
                Message {
                    role: Role::User,
                    content: "written before grants existed".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        drop(store);

        let upgraded = SqliteStore::connect(path).await.unwrap();

        let history = upgraded.load_history("old-session").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "written before grants existed");

        // The session that predates grants simply has none, and can gain one.
        assert!(
            upgraded
                .load_grants(&workspace, now)
                .await
                .unwrap()
                .is_empty()
        );
        upgraded
            .save_grant(
                &workspace,
                &workspace_rule("cargo test", Duration::from_secs(60), now),
            )
            .await
            .unwrap();
        assert_eq!(
            upgraded.load_grants(&workspace, now).await.unwrap().len(),
            1
        );
    }

    /// The stored vocabulary is a decision in this file, not a serde default.
    /// A rename upstream that silently stopped matching stored rows would turn
    /// every existing grant back into a prompt with no error anywhere.
    #[test]
    fn the_stored_reason_vocabulary_is_stable() {
        for (reason, stored) in [
            (ApprovalReason::ExplicitHostRequest, "explicit_host_request"),
            (ApprovalReason::SandboxUnavailable, "sandbox_unavailable"),
            (
                ApprovalReason::ExternalNetworkRequest,
                "external_network_request",
            ),
            (ApprovalReason::McpToolCall, "mcp_tool_call"),
            (ApprovalReason::ExternalFileRead, "external_file_read"),
            (ApprovalReason::ExternalFileWrite, "external_file_write"),
        ] {
            assert_eq!(ApprovalReasonDto::encode(reason), stored);
            assert_eq!(ApprovalReasonDto::decode(stored).unwrap(), reason);
        }
        assert!(ApprovalReasonDto::decode("no_such_reason").is_err());
    }

    #[test]
    fn an_opaque_key_is_refused_at_the_storage_boundary() {
        assert!(GrantKeyDto::encode(&GrantKey::Opaque).is_err());
    }

    #[tokio::test]
    async fn in_memory_store_keeps_schema_across_queries() {
        let store = SqliteStore::connect(":memory:").await.unwrap();

        assert!(store.get_state("session").await.is_ok());
        store
            .update_state("session", AgentState::Idle)
            .await
            .unwrap();
        assert!(store.get_state("session").await.is_ok());
    }

    #[tokio::test]
    async fn fresh_database_records_the_sqlx_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path = path.to_str().unwrap();
        let store = SqliteStore::connect(path).await.unwrap();

        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);

        let messages_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(messages_table, 1);

        drop(store);
        let store = SqliteStore::connect(path).await.unwrap();
        let applied_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(applied_count as usize, versions.len());
    }

    #[tokio::test]
    async fn pre_sqlx_database_is_rejected_without_being_modified() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path_string = path.to_str().unwrap().to_owned();
        let options = SqliteConnectOptions::new()
            .filename(&path_string)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE schema_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 tool_call_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO messages (session_id, role, content) VALUES ('s', 'user', 'old')")
            .execute(&pool)
            .await
            .unwrap();
        drop(pool);

        let error = SqliteStore::connect(&path_string).await.unwrap_err();
        assert!(matches!(error, HistoryError::LegacySchema));

        let options = SqliteConnectOptions::new().filename(&path_string);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let old_message_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        let sqlx_table_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'table' AND name = '_sqlx_migrations'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(old_message_count, 1);
        assert_eq!(sqlx_table_count, 0);
    }

    fn plain_message(content: &str) -> Message {
        Message {
            role: Role::User,
            content: content.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }
    }

    /// A clock reading that does not go through the code under test: a window
    /// built from `now_unix_millis` would move with it, and a unit mistake in
    /// that function would shift both sides of the comparison together.
    fn independent_clock_ms() -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    /// Drives every public writer rather than the SQL, so a new insert path that
    /// forgets the column fails here. Bounded by readings taken around the
    /// writes, which also catches seconds written where milliseconds belong.
    #[tokio::test]
    async fn every_write_path_stamps_its_row_with_unix_milliseconds() {
        use crate::agent::{AgentCapabilitySnapshot, AgentTransition};
        use crate::history::{NoticeId, ToolCallOccurrence};
        use crate::identity::SubagentId;
        use crate::providers::{ToolCall, ToolCallId};
        use crate::store::{
            CompletionNoticeKind, PendingCompletionNotice, SubagentMode, SubagentRegistration,
            SubagentTerminalStatus, SubagentTerminalUpdate,
        };

        let store = SqliteStore::connect(":memory:").await.unwrap();
        let before = independent_clock_ms();

        store.save_message("s", plain_message("one")).await.unwrap();
        let issuing_message_id = store
            .append_message_identified(
                "s",
                Message {
                    role: Role::Assistant,
                    content: "delegating".to_string(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: ToolCallId::from("timestamp-notice-call"),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        store
            .save_messages("s", &[plain_message("two"), plain_message("three")])
            .await
            .unwrap();
        store
            .save_agent_transition(
                "s",
                AgentTransition::new(
                    AgentCapabilitySnapshot::new("build", vec!["bash".to_string()]),
                    AgentCapabilitySnapshot::new("plan", vec!["read_file".to_string()]),
                ),
            )
            .await
            .unwrap();
        // The fault path: an unanswered tool call and the closing marker.
        store
            .finalize_interruption(
                "s",
                &[ToolCallId::new("pending".into())],
                InterruptionCause::AgentFault,
            )
            .await
            .unwrap();
        store
            .save_message("s", plain_message("summary boundary"))
            .await
            .unwrap();
        let boundary_id: i64 = sqlx::query_scalar(
            "SELECT id FROM messages WHERE session_id = 's' AND content = 'summary boundary'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        store
            .save_checkpoint("s", crate::store::MessageId::from(boundary_id), "summary")
            .await
            .unwrap();

        let workspace = WorkspaceKey::new(&std::env::current_dir().unwrap());
        store.register_session("s", &workspace).await.unwrap();
        let subagent_id = SubagentId::generate().unwrap();
        store
            .register_subagent(SubagentRegistration {
                id: subagent_id.clone(),
                child_session_id: "timestamp-child".to_string(),
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: "s".to_string(),
                    issuing_message_id,
                    call_id: ToolCallId::from("timestamp-notice-call"),
                },
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Detached,
                prompt: "test completion notice timestamps".to_string(),
                title: "timestamp test".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .unwrap();
        let terminal_at = SystemTime::now();
        store
            .finish_subagent(
                "s",
                &subagent_id,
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
                    ended_at: terminal_at,
                    retired_at: terminal_at,
                },
            )
            .await
            .unwrap();
        let notice = PendingCompletionNotice {
            kind: CompletionNoticeKind::Detached,
            notice_id: NoticeId::for_subagent(&subagent_id),
            subagent_id: subagent_id.clone(),
            ordinal: 1,
            title: "timestamp test".to_string(),
            status: SubagentTerminalStatus::Completed,
        };
        assert_eq!(
            store
                .insert_completion_notice("s", &notice.notice_id, notice.message())
                .await
                .unwrap(),
            crate::store::DeliveryOutcome::Delivered
        );

        let after = independent_clock_ms();
        let rows: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT entry_kind, created_at_ms FROM messages ORDER BY id")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        let kinds: Vec<&str> = rows.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "message",
                "message",
                "message",
                "message",
                "agent_transition",
                "tool_cancelled",
                "turn_interrupted",
                "message",
                "summary",
                "message"
            ]
        );
        for (kind, stamped) in rows {
            let stamped = stamped.unwrap_or_else(|| panic!("{kind} row has no time"));
            assert!(
                (before..=after).contains(&stamped),
                "{kind} row stamped {stamped}, outside {before}..={after}"
            );
        }
    }

    /// An upgrade must not invent a time for rows that have none. Builds a real
    /// version-2 database with the committed migrations, then opens it the way
    /// a launch does.
    #[tokio::test]
    async fn rows_written_before_the_column_stay_unknown_after_the_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let old_migrations = directory.path().join("migrations");
        std::fs::create_dir(&old_migrations).unwrap();
        for name in [
            "00000000000001_initial.sql",
            "00000000000002_permission_grants.sql",
        ] {
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("migrations")
                    .join(name),
                old_migrations.join(name),
            )
            .unwrap();
        }
        let database = directory.path().join("pluto.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&database)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        Migrator::new(old_migrations.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (session_id, role, content) VALUES ('before', 'user', 'old')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let store = SqliteStore::connect(database.to_str().unwrap())
            .await
            .unwrap();
        store
            .save_message("after", plain_message("new"))
            .await
            .unwrap();

        let stamped: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT session_id, created_at_ms FROM messages ORDER BY id")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(stamped[0], ("before".to_string(), None));
        assert!(stamped[1].1.is_some());

        let summaries = store.list_sessions().await.unwrap();
        let activity = |id: &str| {
            summaries
                .iter()
                .find(|summary| summary.id == id)
                .unwrap_or_else(|| panic!("no summary for {id}"))
                .last_active_ms
        };
        assert_eq!(activity("before"), None);
        assert_eq!(activity("after"), stamped[1].1);
    }

    /// The runtime-key migration is additive: a row written under the shipped
    /// schema keeps its bytes, stays readable by id, and never matches a page.
    #[tokio::test]
    async fn rows_written_before_the_runtime_key_stay_reachable_by_id_but_leave_pages() {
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
        ] {
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("migrations")
                    .join(name),
                old_migrations.join(name),
            )
            .unwrap();
        }
        let database = directory.path().join("pluto.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&database)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        Migrator::new(old_migrations.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        let legacy_id = crate::identity::SubagentId::generate().unwrap();
        sqlx::query(
            "INSERT INTO subagents (
                 id, parent_session_id, child_session_id, ordinal, issuing_message_id,
                 delegate_call_id, operation_id, agent, model, mode, prompt, title, status,
                 started_at
             ) VALUES (?, 'root', 'child', 1, 1, 'call_1', 'op-1', 'build', 'model',
                       'spawn', 'prompt', 'title', 'running', 1000)",
        )
        .bind(legacy_id.as_str())
        .execute(&pool)
        .await
        .unwrap();
        let shipped_checksums: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        pool.close().await;

        let store = SqliteStore::connect(database.to_str().unwrap())
            .await
            .unwrap();
        let upgraded: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(upgraded.len(), 9);
        assert_eq!(&upgraded[..6], shipped_checksums.as_slice());

        let record = store
            .get_subagent("root", &legacy_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.id, legacy_id);
        assert_eq!(record.continuation_of, None);
        assert_eq!(record.history_start_message_id, MessageId::from(0));
        assert_eq!(
            record.notice,
            crate::store::NoticeState::Pending {
                kind: crate::store::CompletionNoticeKind::Spawn,
                notice_id: crate::identity::NoticeId::for_subagent(&legacy_id),
            }
        );
        let key = crate::identity::RuntimeKey::generate().unwrap();
        let page = store
            .list_operation_subagents_page(
                crate::store::SubagentOperationScope {
                    parent_session_id: "root",
                    operation_id: "op-1",
                    runtime_key: &key,
                },
                None,
                None,
                32,
            )
            .await
            .unwrap();
        assert!(page.entries.is_empty());
    }

    /// The merged migration follows master's v3 checkpoint schema and adds the
    /// timestamp column without changing checkpoint or transcript rows.
    #[tokio::test]
    async fn a_master_v3_database_keeps_its_checkpoint_through_the_timestamp_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let old_migrations = directory.path().join("migrations");
        std::fs::create_dir(&old_migrations).unwrap();
        for name in [
            "00000000000001_initial.sql",
            "00000000000002_permission_grants.sql",
            "00000000000003_context_checkpoints.sql",
        ] {
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("migrations")
                    .join(name),
                old_migrations.join(name),
            )
            .unwrap();
        }

        let database = directory.path().join("pluto.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&database)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        Migrator::new(old_migrations.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, entry_kind)
             VALUES ('master-v3', 'user', 'opening task', 'message')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, entry_kind)
             VALUES ('master-v3', 'assistant', 'covered response', 'message')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let covers_through_id: i64 = sqlx::query_scalar(
            "SELECT id FROM messages
             WHERE session_id = 'master-v3' AND content = 'covered response'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages
             (session_id, role, content, entry_kind, covers_through_id)
             VALUES ('master-v3', 'system', 'durable checkpoint summary', 'summary', ?)",
        )
        .bind(covers_through_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, entry_kind)
             VALUES ('master-v3', 'user', 'latest instruction', 'message')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let old_versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(old_versions, vec![1, 2, 3]);
        pool.close().await;

        let store = SqliteStore::connect(database.to_str().unwrap())
            .await
            .unwrap();
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);

        let compacted = store.load_compacted("master-v3").await.unwrap();
        let checkpoint = compacted.checkpoint.as_ref().unwrap();
        assert_eq!(
            checkpoint.covers_through_id,
            MessageId::from(covers_through_id)
        );
        assert_eq!(checkpoint.content, "durable checkpoint summary");
        let messages = compacted.into_plain_messages();
        assert_eq!(
            messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            [
                "opening task",
                "durable checkpoint summary",
                "latest instruction"
            ]
        );

        store
            .save_message("master-v3", plain_message("written after upgrade"))
            .await
            .unwrap();
        let new_timestamp: Option<i64> = sqlx::query_scalar(
            "SELECT created_at_ms FROM messages
             WHERE session_id = 'master-v3' AND content = 'written after upgrade'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert!(new_timestamp.is_some());
        drop(store);

        let reopened = SqliteStore::connect(database.to_str().unwrap())
            .await
            .unwrap();
        let reopened = reopened.load_compacted("master-v3").await.unwrap();
        assert_eq!(
            reopened
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.content.as_str()),
            Some("durable checkpoint summary")
        );
        assert!(reopened.tail.iter().any(
            |row| matches!(&row.entry, HistoryEntry::Message(message) if message.content == "written after upgrade")
        ));
    }

    /// A session's activity is its newest stamped row, not its first.
    #[tokio::test]
    async fn a_sessions_last_activity_is_its_newest_stamped_row() {
        let store = SqliteStore::connect(":memory:").await.unwrap();
        for (content, at) in [("a", 1_000_i64), ("b", 3_000), ("c", 2_000)] {
            sqlx::query(
                "INSERT INTO messages (session_id, role, content, created_at_ms)
                 VALUES ('s', 'user', ?, ?)",
            )
            .bind(content)
            .bind(at)
            .execute(&store.pool)
            .await
            .unwrap();
        }

        let summaries = store.list_sessions().await.unwrap();

        assert_eq!(summaries[0].last_active_ms, Some(3_000));
    }

    /// A row written before arguments were classified, with a truncated call
    /// in it, is repaired by loading it: no migration, and the stored text is
    /// left as the evidence of what the model sent.
    #[tokio::test]
    async fn a_stored_truncated_call_loads_as_malformed() {
        use crate::store::HistoryEntry;

        let store = SqliteStore::connect(":memory:").await.unwrap();
        let truncated = crate::providers::test_fixtures::truncated_write_file_args();
        let stored = serde_json::json!([
            { "id": "call-ok", "name": "write_file", "args": r#"{"absolute_path": "a.ts"}"# },
            { "id": "call-cut", "name": "write_file", "args": truncated },
        ])
        .to_string();
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, tool_calls_json)
             VALUES ('poisoned', 'assistant', '', ?)",
        )
        .bind(&stored)
        .execute(&store.pool)
        .await
        .unwrap();

        let entries = store.load_entries("poisoned").await.unwrap();

        let [HistoryEntry::Message(message)] = entries.as_slice() else {
            panic!("expected one message, got {entries:?}");
        };
        assert!(!message.tool_calls[0].args.is_malformed());
        assert!(message.tool_calls[1].args.is_malformed());
        assert_eq!(message.tool_calls[1].args.wire(), "{}");
        assert_eq!(message.tool_calls[1].args.raw(), truncated);
        let untouched: String = sqlx::query_scalar(
            "SELECT tool_calls_json FROM messages WHERE session_id = 'poisoned'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(untouched, stored);
    }

    #[tokio::test]
    async fn interruption_finalization_is_atomic_typed_and_idempotent() {
        use crate::providers::ToolCallId;
        use crate::store::{HistoryEntry, InterruptionCause};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        store
            .update_state(
                "session",
                AgentState::ExecutingTools {
                    pending: [ToolCallId::new("pending".into())].into_iter().collect(),
                },
            )
            .await
            .unwrap();

        let marked = store
            .finalize_interruption(
                "session",
                &[ToolCallId::new("pending".into())],
                InterruptionCause::UserCancellation,
            )
            .await
            .unwrap();
        assert_eq!(marked, vec![ToolCallId::new("pending".into())]);
        assert_eq!(store.get_state("session").await.unwrap(), AgentState::Idle);
        assert_eq!(
            store.load_entries("session").await.unwrap(),
            vec![
                HistoryEntry::ToolCancelled {
                    tool_call_id: ToolCallId::new("pending".into()),
                    cause: InterruptionCause::UserCancellation,
                },
                HistoryEntry::TurnInterrupted {
                    cause: InterruptionCause::UserCancellation,
                },
            ]
        );

        assert!(
            store
                .finalize_interruption(
                    "session",
                    &[ToolCallId::new("pending".into())],
                    InterruptionCause::UserCancellation,
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.load_entries("session").await.unwrap().len(), 2);
        let provider_history = store.load_history("session").await.unwrap();
        assert_eq!(provider_history[0].role, crate::store::Role::Tool);
        assert_eq!(provider_history[0].tool_call_id.as_deref(), Some("pending"));
        assert_eq!(provider_history[1].role, crate::store::Role::System);
        assert!(
            provider_history[1]
                .content
                .contains("interrupted by the user")
        );
    }

    #[tokio::test]
    async fn completed_tool_results_are_not_rewritten_as_cancelled() {
        use crate::providers::ToolCallId;
        use crate::store::{InterruptionCause, Message, Role};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        store
            .save_message(
                "session",
                Message {
                    role: Role::Tool,
                    content: "done".into(),
                    tool_call_id: Some("done".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let marked = store
            .finalize_interruption(
                "session",
                &[
                    ToolCallId::new("done".into()),
                    ToolCallId::new("pending".into()),
                ],
                InterruptionCause::ProcessEnded,
            )
            .await
            .unwrap();
        assert_eq!(marked, vec![ToolCallId::new("pending".into())]);
    }

    /// Provider call ids are unique within a request, not within a session. A
    /// session-wide existence check accepts the first occurrence's result as a
    /// reply to the second, so the assistant tool call that is genuinely
    /// unanswered keeps no reply and every later request carries a transcript
    /// the provider will reject.
    #[tokio::test]
    async fn a_reused_provider_call_id_gets_its_own_cancellation_record() {
        use crate::providers::{ToolCall, ToolCallId};
        use crate::store::{HistoryEntry, InterruptionCause, Message, Role, ToolOutcome};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        let issues_call_1 = || Message {
            role: Role::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_calls: vec![ToolCall {
                id: ToolCallId::new("call_1".to_string()),
                name: "read".to_string(),
                args: "{}".into(),
            }],
            reasoning: None,
            tool_status: None,
        };

        store
            .save_message("session", issues_call_1())
            .await
            .unwrap();
        store
            .save_message(
                "session",
                Message {
                    role: Role::Tool,
                    content: "the first occurrence's output".into(),
                    tool_call_id: Some("call_1".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(ToolOutcome::Ok),
                },
            )
            .await
            .unwrap();
        // The model reuses the id on a later request, and this occurrence is
        // interrupted before it produces anything.
        store
            .save_message("session", issues_call_1())
            .await
            .unwrap();

        let marked = store
            .finalize_interruption(
                "session",
                &[ToolCallId::new("call_1".into())],
                InterruptionCause::UserCancellation,
            )
            .await
            .unwrap();

        assert_eq!(marked, vec![ToolCallId::new("call_1".into())]);
        let entries = store.load_entries("session").await.unwrap();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, HistoryEntry::ToolCancelled { .. }))
                .count(),
            1,
            "the second occurrence must get its own reply: {entries:#?}"
        );
    }

    /// Every cause must be readable back. A spelling `as_db_str` can write and
    /// `from_db_str` cannot parse fails `load_entries` for the entire session,
    /// so the write half on its own is not the contract. A new variant needs a
    /// line here.
    #[tokio::test]
    async fn every_interruption_cause_survives_the_database_round_trip() {
        use crate::agent::BudgetKind;
        use crate::providers::ToolCallId;
        use crate::store::{HistoryEntry, InterruptionCause};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        for (index, cause) in [
            InterruptionCause::UserCancellation,
            InterruptionCause::ProcessEnded,
            InterruptionCause::AgentFault,
            InterruptionCause::BudgetExhausted(BudgetKind::ModelRequests),
            InterruptionCause::BudgetExhausted(BudgetKind::ActiveTime),
            InterruptionCause::BudgetExhausted(BudgetKind::TotalTokens),
            InterruptionCause::BudgetExhausted(BudgetKind::NoProgress),
        ]
        .into_iter()
        .enumerate()
        {
            let session = format!("session-{index}");
            let call = ToolCallId::new("pending".to_string());
            store
                .finalize_interruption(&session, std::slice::from_ref(&call), cause)
                .await
                .unwrap();
            assert_eq!(
                store.load_entries(&session).await.unwrap(),
                vec![
                    HistoryEntry::ToolCancelled {
                        tool_call_id: call,
                        cause,
                    },
                    HistoryEntry::TurnInterrupted { cause },
                ],
                "{cause:?} did not round trip"
            );
        }
    }

    /// Every role a conversation uses must survive the round trip it will
    /// actually make. `Role` carries two independent encodings — serde's and
    /// sqlx's — and if they disagree a whole session fails to load.
    #[tokio::test]
    async fn every_role_survives_a_save_and_load() {
        use crate::providers::{ToolCall, ToolCallId};
        use crate::store::{Message, Role};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        let saved = vec![
            Message {
                role: Role::User,
                content: "task".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new("c1".into()),
                    name: "read_file".into(),
                    args: "{}".into(),
                }],
                reasoning: Some("weighing it".into()),
                tool_status: None,
            },
            Message {
                role: Role::Tool,
                content: "output".into(),
                tool_call_id: Some("c1".into()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            Message {
                role: Role::System,
                content: "preamble".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
        ];
        for message in &saved {
            store.save_message("s", message.clone()).await.unwrap();
        }

        let loaded = store.load_history("s").await.unwrap();
        assert_eq!(
            loaded.iter().map(|m| m.role.clone()).collect::<Vec<_>>(),
            saved.iter().map(|m| m.role.clone()).collect::<Vec<_>>()
        );
        assert_eq!(loaded[1].tool_calls[0].id.as_str(), "c1");
        assert_eq!(loaded[2].tool_call_id.as_deref(), Some("c1"));
        // Reasoning survives with the turn it belongs to, and only that turn:
        // a thinking model is sent it back or refuses the next request.
        assert_eq!(loaded[1].reasoning.as_deref(), Some("weighing it"));
        assert!(loaded[0].reasoning.is_none());
    }

    #[tokio::test]
    async fn agent_transitions_round_trip_as_system_history_without_user_content() {
        use crate::agent::{AgentCapabilitySnapshot, AgentTransition};
        use crate::store::{HistoryEntry, Message, Role};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        let transition = AgentTransition::new(
            AgentCapabilitySnapshot::new(
                "plan",
                vec!["write_file".to_string(), "read_file".to_string()],
            ),
            AgentCapabilitySnapshot::new("build", vec!["write_file".to_string()]),
        );
        store
            .save_message(
                "session",
                Message {
                    role: Role::User,
                    content: "the original request".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        store
            .save_agent_transition("session", transition.clone())
            .await
            .unwrap();

        assert_eq!(
            store.load_entries("session").await.unwrap(),
            vec![
                HistoryEntry::Message(Message {
                    role: Role::User,
                    content: "the original request".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                }),
                HistoryEntry::AgentTransition { transition },
            ]
        );
        let history = store.load_history("session").await.unwrap();
        assert_eq!(history[1].role, Role::System);
        assert!(
            history[1]
                .content
                .contains("not user-authored transcript content")
        );
    }

    #[tokio::test]
    async fn corrupt_agent_transition_is_rejected_without_poisoning_other_sessions() {
        use crate::agent::{AgentCapabilitySnapshot, AgentTransition};
        use crate::store::{HistoryError, Message, Role};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        store
            .save_agent_transition(
                "bad",
                AgentTransition::new(
                    AgentCapabilitySnapshot::new("plan", vec!["read_file".to_string()]),
                    AgentCapabilitySnapshot::new("build", vec!["write_file".to_string()]),
                ),
            )
            .await
            .unwrap();
        sqlx::query(
            "UPDATE messages SET agent_transition_json = ? WHERE session_id = ? AND entry_kind = 'agent_transition'",
        )
        .bind(r#"{"before":{"agent":"plan","tools":["write_file","read_file"]},"after":{"agent":"build","tools":[]}}"#)
        .bind("bad")
        .execute(&store.pool)
        .await
        .unwrap();

        let error = store.load_entries("bad").await.unwrap_err();
        assert!(matches!(error, HistoryError::InvalidTransition { .. }));

        store
            .save_message(
                "good",
                Message {
                    role: Role::User,
                    content: "still usable".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.load_history("good").await.unwrap()[0].content,
            "still usable"
        );
    }

    #[tokio::test]
    async fn tool_outcome_round_trips_as_ui_metadata() {
        use crate::store::{Message, Role, ToolOutcome};

        let store = SqliteStore::connect(":memory:").await.unwrap();
        store
            .save_message(
                "session",
                Message {
                    role: Role::Tool,
                    content: "permission denied".into(),
                    tool_call_id: Some("c1".into()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(ToolOutcome::Err),
                },
            )
            .await
            .unwrap();

        let entries = store.load_entries("session").await.unwrap();
        let crate::store::HistoryEntry::Message(message) = &entries[0] else {
            panic!("expected ordinary tool message");
        };
        assert_eq!(message.tool_status, Some(ToolOutcome::Err));
    }

    /// The two encodings must agree, which is what stops them drifting again.
    #[test]
    fn serde_encodes_roles_the_way_sqlx_stores_them() {
        use crate::store::Role;
        for (role, stored) in [
            (Role::System, "system"),
            (Role::User, "user"),
            (Role::Assistant, "assistant"),
            (Role::Tool, "tool"),
        ] {
            assert_eq!(
                serde_json::to_string(&role).unwrap(),
                format!("\"{stored}\"")
            );
        }
    }

    mod checkpoints {
        use super::super::SqliteStore;
        use crate::history::{Message, Role};
        use crate::providers::{ToolCall, ToolCallId};
        use crate::store::{HistoryStore, MessageId, ToolOutcome, assert_extends, msg_bytes};

        const SESSION: &str = "checkpoint-session";

        fn say(text: &str) -> Message {
            Message {
                role: Role::Assistant,
                ..user(text)
            }
        }

        fn user(text: &str) -> Message {
            Message {
                role: Role::User,
                content: text.to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            }
        }

        fn assistant_calling(text: &str, id: &str, name: &str) -> Message {
            Message {
                role: Role::Assistant,
                content: text.to_string(),
                tool_call_id: None,
                tool_calls: vec![ToolCall {
                    id: ToolCallId::from(id),
                    name: name.to_string(),
                    args: crate::providers::ToolCallArgs::Object("{}".to_string()),
                }],
                reasoning: None,
                tool_status: None,
            }
        }

        fn tool_result(id: &str, output: &str) -> Message {
            Message {
                role: Role::Tool,
                content: output.to_string(),
                tool_call_id: Some(id.to_string()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: Some(ToolOutcome::Ok),
            }
        }

        async fn seeded(path: &str) -> SqliteStore {
            let store = SqliteStore::connect(path).await.unwrap();
            store
                .save_messages(
                    SESSION,
                    &[
                        user("the original task"),
                        assistant_calling("reading", "c1", "read_file"),
                        tool_result("c1", "file contents"),
                        Message {
                            role: Role::Assistant,
                            content: "done reading".to_string(),
                            tool_call_id: None,
                            tool_calls: Vec::new(),
                            reasoning: Some("a long chain of thought".to_string()),
                            tool_status: None,
                        },
                    ],
                )
                .await
                .unwrap();
            store
        }

        #[tokio::test]
        async fn tool_result_lookup_is_session_scoped_and_uses_its_result_row_id() {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            let mut missing_call_id = tool_result("unused", "not a call result");
            missing_call_id.tool_call_id = None;
            store
                .save_messages(
                    "owner",
                    &[
                        assistant_calling("first call", "reused", "read_file"),
                        tool_result("reused", "old file text"),
                        assistant_calling("later call", "reused", "bash"),
                        tool_result("reused", "later shell text"),
                        user("not a tool result"),
                        missing_call_id,
                        tool_result("missing-call", "not a call result"),
                    ],
                )
                .await
                .unwrap();
            let entries = store.load_identified_entries("owner").await.unwrap();
            let first_result_id = entries[1].id;
            let later_result_id = entries[3].id;
            let user_id = entries[4].id;
            let missing_call_id = entries[5].id;
            let unmatched_call_id = entries[6].id;

            let first = store
                .load_tool_result("owner", first_result_id)
                .await
                .unwrap()
                .unwrap();
            let later = store
                .load_tool_result("owner", later_result_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.message.content, "old file text");
            assert_eq!(first.tool_name, "read_file");
            assert_eq!(later.message.content, "later shell text");
            assert_eq!(later.tool_name, "bash");
            assert!(
                store
                    .load_tool_result("other-session", first_result_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                store
                    .load_tool_result("owner", user_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                store
                    .load_tool_result("owner", missing_call_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                store
                    .load_tool_result("owner", unmatched_call_id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn session_filter_is_required_when_provider_call_ids_overlap() {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            store
                .save_messages(
                    "owner",
                    &[assistant_calling("owner call", "shared", "read_file")],
                )
                .await
                .unwrap();
            store
                .save_messages(
                    "other-session",
                    &[assistant_calling("other call", "shared", "bash")],
                )
                .await
                .unwrap();
            store
                .save_messages("owner", &[tool_result("shared", "owner-only text")])
                .await
                .unwrap();
            let owner_rows = store.load_identified_entries("owner").await.unwrap();
            let result_id = owner_rows[1].id;

            assert!(
                store
                    .load_tool_result("other-session", result_id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn a_session_without_a_checkpoint_reads_as_an_uncompacted_tail() {
            let store = seeded(":memory:").await;
            let compacted = store.load_compacted(SESSION).await.unwrap();

            assert!(compacted.checkpoint.is_none());
            assert!(compacted.pinned.is_empty());
            assert_eq!(compacted.tail.len(), 4);
            assert_eq!(compacted.durable_history_bytes, 215);
            assert_eq!(compacted.active_summary_covered_entries, None);
        }

        /// The naive tail predicate is `id > covers_through_id`, which includes
        /// summary rows: a checkpoint at id 5 covering through 2 is both the
        /// active checkpoint and a member of its own tail, and a superseded one
        /// rides along beside it. Both land in the request as prose stating the
        /// same work twice.
        #[tokio::test]
        async fn no_summary_reaches_the_tail_or_appears_twice() {
            let store = seeded(":memory:").await;
            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .expect("a complete history has a boundary");
            store
                .save_checkpoint(SESSION, boundary, "FIRST SUMMARY")
                .await
                .unwrap();
            store
                .save_messages(SESSION, &[user("more work")])
                .await
                .unwrap();
            let second = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .expect("a boundary after the first checkpoint");
            store
                .save_checkpoint(SESSION, second, "SECOND SUMMARY")
                .await
                .unwrap();

            let compacted = store.load_compacted(SESSION).await.unwrap();
            assert_eq!(compacted.durable_history_bytes, 256);
            assert_eq!(compacted.active_summary_covered_entries, Some(5));
            assert!(
                !compacted.tail.iter().any(|row| row.entry.is_summary()),
                "a summary reached the tail: {:?}",
                compacted.tail
            );

            let rendered = compacted.into_plain_messages();
            let summaries = rendered
                .iter()
                .filter(|message| message.content.ends_with("SUMMARY"))
                .count();
            assert_eq!(summaries, 1, "{rendered:?}");
            assert!(
                rendered.iter().any(|m| m.content == "SECOND SUMMARY"),
                "the active checkpoint must be the newest one: {rendered:?}"
            );
        }

        /// Without the `id DESC` tiebreak the choice between two summaries at
        /// the same boundary — which a retried compaction produces — is
        /// whatever SQLite returns.
        #[tokio::test]
        async fn two_checkpoints_at_one_boundary_select_the_newer_row() {
            let store = seeded(":memory:").await;
            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .unwrap();
            store
                .save_checkpoint(SESSION, boundary, "EARLIER")
                .await
                .unwrap();
            store
                .save_checkpoint(SESSION, boundary, "LATER")
                .await
                .unwrap();

            for _ in 0..5 {
                let compacted = store.load_compacted(SESSION).await.unwrap();
                assert_eq!(compacted.checkpoint.expect("a checkpoint").content, "LATER");
            }
        }

        /// The prompts a checkpoint pins live *below* the boundary, in
        /// the span the tail query excludes. A `load_compacted` that returned
        /// only the checkpoint and the tail could not produce them at all, and
        /// the opening task — the one message a session cannot re-derive —
        /// would be gone from every request after the first compaction.
        #[tokio::test]
        async fn the_opening_task_survives_a_checkpoint_that_covers_it() {
            let store = seeded(":memory:").await;
            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .unwrap();
            store
                .save_checkpoint(SESSION, boundary, "SUMMARY")
                .await
                .unwrap();

            let compacted = store.load_compacted(SESSION).await.unwrap();
            assert!(
                compacted
                    .pinned
                    .iter()
                    .any(|pin| pin.message.content == "the original task"),
                "pinned: {:?}",
                compacted.pinned
            );
            let rendered = compacted.into_plain_messages();
            let task = rendered
                .iter()
                .position(|m| m.content == "the original task")
                .expect("the opening task must be present");
            let summary = rendered
                .iter()
                .position(|m| m.content == "SUMMARY")
                .expect("the checkpoint must be present");
            assert!(
                task < summary,
                "the task must precede the summary of work done on it: {rendered:?}"
            );
        }

        /// A stale instruction presented as pinned reads as current direction.
        #[tokio::test]
        async fn a_covered_instruction_is_not_pinned_when_the_tail_has_a_newer_one() {
            let store = seeded(":memory:").await;
            store
                .save_messages(SESSION, &[user("second instruction")])
                .await
                .unwrap();
            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .unwrap();
            store
                .save_checkpoint(SESSION, boundary, "SUMMARY")
                .await
                .unwrap();
            store
                .save_messages(SESSION, &[user("third instruction")])
                .await
                .unwrap();

            let compacted = store.load_compacted(SESSION).await.unwrap();
            assert_eq!(compacted.pinned.len(), 1, "{:?}", compacted.pinned);
            assert_eq!(compacted.pinned[0].message.content, "the original task");
        }

        #[tokio::test]
        async fn one_checkpoint_keeps_its_pins_until_a_newer_prompt_reaches_the_tail() {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("history.db");
            let store = seeded(database.to_str().unwrap()).await;
            store
                .save_messages(SESSION, &[user("second instruction"), say("working")])
                .await
                .unwrap();
            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .unwrap();
            store
                .save_checkpoint(SESSION, boundary, "SUMMARY")
                .await
                .unwrap();
            store
                .save_messages(SESSION, &[say("still working")])
                .await
                .unwrap();
            let load = async || store.load_compacted(SESSION).await.unwrap();

            let before = load().await;
            let pinned: Vec<&str> = before
                .pinned
                .iter()
                .map(|pin| pin.message.content.as_str())
                .collect();
            assert_eq!(pinned, ["the original task", "second instruction"]);

            store
                .save_messages(SESSION, &[say("no new prompt")])
                .await
                .unwrap();
            let appended = load().await;
            assert_eq!(appended.checkpoint, before.checkpoint);
            assert_extends(
                &before.clone().into_plain_messages(),
                &appended.clone().into_plain_messages(),
                "an append without a prompt",
            );

            store
                .save_messages(SESSION, &[user("third instruction")])
                .await
                .unwrap();
            let shrunk = load().await;
            assert_eq!(shrunk.checkpoint, before.checkpoint);
            assert_eq!(shrunk.pinned, before.pinned[..1]);
            let mut expected = appended.into_plain_messages();
            expected.remove(1);
            assert_extends(
                &expected,
                &shrunk.clone().into_plain_messages(),
                "after the pin",
            );

            assert_eq!(
                msg_bytes(&load().await.into_plain_messages()),
                msg_bytes(&shrunk.into_plain_messages())
            );
        }

        /// A boundary inside a tool-call group opens the tail with a result
        /// whose call is gone, which providers reject outright.
        #[tokio::test]
        async fn a_boundary_never_splits_a_tool_call_group() {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            store
                .save_messages(
                    SESSION,
                    &[
                        user("task"),
                        assistant_calling("calling", "open", "bash"),
                        // No result for `open`: every boundary at or after the
                        // call is illegal, so the only legal one is the prompt.
                    ],
                )
                .await
                .unwrap();

            let boundary = store.checkpoint_boundary(SESSION, 0).await.unwrap();
            assert_eq!(
                boundary,
                Some(MessageId::from(1)),
                "the only complete prefix is the opening prompt"
            );
        }

        #[tokio::test]
        async fn a_cancelled_result_closes_its_group_for_boundary_purposes() {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            store
                .save_messages(
                    SESSION,
                    &[user("task"), assistant_calling("calling", "c9", "bash")],
                )
                .await
                .unwrap();
            store
                .finalize_interruption(
                    SESSION,
                    &[ToolCallId::from("c9")],
                    crate::store::InterruptionCause::UserCancellation,
                )
                .await
                .unwrap();

            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .expect("a cancelled result still completes the group");
            assert!(
                boundary > MessageId::from(2),
                "the boundary must be able to pass the closed group: {boundary:?}"
            );
        }

        #[tokio::test]
        async fn keep_recent_holds_the_newest_entries_out_of_every_summary() {
            let store = seeded(":memory:").await;
            let all = store.checkpoint_boundary(SESSION, 0).await.unwrap();
            let held = store.checkpoint_boundary(SESSION, 4).await.unwrap();
            assert!(all.is_some());
            assert_eq!(held, None, "four held entries out of four leaves nothing");
        }

        #[tokio::test]
        async fn durable_history_keeps_every_covered_row() {
            let store = seeded(":memory:").await;
            let before = store.load_entries(SESSION).await.unwrap().len();
            let boundary = store
                .checkpoint_boundary(SESSION, 0)
                .await
                .unwrap()
                .unwrap();
            store
                .save_checkpoint(SESSION, boundary, "SUMMARY")
                .await
                .unwrap();

            let after = store.load_entries(SESSION).await.unwrap();
            assert_eq!(
                after.iter().filter(|e| !e.is_summary()).count(),
                before,
                "a checkpoint must add, never replace"
            );
            // `load_history` is the durable view and must not carry the
            // summary: a request with both states the same work twice.
            let history = store.load_history(SESSION).await.unwrap();
            assert!(!history.iter().any(|m| m.content == "SUMMARY"));
        }

        #[tokio::test]
        async fn covered_call_ids_stop_at_the_boundary() {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            store
                .save_messages(
                    SESSION,
                    &[
                        user("task"),
                        assistant_calling("first", "old", "read_file"),
                        tool_result("old", "contents"),
                        assistant_calling("second", "new", "read_file"),
                        tool_result("new", "contents"),
                    ],
                )
                .await
                .unwrap();

            let covered = store
                .covered_tool_call_ids(SESSION, MessageId::from(3))
                .await
                .unwrap();
            assert!(covered.contains(&"old".to_string()), "{covered:?}");
            assert!(
                !covered.contains(&"new".to_string()),
                "a call the request still carries must keep its evidence: {covered:?}"
            );
        }

        /// The loader flattens entries and discards row ids, so a checkpoint
        /// that only works while the in-process `Vec` is still around is
        /// indistinguishable from one that works at all. This reopens the file.
        #[tokio::test]
        async fn a_checkpoint_reconstructs_identically_after_a_restart() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pluto.db");
            let path = path.to_str().unwrap();

            let before = {
                let store = seeded(path).await;
                let boundary = store
                    .checkpoint_boundary(SESSION, 0)
                    .await
                    .unwrap()
                    .unwrap();
                store
                    .save_checkpoint(SESSION, boundary, "SUMMARY OF THE WORK")
                    .await
                    .unwrap();
                store
                    .load_compacted(SESSION)
                    .await
                    .unwrap()
                    .into_plain_messages()
            };

            let reopened = SqliteStore::connect(path).await.unwrap();
            let after = reopened
                .load_compacted(SESSION)
                .await
                .unwrap()
                .into_plain_messages();

            assert_eq!(before, after);
            assert!(after.iter().any(|m| m.content == "SUMMARY OF THE WORK"));
            assert!(after.iter().any(|m| m.content == "the original task"));
        }

        /// A summary row whose coverage is missing can neither be applied nor
        /// safely ignored, so it is a typed error rather than a silent skip.
        #[tokio::test]
        async fn a_summary_without_coverage_is_rejected() {
            let store = SqliteStore::connect(":memory:").await.unwrap();
            sqlx::query(
                "INSERT INTO messages (session_id, role, content, entry_kind)
                 VALUES (?, 'system', 'orphan', 'summary')",
            )
            .bind(SESSION)
            .execute(&store.pool)
            .await
            .unwrap();

            let error = store.load_entries(SESSION).await.expect_err("must reject");
            assert!(error.to_string().contains("covers_through_id"), "{error}");
        }
    }
}
