//! Translate Pluto's frontend-neutral events into ACP session updates.
//!
//! The engine deliberately does not know about ACP request/notification types.
//! Keeping this translation here also makes the protocol's lifecycle visible:
//! every tool call is announced before its progress and terminal updates, and
//! every approval is resolved against the retained call id and arguments.

use std::collections::HashSet;
use std::sync::Arc;

use agent_client_protocol::Error as AcpError;
use agent_client_protocol::schema::v1::{
    ContentBlock, ContentChunk, MessageId, SessionId, SessionNotification, SessionUpdate,
    TextContent, ToolCall as AcpToolCall, ToolCallContent, ToolCallId as AcpToolCallId,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, UsageUpdate,
};
use pluto_engine::agent::{AgentEvent, ApprovalCall, BudgetKind, ToolStatus};
use pluto_engine::history::{HistoryEntry, Message, Role, ToolOutcome};
use pluto_engine::providers::ToolCall;
use tokio::sync::mpsc;

use crate::session::{SessionRuntime, TurnEnd};

/// The live event forwarder owns no engine state beyond the session handle.
/// Keeping message ids here gives streaming chunks stable ACP identity without
/// making ACP identifiers part of the engine event contract.
#[derive(Debug)]
pub struct EventForwarder {
    session: Arc<SessionRuntime>,
    assistant_message_id: MessageId,
    thought_message_id: MessageId,
    announced_tools: HashSet<String>,
}

impl EventForwarder {
    pub fn new(session: Arc<SessionRuntime>) -> Self {
        Self {
            session,
            assistant_message_id: fresh_message_id(),
            thought_message_id: fresh_message_id(),
            announced_tools: HashSet::new(),
        }
    }

    pub async fn run(mut self, mut events: mpsc::Receiver<AgentEvent>) {
        let shutdown = self.session.shutdown_token();
        loop {
            let event = tokio::select! {
                _ = shutdown.cancelled() => return,
                event = events.recv() => event,
            };
            let Some(event) = event else {
                // A healthy engine sends a terminal event before its event
                // channel is closed. Treat an early close as a fault so a
                // pending prompt cannot wait forever on a transport symptom.
                self.session
                    .fail_active_turn("agent event stream ended before the turn completed")
                    .await;
                return;
            };
            if let Err(error) = self.handle_event(event).await {
                tracing::warn!(
                    session_id = %self.session.session_id(),
                    %error,
                    "ACP event forwarding failed"
                );
                self.session
                    .fail_active_turn(format!("ACP event forwarding failed: {error}"))
                    .await;
                return;
            }
        }
    }

