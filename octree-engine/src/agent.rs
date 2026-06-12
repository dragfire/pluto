use std::sync::Arc;

use anyhow::Result;

use crate::providers::{LlmProviderRegistry, LlmResponse, ToolCall};
use crate::store::{HistoryStore, Message, Role};
use crate::tools::ToolRegistry;

#[derive(Debug, Clone, PartialEq)]
pub enum AgentState {
    AwaitingUser,
    Thinking,
    ExecutingTool { calls: Vec<ToolCall> },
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
                let provider = self
                    .llm_providers
                    .get(&self.active_provider_id)
                    .expect("Active provider not found in registry");
                let tool_schemas = self.tools.schemas();
                let response = provider.send_messages(&history, &tool_schemas).await?;
                match response {
                    LlmResponse::Text(text) => {
                        tracing::info!(response = %text, "LLM Response");
                        let msg = Message {
                            role: Role::Assistant,
                            content: text,
                            tool_call_id: None,
                        };
                        self.history_store.save_message(session_id, msg).await?;
                        AgentState::Finished
                    }
                    LlmResponse::ToolCalls(calls) => {
                        for call in &calls {
                            tracing::info!(tool = %call.name, args = %call.args, "Agent Tool Request");
                        }
                        AgentState::ExecutingTool { calls }
                    }
                }
            }
            AgentState::ExecutingTool { calls } => {
                tracing::debug!(count = calls.len(), "State: Executing Tools...");

                let futures = calls.iter().map(|call| {
                    let tool = self.tools.get(&call.name);
                    let name = call.name.clone();
                    let args = call.args.clone();
                    let id = call.id.clone();
                    async move {
                        let result = match tool {
                            Some(t) => match t.execute(&args).await {
                                Ok(output) => output,
                                Err(e) => format!("Tool Error: {}", e),
                            },
                            None => format!("Error: Unknown tool '{}'", name),
                        };
                        (id, name, result)
                    }
                });

                let results = futures::future::join_all(futures).await;

                for (id, name, result) in results {
                    let lines: Vec<&str> = result.lines().collect();
                    if let (Some(first), Some(last)) = (lines.first(), lines.last()) {
                        tracing::debug!(
                            tool = %name,
                            first_line = first,
                            last_line = last,
                            total_lines = lines.len(),
                            "Tool Result Preview"
                        );
                    } else {
                        tracing::debug!(tool = %name, "Tool returned empty result");
                    }

                    self.history_store
                        .save_message(
                            session_id,
                            Message {
                                role: Role::Tool,
                                content: result,
                                tool_call_id: Some(id),
                            },
                        )
                        .await?;
                }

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
