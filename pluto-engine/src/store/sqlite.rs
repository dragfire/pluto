use async_trait::async_trait;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    types::Json,
};

use crate::{
    agent::AgentState,
    store::{HistoryStore, Message, Result, Role, SessionSummary, StoreError},
};

pub struct SqliteStore {
    pool: SqlitePool,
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
    #[allow(dead_code)]
    const SCHEMA_VERSION: i64 = 3;

    pub async fn connect(path: &str) -> Result<Self> {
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
                   reasoning TEXT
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

        Ok(())
    }
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn load_history(&self, session_id: &str) -> Result<Vec<Message>> {
        let rows: Vec<(Role, String, Option<String>, Option<String>, Option<String>)> =
            sqlx::query_as(
                "SELECT role, content, tool_call_id, tool_calls_json, reasoning
             FROM messages WHERE session_id = ? ORDER BY id",
            )
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?;

        rows.into_iter()
            .map(
                |(role, content, tool_call_id, tool_calls_json, reasoning)| {
                    let tool_calls = tool_calls_json
                        .map(|json| {
                            serde_json::from_str(&json).map_err(|source| {
                                StoreError::InvalidMessage {
                                    session_id: session_id.to_string(),
                                    source,
                                }
                            })
                        })
                        .transpose()?
                        .unwrap_or_default();
                    Ok(Message {
                        role,
                        content,
                        tool_call_id,
                        tool_calls,
                        reasoning,
                    })
                },
            )
            .collect()
    }

    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()> {
        sqlx::query(
            "INSERT INTO messages
             (role, session_id, tool_call_id, content, tool_calls_json, reasoning)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&msg.role)
        .bind(session_id)
        .bind(&msg.tool_call_id)
        .bind(&msg.content)
        .bind(if msg.tool_calls.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&msg.tool_calls).map_err(|source| {
                StoreError::Serialization {
                    kind: "tool calls",
                    source,
                }
            })?)
        })
        .bind(&msg.reasoning)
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
                serde_json::from_str(&row).map_err(|source| StoreError::InvalidState {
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

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        // The opening prompt comes from the session's lowest-id user message,
        // which is the request that started it; ordering is by highest id, the
        // most recent activity.
        let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT m.session_id,
                    COUNT(*),
                    (SELECT content FROM messages
                      WHERE session_id = m.session_id AND role = 'user'
                      ORDER BY id LIMIT 1)
               FROM messages m
              GROUP BY m.session_id
              ORDER BY MAX(m.id) DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|(id, messages, opening_prompt)| SessionSummary {
                id,
                messages: messages.max(0) as usize,
                opening_prompt: opening_prompt.unwrap_or_default(),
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
            },
            Message {
                role: Role::Tool,
                content: "output".into(),
                tool_call_id: Some("c1".into()),
                tool_calls: Vec::new(),
                reasoning: None,
            },
            Message {
                role: Role::System,
                content: "preamble".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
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