    async fn handle_event(&mut self, event: AgentEvent) -> Result<(), AcpError> {
        match event {
            AgentEvent::TextChunk(text) => {
                self.send_text(SessionUpdate::AgentMessageChunk(
                    self.chunk(text, self.assistant_message_id.clone()),
                ))
                .await
            }
            AgentEvent::ReasoningChunk(text) => {
                self.send_text(SessionUpdate::AgentThoughtChunk(
                    self.chunk(text, self.thought_message_id.clone()),
                ))
                .await
            }
            // A draft has no stable call id, complete arguments, approval, or
            // execution meaning. ACP's tool lifecycle cannot represent it
            // without inventing a tool call that never ran, so this remains a
            // TUI-only liveness receipt until `ToolStarted` announces the real
            // call.
            AgentEvent::ToolCallPreparing { .. } => Ok(()),
            AgentEvent::ApprovalRequested { request_id, calls } => {
                for call in calls {
                    if self.announced_tools.insert(call.id.clone()) {
                        self.send_tool_call(&call, ToolCallStatus::Pending).await?;
                    }
                    self.session
                        .spawn_permission(request_id.clone(), call)
                        .await?;
                }
                Ok(())
            }
            AgentEvent::ToolBatch { calls } => {
                for call in calls {
                    if self.announced_tools.insert(call.id.clone()) {
                        let tool_call = AcpToolCall::new(AcpToolCallId::new(call.id), call.name)
                            .status(ToolCallStatus::Pending);
                        self.send_update(SessionUpdate::ToolCall(tool_call)).await?;
                    }
                }
                Ok(())
            }
            AgentEvent::ToolStarted { id, name, args } => {
                let update = ToolCallUpdate::new(
                    AcpToolCallId::new(id),
                    ToolCallUpdateFields::new()
                        .title(name)
                        .status(ToolCallStatus::InProgress)
                        .raw_input(parse_tool_args(&args)),
                );
                self.send_update(SessionUpdate::ToolCallUpdate(update))
                    .await
            }
            AgentEvent::ToolResult {
                id,
                name,
                output,
                status,
            } => {
                let status = match status {
                    ToolStatus::Ok => ToolCallStatus::Completed,
                    ToolStatus::Err | ToolStatus::Cancelled => ToolCallStatus::Failed,
                };
                let update = ToolCallUpdate::new(
                    AcpToolCallId::new(id),
                    ToolCallUpdateFields::new()
                        .title(name)
                        .status(status)
                        .content(vec![ToolCallContent::from(ContentBlock::Text(
                            TextContent::new(output.clone()),
                        ))])
                        .raw_output(serde_json::Value::String(output)),
                );
                self.send_update(SessionUpdate::ToolCallUpdate(update))
                    .await
            }
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
                // ACP's `UsageUpdate` carries one number against the context
                // window, and cached input already counts toward that window —
                // it is a billing discount, not a smaller request. Reporting it
                // separately here would need a protocol field that does not
                // exist, so it is deliberately dropped rather than folded in
                // somewhere it would distort the total.
                cached_input_tokens: _,
                cache_write_tokens: _,
            } => {
                // `UsageUpdate::used` is occupancy — "tokens currently in
                // context" — not a running total. Accumulating makes the meter
                // read past the window size after a few requests and never
                // falls after a compaction. Occupancy right after a response is
                // the prompt that was sent plus the completion now appended to
                // it, which is what the next request carries. Cumulative
                // accounting has its own field on this message (`cost`) and is
                // not a token count.
                self.send_update(SessionUpdate::UsageUpdate(UsageUpdate::new(
                    input_tokens.saturating_add(output_tokens),
                    u64::from(self.session.context_tokens()),
                )))
                .await
            }
            AgentEvent::AuxiliaryUsage { usage: Some(usage) } => {
                self.send_notice(format!(
                    "Context summary usage: {} input tokens, {} output tokens \
                     ({} cached input, {} cache writes)",
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_input_tokens,
                    usage.cache_write_tokens,
                ))
                .await
            }
            AgentEvent::AuxiliaryUsage { usage: None } | AgentEvent::ContextSnapshot(_) => Ok(()),
            AgentEvent::BudgetWarning(warning) => {
                self.send_notice(format!("Budget warning: {warning:?}"))
                    .await
            }
            AgentEvent::BudgetExhausted { kind, limit, usage } => {
                self.send_notice(format!(
                    "Budget exhausted: {} (limit {limit}, usage {usage:?})",
                    kind.label()
                ))
                .await?;
                self.end_turn(TurnEnd::Stop(budget_stop_reason(kind))).await;
                Ok(())
            }
            AgentEvent::PromptTurnComplete { response: _ } => {
                self.end_turn(TurnEnd::Stop(
                    agent_client_protocol::schema::v1::StopReason::EndTurn,
                ))
                .await;
                Ok(())
            }
            AgentEvent::PromptTurnCancelled => {
                self.end_turn(TurnEnd::Stop(
                    agent_client_protocol::schema::v1::StopReason::Cancelled,
                ))
                .await;
                Ok(())
            }
            AgentEvent::SteerQueued { id } => {
                self.send_notice(format!("Prompt steering {} queued", id.as_str()))
                    .await
            }
            AgentEvent::SteerApplied { id } => {
                self.send_notice(format!("Prompt steering {} applied", id.as_str()))
                    .await
            }
            AgentEvent::SteerRejected { id, reason } => {
                self.send_notice(format!(
                    "Prompt steering {} rejected: {reason:?}",
                    id.as_str()
                ))
                .await
            }
            AgentEvent::ModelSwitchAccepted {
                id,
                reasoning_effort,
                ..
            } => {
                self.send_notice(format!(
                    "Model switched to {id}{}",
                    reasoning_effort
                        .map(|effort| format!(" ({})", effort.as_str()))
                        .unwrap_or_default()
                ))
                .await
            }
            AgentEvent::ModelSwitchRejected { id, reason } => {
                self.send_notice(format!("Model switch to {id} rejected: {reason}"))
                    .await
            }
            AgentEvent::AgentSwitchAccepted { agent } => {
                self.send_notice(format!("Agent switched to {agent}")).await
            }
            AgentEvent::AgentSwitchQueued { agent } => {
                self.send_notice(format!("Agent switch to {agent} queued"))
                    .await
            }
            AgentEvent::AgentSwitchRejected { agent, reason } => {
                self.send_notice(format!("Agent switch to {agent} rejected: {reason}"))
                    .await
            }
            // `Notice` is the terminal, reply-less outcome; a progress
            // message has its own variant and must leave the prompt slot live.
            AgentEvent::Notice(notice) => {
                self.send_notice(notice).await?;
                self.end_turn(TurnEnd::Stop(
                    agent_client_protocol::schema::v1::StopReason::EndTurn,
                ))
                .await;
                Ok(())
            }
            AgentEvent::Progress(progress) => self.send_notice(progress).await,
            // ACP has no pending-operation vocabulary short of a tool call, so
            // compaction travels as notices. Each is nonterminal and must leave
            // the prompt slot live, exactly like `Progress`.
            AgentEvent::ContextCompacting => {
                self.send_notice("Summarizing context…".to_string()).await
            }
            AgentEvent::ContextCompacted {
                reclaimed_bytes,
                covered_entries,
            } => {
                self.send_notice(format!(
                    "Context summarized: {covered_entries} earlier entries, \
                     {} KB reclaimed",
                    reclaimed_bytes / 1024
                ))
                .await
            }
            AgentEvent::ContextCompactionFailed {
                reason,
                elided,
                dropped,
            } => {
                self.send_notice(format!(
                    "Context summarization failed ({}); trimmed instead \
                     (elided {elided} tool results, dropped {dropped} messages)",
                    reason.message()
                ))
                .await
            }
            AgentEvent::Error(error) => {
                self.end_turn(TurnEnd::Fault(error)).await;
                Ok(())
            }
        }
    }

    fn chunk(&self, text: String, message_id: MessageId) -> ContentChunk {
        ContentChunk::new(ContentBlock::Text(TextContent::new(text))).message_id(message_id)
    }

    /// The one path every terminal outcome takes.
    ///
    /// Completing the turn and resetting the per-turn ids are one step: a turn
    /// that ends without releasing the prompt slot makes every later prompt
    /// fail as "already in progress", and one that keeps its message ids
    /// attributes the next turn's chunks to the finished one.
    async fn end_turn(&mut self, end: TurnEnd) {
        self.session.complete_turn(end).await;
        self.reset_turn_ids();
    }

    fn reset_turn_ids(&mut self) {
        self.assistant_message_id = fresh_message_id();
        self.thought_message_id = fresh_message_id();
        self.announced_tools.clear();
    }

    async fn send_text(&self, update: SessionUpdate) -> Result<(), AcpError> {
        self.send_update(update).await
    }

    async fn send_notice(&self, text: String) -> Result<(), AcpError> {
        self.send_update(SessionUpdate::AgentMessageChunk(
            self.chunk(format!("[pluto] {text}"), self.assistant_message_id.clone()),
        ))
        .await
    }

    async fn send_tool_call(
        &self,
        call: &ApprovalCall,
        status: ToolCallStatus,
    ) -> Result<(), AcpError> {
        let tool_call = AcpToolCall::new(
            AcpToolCallId::new(call.id.clone()),
            format!("{} ({})", call.name, call.reason),
        )
        .status(status)
        .raw_input(parse_tool_args(&call.args));
        self.send_update(SessionUpdate::ToolCall(tool_call)).await
    }

    async fn send_update(&self, update: SessionUpdate) -> Result<(), AcpError> {
        self.session
            .connection()
            .send_notification(SessionNotification::new(
                SessionId::new(self.session.session_id().to_string()),
                update,
            ))
    }
}

