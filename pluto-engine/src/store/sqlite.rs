use async_trait::async_trait;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    types::Json,
};

use crate::{
    agent::{AgentCapabilitySnapshot, AgentState, AgentTransition, BudgetKind},
    providers::ToolCallId,
    store::{
        HistoryEntry, HistoryError, HistoryStore, InterruptionCause, Message, Result, Role,
        SessionSummary, ToolOutcome, WorkspaceKey,
    },
};

#[derive(Debug)]
pub(crate) struct SqliteStore {
    pool: SqlitePool,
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

impl SqliteStore {
    /// Current schema version. Bump on any breaking change to persisted shapes.
    /// v1: introduces `AgentState { Idle, AwaitingLlm, ExecutingTools, Faulted }`.
    /// v2: persists assistant tool calls alongside messages.
    /// v3: persists assistant reasoning, which a thinking-mode model requires
    /// to be replayed with the turn it belongs to.
    /// replacing the old `AwaitingUser`/`Finished` enum. Older rows cannot be
    /// deserialized into the new enum, so the `agent_states` table is wiped
    /// once on the first connect at v1.
    /// v6: binds a session to the workspace it ran in. Pre-v6 rows have no
    /// workspace and stay that way — the directory a past session used was
    /// never recorded and cannot be inferred.
    /// v7: persists accepted agent transitions as typed history entries.
    const SCHEMA_VERSION: i64 = 7;

