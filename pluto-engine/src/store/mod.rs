pub mod sqlite;
pub use sqlite::SqliteStore;
use sqlx::prelude::FromRow;

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::agent::AgentState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
    System,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Message {
    #[sqlx(json)]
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

pub struct MockDb {
    pub messages: Mutex<Vec<Message>>,
    pub states: Mutex<HashMap<String, AgentState>>,
}

#[async_trait]
impl HistoryStore for MockDb {
    async fn load_history(&self, _session_id: &str) -> Result<Vec<Message>> {
        Ok(self.messages.lock().unwrap().clone())
    }
    async fn save_message(&self, _session_id: &str, msg: Message) -> Result<()> {
        self.messages.lock().unwrap().push(msg);
        Ok(())
    }
    async fn get_state(&self, session_id: &str) -> Result<AgentState> {
        let states = self.states.lock().unwrap();
        Ok(states
            .get(session_id)
            .cloned()
            .unwrap_or(AgentState::AwaitingUser))
    }

    async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()> {
        self.states
            .lock()
            .unwrap()
            .insert(session_id.to_string(), state);
        Ok(())
    }
}
