use std::sync::Arc;

use anyhow::Result;

use crate::providers::{LlmProviderRegistry, LlmResponse};
use crate::store::{HistoryStore, Message, Role};
use crate::tools::ToolRegistry;

#[derive(Debug, Clone, PartialEq)]
pub enum AgentState {
    AwaitingUser,
    Thinking,
    ExecutingTool { name: String, args: String },
    Finished,
}

pub struct Agent<H: HistoryStore> {
    pub history_store: Arc<H>,
    pub llm_providers: LlmProviderRegistry,
    pub active_provider_id: String,
    pub tools: ToolRegistry,
}

impl<H: HistoryStore> Agent<H> {
    pub async fn step_agent(&self, session_id: &str) -> Result<AgentState> {
        let history = self.history_store.load_history(session_id).await?;
        let current_state = self.history_store.get_state(session_id).await?;
        
        let next_state = match current_state {
            AgentState::AwaitingUser => AgentState::AwaitingUser,
            AgentState::Thinking => {
                tracing::debug!("State: Thinking...");

                let mock_response = if history.len() < 3 {
                    LlmResponse::ToolCall {
                        name: "read_file".to_string(),
                        args: r#"{ "absolute_path": "octree-engine/Cargo.toml" }"#.to_string(),
                    }
                } else {
                    LlmResponse::Text("I have analyzed the RepoMap.".to_string())
                };

                match mock_response {
                    LlmResponse::Text(text) => {
                        let msg = Message {
                            role: Role::Assistant,
                            content: text,
                        };
                        self.history_store.save_message(session_id, msg).await?;
                        AgentState::Finished
                    }
                    LlmResponse::ToolCall { name, args } => {
                        tracing::info!(tool = %name, args = %args, "Agent Tool Request");
                        AgentState::ExecutingTool { name, args }
                    }
                }
            }
            AgentState::ExecutingTool { name, args } => {
                tracing::debug!(tool = %name, args = %args, "State: Executing Tool...");

                let tool_result = match self.tools.get(&name) {
                    Some(tool) => match tool.execute(&args).await {
                        Ok(output) => output,
                        Err(e) => format!("Tool Error: {}", e),
                    },
                    None => format!("Error: Unknown tool '{}'", name),
                };

                let lines: Vec<&str> = tool_result.lines().collect();
                if let (Some(first), Some(last)) = (lines.first(), lines.last()) {
                    tracing::debug!(
                        first_line = first,
                        last_line = last,
                        total_lines = lines.len(),
                        "Tool Result Preview"
                    );
                }

                self.history_store
                    .save_message(
                        session_id,
                        Message {
                            role: Role::Tool,
                            content: format!("Tool Result: {}", tool_result),
                        },
                    )
                    .await?;

                AgentState::Thinking
            }
            AgentState::Finished => AgentState::Finished,
        };

        self.history_store
            .update_state(session_id, next_state.clone())
            .await?;
        Ok(next_state)
    }

    pub async fn run_loop(&self, session_id: &str) -> Result<()> {
        tracing::info!("--- BOOTING THE AGENT LOOP ---");

        loop {
            let state = self.step_agent(session_id).await?;
            if state == AgentState::Finished {
                break;
            }
        }

        tracing::info!("--- ENGINE SHUT DOWN ---");

        Ok(())
    }
}