/// Convert durable history to the same update vocabulary used by live turns.
/// `session/load` has no prompt response body, so replay is represented by
/// notifications in insertion order before the load response is sent.
pub(crate) fn history_entry_updates(entry: HistoryEntry) -> Vec<SessionUpdate> {
    match entry {
        HistoryEntry::Message(message) => message_updates(message),
        HistoryEntry::ToolCancelled {
            tool_call_id,
            cause,
        } => vec![tool_result_update(
            tool_call_id.as_str(),
            "tool",
            cause.tool_result(),
            ToolOutcome::Cancelled,
        )],
        HistoryEntry::TurnInterrupted { cause } => {
            vec![history_text_chunk(format!(
                "[pluto] {}",
                cause.annotation()
            ))]
        }
        HistoryEntry::AgentTransition { transition } => vec![history_text_chunk(format!(
            "[pluto] Agent changed from {} (tools: {}) to {} (tools: {})",
            transition.before.agent,
            display_tools(&transition.before.tools),
            transition.after.agent,
            display_tools(&transition.after.tools),
        ))],
        HistoryEntry::Summary { .. } => {
            vec![history_text_chunk("[pluto] Context summarized".to_string())]
        }
    }
}

fn display_tools(tools: &[String]) -> String {
    if tools.is_empty() {
        "(none)".to_string()
    } else {
        tools.join(", ")
    }
}