    pub(crate) async fn connect(path: &str) -> Result<Self> {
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

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schema_meta (
                   key   TEXT PRIMARY KEY,
                   value TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                   session_id TEXT NOT NULL,
                   role TEXT NOT NULL,
                   content TEXT NOT NULL,
                   tool_call_id TEXT,
                   tool_calls_json TEXT,
                   reasoning TEXT,
                   tool_status TEXT,
                   entry_kind TEXT NOT NULL DEFAULT 'message',
                   interruption_cause TEXT,
                   agent_transition_json TEXT
            )",
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS agent_states (
                   session_id TEXT PRIMARY KEY,
                   state_json TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS sessions (
                   session_id TEXT PRIMARY KEY,
                   workspace  TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await?;

        sqlx::query("CREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id)")
            .execute(&pool)
            .await?;

        Self::run_migrations(&pool).await?;

        Ok(Self { pool })
    }

    /// Runs one-time, forward-only migrations gated by `schema_meta.version`.
    /// Each migration step bumps the recorded version; idempotent on re-connect
    /// because the recorded version short-circuits.
    async fn run_migrations(pool: &SqlitePool) -> Result<()> {
        let current: Option<String> =
            sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = 'version'")
                .fetch_optional(pool)
                .await?;
        let current: i64 = current.and_then(|v| v.parse().ok()).unwrap_or(0);

        if current < 1 {
            // v1: drop legacy agent_states rows (AwaitingUser/Finished) that
            // cannot deserialize into the new AgentState enum. Messages are
            // preserved — only FSM state is reset to Idle on next read.
            sqlx::query("DROP TABLE IF EXISTS agent_states")
                .execute(pool)
                .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS agent_states (
                       session_id TEXT PRIMARY KEY,
                       state_json TEXT NOT NULL
                )",
            )
            .execute(pool)
            .await?;
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', '1')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .execute(pool)
            .await?;
            tracing::info!(from = current, to = 1, "schema migration applied");
        }

        if current < 2 {
            let has_column: bool =
                sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'tool_calls_json'")
                    .fetch_one(pool)
                    .await?;
            if !has_column {
                sqlx::query("ALTER TABLE messages ADD COLUMN tool_calls_json TEXT")
                    .execute(pool)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', '2')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .execute(pool)
            .await?;
            tracing::info!(from = current.max(1), to = 2, "schema migration applied");
        }

        if current < 3 {
            // v3: `reasoning`, carrying what a thinking-mode model must be sent
            // back. Existing rows read as NULL, which is correct — a turn saved
            // before this column existed genuinely has no reasoning to replay.
            let has_column: bool = sqlx::query_scalar(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'reasoning'",
            )
            .fetch_one(pool)
            .await?;
            if !has_column {
                sqlx::query("ALTER TABLE messages ADD COLUMN reasoning TEXT")
                    .execute(pool)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', '3')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .execute(pool)
            .await?;
            tracing::info!(from = current.max(2), to = 3, "schema migration applied");
        }

        if current < 4 {
            let has_kind: bool = sqlx::query_scalar(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'entry_kind'",
            )
            .fetch_one(pool)
            .await?;
            if !has_kind {
                sqlx::query(
                    "ALTER TABLE messages ADD COLUMN entry_kind TEXT NOT NULL DEFAULT 'message'",
                )
                .execute(pool)
                .await?;
            }
            let has_cause: bool = sqlx::query_scalar(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'interruption_cause'",
            )
            .fetch_one(pool)
            .await?;
            if !has_cause {
                sqlx::query("ALTER TABLE messages ADD COLUMN interruption_cause TEXT")
                    .execute(pool)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind("4")
            .execute(pool)
            .await?;
            tracing::info!(from = current.max(3), to = 4, "schema migration applied");
        }

        if current < 5 {
            let has_status: bool = sqlx::query_scalar(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'tool_status'",
            )
            .fetch_one(pool)
            .await?;
            if !has_status {
                sqlx::query("ALTER TABLE messages ADD COLUMN tool_status TEXT")
                    .execute(pool)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind("5")
            .execute(pool)
            .await?;
            tracing::info!(from = current.max(4), to = 5, "schema migration applied");
        }

        if current < 6 {
            // The `sessions` table itself is created unconditionally on connect,
            // so this step only records that the version is now 6. There is
            // nothing to backfill: pre-v6 rows never recorded a directory, and
            // guessing one would attach a session to a workspace it never ran in.
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind("6")
            .execute(pool)
            .await?;
            tracing::info!(from = current.max(5), to = 6, "schema migration applied");
        }

        if current < 7 {
            let has_transition: bool = sqlx::query_scalar(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'agent_transition_json'",
            )
            .fetch_one(pool)
            .await?;
            if !has_transition {
                sqlx::query("ALTER TABLE messages ADD COLUMN agent_transition_json TEXT")
                    .execute(pool)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO schema_meta (key, value) VALUES ('version', ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(Self::SCHEMA_VERSION.to_string())
            .execute(pool)
            .await?;
            tracing::info!(from = current.max(6), to = 7, "schema migration applied");
        }

        Ok(())
    }
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        let rows: Vec<(
            Role,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
        )> =
            sqlx::query_as(
                "SELECT role, content, tool_call_id, tool_calls_json, reasoning, tool_status, entry_kind, interruption_cause, agent_transition_json
             FROM messages WHERE session_id = ? ORDER BY id",
            )
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?;

        rows.into_iter()
            .map(
                |(
                    role,
                    content,
                    tool_call_id,
                    tool_calls_json,
                    reasoning,
                    tool_status,
                    entry_kind,
                    interruption_cause,
                    agent_transition_json,
                )| {
                    let cause = || match interruption_cause.as_deref() {
                        Some("user_cancellation") => Ok(InterruptionCause::UserCancellation),
                        Some("process_ended") => Ok(InterruptionCause::ProcessEnded),
                        Some("budget_round_trips") => Ok(InterruptionCause::BudgetExhausted(
                            BudgetKind::ModelRequests,
                        )),
                        Some("budget_active_time") => {
                            Ok(InterruptionCause::BudgetExhausted(BudgetKind::ActiveTime))
                        }
                        Some("budget_total_tokens") => {
                            Ok(InterruptionCause::BudgetExhausted(BudgetKind::TotalTokens))
                        }
                        other => Err(HistoryError::InvalidEntry {
                            session_id: session_id.to_string(),
                            detail: format!("unknown interruption cause {other:?}"),
                        }),
                    };
                    if entry_kind == "turn_interrupted" {
                        return Ok(HistoryEntry::TurnInterrupted { cause: cause()? });
                    }
                    if entry_kind == "tool_cancelled" {
                        let id = tool_call_id.ok_or_else(|| HistoryError::InvalidEntry {
                            session_id: session_id.to_string(),
                            detail: "cancelled tool entry has no tool_call_id".to_string(),
                        })?;
                        return Ok(HistoryEntry::ToolCancelled {
                            tool_call_id: ToolCallId::new(id),
                            cause: cause()?,
                        });
                    }
                    if entry_kind == "agent_transition" {
                        let json = agent_transition_json.ok_or_else(|| {
                            HistoryError::InvalidTransition {
                                session_id: session_id.to_string(),
                                detail: "transition entry has no JSON payload".to_string(),
                            }
                        })?;
                        let dto: AgentTransitionDto =
                            serde_json::from_str(&json).map_err(|source| {
                                HistoryError::InvalidTransition {
                                    session_id: session_id.to_string(),
                                    detail: source.to_string(),
                                }
                            })?;
                        return dto
                            .into_domain(session_id)
                            .map(|transition| HistoryEntry::AgentTransition { transition });
                    }
                    if entry_kind != "message" {
                        return Err(HistoryError::InvalidEntry {
                            session_id: session_id.to_string(),
                            detail: format!("unknown entry kind {entry_kind:?}"),
                        });
                    }
                    let tool_calls = tool_calls_json
                        .map(|json| {
                            serde_json::from_str(&json).map_err(|source| {
                                HistoryError::InvalidMessage {
                                    session_id: session_id.to_string(),
                                    source,
                                }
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
                    Ok(HistoryEntry::Message(Message {
                        role,
                        content,
                        tool_call_id,
                        tool_calls,
                        reasoning,
                        tool_status,
                    }))
                },
            )
            .collect()
    }

    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()> {
        sqlx::query(
            "INSERT INTO messages
             (role, session_id, tool_call_id, content, tool_calls_json, reasoning, tool_status)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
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
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn save_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        for msg in messages {
            sqlx::query(
                "INSERT INTO messages
                 (role, session_id, tool_call_id, content, tool_calls_json, reasoning, tool_status)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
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
             (session_id, role, content, entry_kind, agent_transition_json)
             VALUES (?, 'system', '', 'agent_transition', ?)",
        )
        .bind(session_id)
        .bind(json)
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

        // These strings are on-disk data, not display text. The column is TEXT
        // and unconstrained, so new variants need no migration — but a rename
        // would orphan every row already written with the old spelling.
        let cause_text = match cause {
            InterruptionCause::UserCancellation => "user_cancellation",
            InterruptionCause::ProcessEnded => "process_ended",
            InterruptionCause::BudgetExhausted(BudgetKind::ModelRequests) => "budget_round_trips",
            InterruptionCause::BudgetExhausted(BudgetKind::ActiveTime) => "budget_active_time",
            InterruptionCause::BudgetExhausted(BudgetKind::TotalTokens) => "budget_total_tokens",
        };
        let mut cancelled = Vec::new();
        for id in unresolved {
            let has_result: bool = sqlx::query_scalar(
                "SELECT COUNT(*) > 0 FROM messages
                 WHERE session_id = ? AND tool_call_id = ?
                   AND (role = 'tool' OR entry_kind = 'tool_cancelled')",
            )
            .bind(session_id)
            .bind(id.as_str())
            .fetch_one(&mut *tx)
            .await?;
            if !has_result {
                sqlx::query(
                    "INSERT INTO messages
                     (session_id, role, content, tool_call_id, entry_kind, interruption_cause)
                     VALUES (?, 'tool', '', ?, 'tool_cancelled', ?)",
                )
                .bind(session_id)
                .bind(id.as_str())
                .bind(cause_text)
                .execute(&mut *tx)
                .await?;
                cancelled.push(id.clone());
            }
        }
        sqlx::query(
            "INSERT INTO messages
             (session_id, role, content, entry_kind, interruption_cause)
             VALUES (?, 'system', '', 'turn_interrupted', ?)",
        )
        .bind(session_id)
        .bind(cause_text)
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
        // LEFT JOIN, so a session whose workspace was never recorded — every
        // row written before v6 — still lists, with `workspace` as NULL.
        let rows: Vec<(String, i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT m.session_id,
                    COUNT(*),
                    (SELECT content FROM messages
                      WHERE session_id = m.session_id AND role = 'user'
                      ORDER BY id LIMIT 1),
                    (SELECT workspace FROM sessions WHERE session_id = m.session_id)
               FROM messages m
              GROUP BY m.session_id
              ORDER BY MAX(m.id) DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|(id, messages, opening_prompt, workspace)| SessionSummary {
                id,
                messages: messages.max(0) as usize,
                opening_prompt: opening_prompt.unwrap_or_default(),
                workspace: workspace.map(WorkspaceKey::from),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::SqliteStore;
    use crate::agent::AgentState;
    use crate::store::HistoryStore;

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

    /// Upgrading an existing database must not orphan what is already in it.
    /// The store is opened against a database rewound to look like v5 —
    /// sessions and the v7 transition column are absent — which is what a
    /// user's old database looks like on the first launch after this change.
    #[tokio::test]
    async fn a_pre_v6_database_upgrades_and_keeps_its_sessions_listable() {
        use crate::store::{Message, Role, WorkspaceKey};
        use std::path::Path;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let path = path.to_str().unwrap();

        let store = SqliteStore::connect(path).await.unwrap();
        store
            .save_message(
                "old",
                Message {
                    role: Role::User,
                    content: "from before the upgrade".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        sqlx::query("DROP TABLE sessions")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE messages DROP COLUMN agent_transition_json")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE schema_meta SET value = '5' WHERE key = 'version'")
            .execute(&store.pool)
            .await
            .unwrap();
        drop(store);

        let store = SqliteStore::connect(path).await.unwrap();

        let version: String =
            sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = 'version'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(version, SqliteStore::SCHEMA_VERSION.to_string());
        let has_transition: bool = sqlx::query_scalar(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('messages') WHERE name = 'agent_transition_json'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert!(has_transition);

        let sessions = store.list_sessions().await.unwrap();
        let old = sessions.iter().find(|it| it.id == "old").expect("listable");
        assert_eq!(old.messages, 1);
        assert_eq!(
            old.workspace, None,
            "a pre-v6 session has no workspace and must not be given one"
        );

        // And the new table works on the upgraded database.
        let workspace = WorkspaceKey::new(Path::new("/projects/pluto"));
        store.register_session("new", &workspace).await.unwrap();
        store
            .save_message(
                "new",
                Message {
                    role: Role::User,
                    content: "after".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let sessions = store.list_sessions().await.unwrap();
        let new = sessions.iter().find(|it| it.id == "new").unwrap();
        assert_eq!(new.workspace, Some(workspace));
    }

    #[tokio::test]
    async fn a_v6_database_adds_transition_storage_without_rewriting_history() {
        use crate::store::{Message, Role};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v6.db").display().to_string();
        {
            let store = SqliteStore::connect(&path).await.unwrap();
            store
                .save_message(
                    "session",
                    Message {
                        role: Role::User,
                        content: "preserve this".to_string(),
                        tool_call_id: None,
                        tool_calls: Vec::new(),
                        reasoning: None,
                        tool_status: None,
                    },
                )
                .await
                .unwrap();
            sqlx::query("ALTER TABLE messages DROP COLUMN agent_transition_json")
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE schema_meta SET value = '6' WHERE key = 'version'")
                .execute(&store.pool)
                .await
                .unwrap();
        }

        let store = SqliteStore::connect(&path).await.unwrap();
        let version: String =
            sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = 'version'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(version, "7");
        let entries = store.load_entries("session").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].clone().into_message().content, "preserve this");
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

    /// A store written before the `reasoning` column existed must open and read
    /// back, with its old rows reporting no reasoning rather than failing.
    #[tokio::test]
    async fn a_pre_reasoning_store_migrates_and_reads_its_old_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db").display().to_string();
        {
            let store = SqliteStore::connect(&path).await.unwrap();
            sqlx::query("ALTER TABLE messages DROP COLUMN reasoning")
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE schema_meta SET value = '2' WHERE key = 'version'")
                .execute(&store.pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO messages (role, session_id, content) VALUES ('user', 's', 'old')",
            )
            .execute(&store.pool)
            .await
            .unwrap();
        }

        let store = SqliteStore::connect(&path).await.unwrap();
        let loaded = store.load_history("s").await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content, "old");
        assert!(loaded[0].reasoning.is_none());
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
}
