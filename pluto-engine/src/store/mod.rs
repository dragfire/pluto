pub mod sqlite;
pub use sqlite::SqliteStore;
use sqlx::prelude::FromRow;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::agent::AgentState;

#[derive(Debug, Default, Clone, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Assistant,
    System,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_call_id: Option<String>,
}

#[async_trait]
pub trait HistoryStore: Send + Sync {
    async fn load_history(&self, session_id: &str) -> Result<Vec<Message>>;
    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()>;
    async fn get_state(&self, session_id: &str) -> Result<AgentState>;
    async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()>;
}
