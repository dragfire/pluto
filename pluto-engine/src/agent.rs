use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use serde::{Deserialize, Serialize};

use crate::providers::{LlmProviderRegistry, LlmResponse, StreamEvent, ToolCall};
use crate::store::{HistoryStore, Message, Role};
use crate::tools::{ExecutionContext, ToolRegistry};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentState {
    AwaitingUser,
    Thinking,
    ExecutingTool { calls: Vec<ToolCall> },
    Finished,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TextChunk(String),
    ReasoningChunk(String),
    ToolStarted { name: String, args: String },
    ToolResult { name: String, output: String },
    StateChanged(AgentState),
    Done,
    Error(String),
}

pub struct Agent<H: HistoryStore> {
    pub history_store: Arc<H>,
    pub llm_providers: LlmProviderRegistry,
    pub active_provider_id: String,
    pub tools: ToolRegistry,
    pub execution_context: ExecutionContext,
    pub event_tx: tokio::sync::mpsc::Sender<AgentEvent>,
}

impl<H: HistoryStore> Agent<H> {
    pub async fn emit(&self, event: AgentEvent) -> Result<()> {
        tracing::debug!("emit: {:?}", event);
        self.event_tx.send(event).await?;
        Ok(())
    }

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

                let mut events_stream = provider.stream(&history, &tool_schemas).await?;
                let mut pending_tool_calls: Option<Vec<ToolCall>> = None;
                let mut accumulated_text = String::new();

                while let Some(stream_event) = events_stream.next().await {
                    match stream_event {
                        Ok(event) => match event {
                            StreamEvent::TextChunk(text) => {
                                accumulated_text.push_str(&text);
                                self.emit(AgentEvent::TextChunk(text)).await?;
                            }
                            StreamEvent::ToolCalls(mut calls) => {
                                pending_tool_calls.get_or_insert_with(Vec::new).append(&mut calls);
                            }
                            StreamEvent::Done { stop_reason, usage } => {
                                self.emit(AgentEvent::Done).await?;
                                break;
                            }
                            StreamEvent::Error(e) => {
                                self.emit(AgentEvent::Error(e)).await?;
                                break;
                            }
                            _ => {}
                        },
                        Err(e) => {}
                    }
                }

                if !accumulated_text.is_empty() {
                    let msg = Message {
                        role: Role::Assistant,
                        content: accumulated_text.clone(),
                        tool_call_id: None,
                    };
                    self.history_store.save_message(session_id, msg).await?;
                }

                // 1. Check if we have native JSON calls
                if let Some(calls) = pending_tool_calls.filter(|c| !c.is_empty()) {
                    AgentState::ExecutingTool { calls }
                } 
                // 2. Fallback: Parse leaked XML from the text
                else if accumulated_text.contains("<longcat_arg_key>") {
                    // TODO: REMOVE LATER. Hack to support OpenRouter XML leaks.
                    tracing::warn!("Parsing leaked longcat XML tool calls from text!");
                    let mut extracted_calls = Vec::new();
                    
                    let mut current = accumulated_text.as_str();
                    while let Some(key_start) = current.find("<longcat_arg_key>") {
                        // Extract tool name heuristically (last word before the key)
                        let before_key = current[..key_start].trim();
                        let name = before_key.split_whitespace().last().unwrap_or("bash").to_string();
                        
                        let key_end = current.find("</longcat_arg_key>").unwrap_or(key_start);
                        let key = current[key_start + 17..key_end].trim();
                        
                        if let Some(val_start) = current.find("<longcat_arg_value>") {
                            let val_end = current.find("</longcat_arg_value>").unwrap_or(val_start);
                            let val = current[val_start + 19..val_end].trim();
                            
                            // Construct JSON arguments string
                            let mut args_json = serde_json::Map::new();
                            args_json.insert(key.to_string(), serde_json::Value::String(val.to_string()));
                            
                            extracted_calls.push(ToolCall {
                                id: format!("call_longcat_{}", extracted_calls.len()),
                                name,
                                args: serde_json::to_string(&args_json).unwrap_or_default(),
                            });
                            
                            current = &current[val_end + 20..];
                        } else {
                            break;
                        }
                    }
                    
                    if extracted_calls.is_empty() {
                        AgentState::Finished
                    } else {
                        AgentState::ExecutingTool { calls: extracted_calls }
                    }
                } 
                // 3. Otherwise, we are done
                else {
                    AgentState::Finished
                }

                // let response = provider.send_messages(&history, &tool_schemas).await?;
                // match response {
                //     LlmResponse::Text(text) => {
                //         tracing::info!(response = %text, "LLM Response");
                //         let msg = Message {
                //             role: Role::Assistant,
                //             content: text,
                //             tool_call_id: None,
                //         };
                //         self.history_store.save_message(session_id, msg).await?;
                //         AgentState::Finished
                //     }
                //     LlmResponse::ToolCalls(calls) => {
                //         for call in &calls {
                //             tracing::info!(tool = %call.name, args = %call.args, "Agent Tool Request");
                //         }
                //         AgentState::ExecutingTool { calls }
                //     }
                // }
            }
            AgentState::ExecutingTool { calls } => {
                tracing::debug!(count = calls.len(), "State: Executing Tools...");

                let futures = calls.iter().map(|call| async move {
                    let result = self.tools.execute_call(call, &self.execution_context).await;
                    (call, result)
                });
                let results = futures::future::join_all(futures).await;

                for (call, result) in results {
                    log_tool_preview(&call.name, &result);

                    self.history_store
                        .save_message(
                            session_id,
                            Message {
                                role: Role::Tool,
                                content: result,
                                tool_call_id: Some(call.id.clone()),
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

        const MAX_ITERATIONS: usize = 80;
        let mut iterations = 0;

        loop {
            if iterations >= MAX_ITERATIONS {
                tracing::warn!("Agent hit max iterations limit ({})", MAX_ITERATIONS);
                break;
            }
            let state = self.step_agent(session_id).await?;
            iterations += 1;
            
            let _ = self.emit(AgentEvent::StateChanged(state.clone())).await;

            if state == AgentState::Finished || state == AgentState::AwaitingUser {
                break;
            }
        }

        tracing::info!(
            "--- ENGINE SHUT DOWN (iterations: {}/{}) ---",
            iterations,
            MAX_ITERATIONS
        );

        Ok(())
    }
}

fn log_tool_preview(name: &str, output: &str) {
    let lines: Vec<&str> = output.lines().collect();
    if let (Some(first), Some(last)) = (lines.first(), lines.last()) {
        tracing::debug!(
            tool = name,
            first_line = first,
            last_line = last,
            total_lines = lines.len(),
            "Tool Result Preview"
        );
    } else {
        tracing::debug!(tool = name, "Tool returned empty result");
    }
}
