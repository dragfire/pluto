use async_trait::async_trait;
use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    types::Json,
};

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use crate::{
    agent::{AgentCapabilitySnapshot, AgentState, AgentTransition},
    providers::{ToolCall, ToolCallId},
    store::{
        Checkpoint, CompactedHistory, GrantId, HistoryEntry, HistoryError, HistoryStore,
        IdentifiedHistoryEntry, InterruptionCause, Message, MessageId, Result, Role,
        SessionSummary, StoredGrant, ToolOutcome, WorkspaceKey,
    },
    tools::{ApprovalReason, GrantKey, GrantScope, PermissionRule},
};

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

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

        Ok(Self { pool })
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
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        Ok(self
            .load_identified(session_id)
            .await?
            .into_iter()
            .map(|(_, entry)| entry)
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
                | HistoryEntry::AgentTransition { .. } => Err(HistoryError::InvalidEntry {
                    session_id: session_id.to_string(),
                    detail: "checkpoint query decoded a non-summary entry".to_string(),
                }),
            })
            .transpose()?;

        let Some(checkpoint) = checkpoint else {
            let tail = self.load_entries(session_id).await?;
            let durable_history_bytes = tail.iter().map(crate::context::history_entry_bytes).sum();
            return Ok(CompactedHistory {
                checkpoint: None,
                pinned: Vec::new(),
                tail,
                durable_history_bytes,
                active_summary_covered_entries: None,
            });
        };

        // Summaries are excluded from both halves: the active one is returned
        // separately, and a superseded one is not conversation. Including them
        // in the tail would put the active checkpoint in its own tail.
        let (covered, tail): (Vec<_>, Vec<_>) = self
            .load_identified(session_id)
            .await?
            .into_iter()
            .filter(|(_, entry)| !entry.is_summary())
            .partition(|(id, _)| *id <= checkpoint.covers_through_id);

        let active_summary_covered_entries = Some(covered.len() as u64);
        let durable_history_bytes = covered
            .iter()
            .chain(tail.iter())
            .map(|(_, entry)| crate::context::history_entry_bytes(entry))
            .sum();

        let covered: Vec<Message> = covered
            .into_iter()
            .map(|(_, entry)| entry.into_message())
            .collect();
        let tail: Vec<HistoryEntry> = tail.into_iter().map(|(_, entry)| entry).collect();

        // The same definition the in-request trim uses, applied to the span the
        // checkpoint covers. Covered rows cannot collide with the tail by id,
        // so the only duplication worth avoiding is semantic: when the tail
        // already carries a user instruction, the newest *covered* one is no
        // longer current and pinning it presents stale direction as live.
        let mut pinned = crate::context::pinned_prompts(&covered, covered.len());
        if tail.iter().any(
            |entry| matches!(entry, HistoryEntry::Message(message) if message.role == Role::User),
        ) {
            pinned.truncate(1);
        }

        Ok(CompactedHistory {
            checkpoint: Some(checkpoint),
            pinned,
            tail,
            durable_history_bytes,
            active_summary_covered_entries,
        })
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
                HistoryEntry::TurnInterrupted { .. } | HistoryEntry::AgentTransition { .. } => {}
                HistoryEntry::Summary { .. } => continue,
            }
            // Recorded only where no call is outstanding, which is what keeps a
            // boundary from splitting a tool-call group and opening the tail
            // with a result whose call is gone.
            if index < ceiling && pending.is_empty() {
                boundary = Some(*id);
            }
        }
        Ok(boundary)
    }

    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()> {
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
        .bind(now_unix_millis())
        .execute(&self.pool)
        .await?;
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
        let mut tx = self.pool.begin().await?;
        let already_interrupted: bool = sqlx::query_scalar(
            "SELECT COALESCE((SELECT entry_kind = 'turn_interrupted'
                FROM messages WHERE session_id = ? ORDER BY id DESC LIMIT 1), 0)",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await?;
        if already_interrupted {
            tx.rollback().await?;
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
            .fetch_all(&mut *tx)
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
            .fetch_one(&mut *tx)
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
                .execute(&mut *tx)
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
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO agent_states (session_id, state_json) VALUES (?, ?)
             ON CONFLICT(session_id) DO UPDATE SET state_json = excluded.state_json",
        )
        .bind(session_id)
        .bind(Json(AgentState::Idle))
        .execute(&mut *tx)
        .await?;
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
                    "skipping an undecodable permission grant"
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

    fn encode(reason: ApprovalReason) -> &'static str {
        match reason {
            ApprovalReason::ExplicitHostRequest => Self::EXPLICIT_HOST_REQUEST,
            ApprovalReason::SandboxUnavailable => Self::SANDBOX_UNAVAILABLE,
            ApprovalReason::ExternalNetworkRequest => Self::EXTERNAL_NETWORK_REQUEST,
        }
    }

    fn decode(stored: &str) -> Result<ApprovalReason> {
        match stored {
            Self::EXPLICIT_HOST_REQUEST => Ok(ApprovalReason::ExplicitHostRequest),
            Self::SANDBOX_UNAVAILABLE => Ok(ApprovalReason::SandboxUnavailable),
            Self::EXTERNAL_NETWORK_REQUEST => Ok(ApprovalReason::ExternalNetworkRequest),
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
    /// migrated, so before it a fresh database sat at the process umask. A
    /// transcript quotes workspace source; another local user reading it for
    /// even the length of a migration is the bug this closes.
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
        assert_eq!(
            ApprovalReasonDto::encode(ApprovalReason::SandboxUnavailable),
            "sandbox_unavailable"
        );
        assert_eq!(
            ApprovalReasonDto::encode(ApprovalReason::ExplicitHostRequest),
            "explicit_host_request"
        );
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
        assert_eq!(versions, vec![1, 2, 3, 4]);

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
        assert_eq!(applied_count, 4);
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
        use crate::providers::ToolCallId;

        let store = SqliteStore::connect(":memory:").await.unwrap();
        let before = independent_clock_ms();

        store.save_message("s", plain_message("one")).await.unwrap();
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
                "agent_transition",
                "tool_cancelled",
                "turn_interrupted",
                "message",
                "summary"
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
        assert_eq!(versions, vec![1, 2, 3, 4]);

        let compacted = store.load_compacted("master-v3").await.unwrap();
        let checkpoint = compacted.checkpoint.as_ref().unwrap();
        assert_eq!(
            checkpoint.covers_through_id,
            MessageId::from(covers_through_id)
        );
        assert_eq!(checkpoint.content, "durable checkpoint summary");
        let messages = compacted.into_messages();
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
            |entry| matches!(entry, HistoryEntry::Message(message) if message.content == "written after upgrade")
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
    /// sqlx's — and they had drifted apart: rows written as `"User"` could not
    /// be decoded as `user`, so a whole session failed to load with
    /// `invalid value "\"User\"" for enum Role`.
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
        use crate::store::{HistoryEntry, HistoryStore, MessageId, ToolOutcome};

        const SESSION: &str = "checkpoint-session";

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
                !compacted.tail.iter().any(HistoryEntry::is_summary),
                "a summary reached the tail: {:?}",
                compacted.tail
            );

            let rendered = compacted.into_messages();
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

        /// The prompts `pinned_prompts` protects live *below* the boundary, in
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
                    .any(|message| message.content == "the original task"),
                "pinned: {:?}",
                compacted.pinned
            );
            let rendered = compacted.into_messages();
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
            assert_eq!(compacted.pinned[0].content, "the original task");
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
                store.load_compacted(SESSION).await.unwrap().into_messages()
            };

            let reopened = SqliteStore::connect(path).await.unwrap();
            let after = reopened
                .load_compacted(SESSION)
                .await
                .unwrap()
                .into_messages();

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