fn message_updates(message: Message) -> Vec<SessionUpdate> {
    let mut updates = Vec::new();
    match message.role {
        Role::User => {
            if !message.content.is_empty() {
                updates.push(history_user_chunk(message.content));
            }
        }
        Role::Assistant => {
            if let Some(reasoning) = message.reasoning
                && !reasoning.is_empty()
            {
                updates.push(history_thought_chunk(reasoning));
            }
            if !message.content.is_empty() {
                updates.push(history_text_chunk(message.content));
            }
            for call in message.tool_calls {
                updates.push(history_tool_call(&call));
            }
        }
        Role::Tool => {
            if let Some(tool_call_id) = message.tool_call_id {
                updates.push(tool_result_update(
                    &tool_call_id,
                    "tool",
                    &message.content,
                    message.tool_status.unwrap_or(ToolOutcome::Ok),
                ));
            } else if !message.content.is_empty() {
                updates.push(history_text_chunk(message.content));
            }
        }
        Role::System => {
            if !message.content.is_empty() {
                updates.push(history_text_chunk(format!("[pluto] {}", message.content)));
            }
        }
    }
    updates
}

fn history_user_chunk(text: String) -> SessionUpdate {
    SessionUpdate::UserMessageChunk(history_chunk(text, fresh_message_id()))
}

fn history_thought_chunk(text: String) -> SessionUpdate {
    SessionUpdate::AgentThoughtChunk(history_chunk(text, fresh_message_id()))
}

fn history_text_chunk(text: String) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(history_chunk(text, fresh_message_id()))
}

fn history_chunk(text: String, message_id: MessageId) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text))).message_id(message_id)
}

fn fresh_message_id() -> MessageId {
    MessageId::new(format!("pluto-{}", uuid::Uuid::new_v4()))
}

fn history_tool_call(call: &ToolCall) -> SessionUpdate {
    SessionUpdate::ToolCall(
        AcpToolCall::new(AcpToolCallId::new(call.id.as_str()), call.name.clone())
            .status(ToolCallStatus::Pending)
            .raw_input(parse_tool_args(call.args.raw())),
    )
}

fn tool_result_update(id: &str, name: &str, output: &str, outcome: ToolOutcome) -> SessionUpdate {
    let status = match outcome {
        ToolOutcome::Ok => ToolCallStatus::Completed,
        ToolOutcome::Err | ToolOutcome::Cancelled => ToolCallStatus::Failed,
    };
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        AcpToolCallId::new(id),
        ToolCallUpdateFields::new()
            .title(name)
            .status(status)
            .content(vec![ToolCallContent::from(ContentBlock::Text(
                TextContent::new(output),
            ))])
            .raw_output(serde_json::Value::String(output.to_string())),
    ))
}

fn parse_tool_args(args: &str) -> serde_json::Value {
    match serde_json::from_str(args) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(%error, "tool arguments were not valid JSON; preserving them as text");
            serde_json::Value::String(args.to_string())
        }
    }
}

fn budget_stop_reason(kind: BudgetKind) -> agent_client_protocol::schema::v1::StopReason {
    match kind {
        BudgetKind::ModelRequests => agent_client_protocol::schema::v1::StopReason::MaxTurnRequests,
        BudgetKind::TotalTokens => agent_client_protocol::schema::v1::StopReason::MaxTokens,
        // ACP has no active-time-specific reason; max turn requests is the
        // closest bounded-work reason and remains machine-readable as a stop.
        BudgetKind::ActiveTime => agent_client_protocol::schema::v1::StopReason::MaxTurnRequests,
        // Nor a futility reason. `Refusal` is the closest honest mapping — the
        // agent stopped without finishing and continuing unchanged would not
        // help — and unlike `MaxTurnRequests` it does not tell a client to
        // raise a limit that was never reached.
        BudgetKind::NoProgress => agent_client_protocol::schema::v1::StopReason::Refusal,
    }
}
