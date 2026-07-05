use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tracing::Instrument;

use crate::providers::{LlmProviderRegistry, StreamEvent, ToolCall};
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
    ToolStarted {
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
    },
    StreamUsage {
        input_tokens: u32,
        output_tokens: u32,
    },
    TurnComplete,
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
                                pending_tool_calls
                                    .get_or_insert_with(Vec::new)
                                    .append(&mut calls);
                            }
                            StreamEvent::Done {
                                stop_reason: _,
                                usage,
                            } => {
                                if let Some(u) = usage {
                                    let _ = self
                                        .emit(AgentEvent::StreamUsage {
                                            input_tokens: u.input_tokens,
                                            output_tokens: u.output_tokens,
                                        })
                                        .await;
                                }
                                break;
                            }
                            StreamEvent::Error(e) => {
                                self.emit(AgentEvent::Error(e)).await?;
                                break;
                            }
                            StreamEvent::ReasoningChunk(text) => {
                                self.emit(AgentEvent::ReasoningChunk(text)).await?;
                            }
                        },
                        Err(e) => {
                            self.emit(AgentEvent::Error(e.to_string())).await?;
                            break;
                        }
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
                } else {
                    AgentState::Finished
                }
            }
            AgentState::ExecutingTool { calls } => {
                tracing::debug!(count = calls.len(), "State: Executing Tools...");

                for call in &calls {
                    let start = Instant::now();
                    let span =
                        tracing::info_span!("tool_execute", tool = %call.name, tool_id = %call.id);
                    let _ = self
                        .emit(AgentEvent::ToolStarted {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            args: call.args.clone(),
                        })
                        .await;
                    let output = async {
                        tracing::info!(args = %call.args, "Starting tool execution");
                        let result = self.tools.execute_call(call, &self.execution_context).await;
                        let duration_ms = start.elapsed().as_millis();
                        let preview = format_preview(&result);
                        tracing::info!(duration_ms, output_preview = %preview, "Tool execution completed");

                        result
                    }
                    .instrument(span)
                    .await;

                    let _ = self
                        .emit(AgentEvent::ToolResult {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            output: output.clone(),
                        })
                        .await;

                    self.history_store
                        .save_message(
                            session_id,
                            Message {
                                role: Role::Tool,
                                content: output,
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
    #[tracing::instrument(skip(self), fields(session_id = %session_id))]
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

            if state == AgentState::Finished || state == AgentState::AwaitingUser {
                self.emit(AgentEvent::TurnComplete).await?;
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

fn format_preview(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    match lines.len() {
        ..2 => lines
            .first()
            .map(|line| line.to_string())
            .unwrap_or_default(),
        n => format!(
            "{}\n...[{} lines hidden] ...\n{}",
            lines[0],
            n - 2,
            lines[n - 1]
        ),
    }
}
