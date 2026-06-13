use anyhow::Result;
use async_trait::async_trait;
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    types::Json,
};

use crate::{
    agent::AgentState,
    store::{HistoryStore, Message},
};

pub struct SqliteStore {
    pool: SqlitePool,
}

impl SqliteStore {
    pub async fn connect(path: &str) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(10)
            .connect_with(options)
            .await?;

        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&pool)
            .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                   session_id TEXT NOT NULL,
                   role TEXT NOT NULL,
                   content TEXT NOT NULL,
                   tool_call_id TEXT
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

        Ok(Self { pool })
    }
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn load_history(&self, session_id: &str) -> Result<Vec<Message>> {
        let messages: Vec<Message> = sqlx::query_as("SELECT * FROM messages WHERE session_id = ?")
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?;

        Ok(messages)
    }

    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()> {
        sqlx::query(
            "INSERT INTO messages (role, session_id, tool_call_id, content) VALUES (?, ?, ?, ?)",
        )
        .bind(Json(&msg.role))
        .bind(&session_id)
        .bind(&msg.tool_call_id)
        .bind(&msg.content)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_state(&self, session_id: &str) -> Result<AgentState> {
        let row_opt = sqlx::query("SELECT state_json FROM agent_states WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row_opt
            .map(|row| {
                let Json(state): Json<AgentState> = row.get("state_json");
                state
            })
            .unwrap_or(AgentState::AwaitingUser))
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
}
