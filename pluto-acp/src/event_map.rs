//! Translate Pluto's frontend-neutral events into ACP session updates.
//!
//! The engine deliberately does not know about ACP request/notification types.
//! Keeping this translation here also makes the protocol's lifecycle visible:
//! every tool call is announced before its progress and terminal updates, and
//! every approval is resolved against the retained call id and arguments.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::Error as AcpError;
use agent_client_protocol::schema::v1::{
    ContentBlock, ContentChunk, MessageId, Meta, SessionId, SessionNotification, SessionUpdate,
    TextContent, ToolCall as AcpToolCall, ToolCallContent, ToolCallId as AcpToolCallId,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use pluto_engine::agent::{AgentEvent, ApprovalCall, BudgetKind, BudgetUsage, ToolStatus};
use pluto_engine::history::{
    HistoryEntry, IdentifiedHistoryEntry, Message, MessageId as EngineMessageId, Role,
    SubagentMode, SubagentRecordStatus, SubagentTerminalStatus, ToolCallOccurrence, ToolOutcome,
};
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCall;
use pluto_engine::skills::SKILL_TOOL_NAMES;
use pluto_engine::tools::subagent::{
    DelegateMode, SubagentEvent, SubagentOutcome, SubagentSnapshot, SubagentStatus,
};
use tokio::sync::mpsc;

use crate::external_files::ExternalCallFields;
use crate::session::{SessionRuntime, TurnEnd};
use crate::state::SubagentReplayEntry;

const MAX_CHILD_TEXT_BYTES: usize = 8 * 1024;
const MAX_CHILD_REASONING_BYTES: usize = 4 * 1024;
const MAX_CHILD_NOTICE_BYTES: usize = 4 * 1024;
const CHILD_TRUNCATION_MARKER: &str = "… earlier child content truncated …\n";

/// The live event forwarder owns no engine state beyond the session handle.
/// Keeping message ids here gives streaming chunks stable ACP identity without
/// making ACP identifiers part of the engine event contract.
#[derive(Debug)]
pub struct EventForwarder {
    session: Arc<SessionRuntime>,
    assistant_message_id: MessageId,
    thought_message_id: MessageId,
    announced_tools: HashSet<String>,
    root_calls: HashMap<String, AcpCallIdentity>,
    child_calls: HashMap<(SubagentId, String), AcpCallIdentity>,
    child_issuers: HashMap<SubagentId, EngineMessageId>,
    children: HashMap<SubagentId, ChildAttachment>,
    transport_failure_reported: AtomicBool,
}

#[derive(Clone, Debug)]
pub(crate) struct AcpCallIdentity {
    pub(crate) id: String,
    pub(crate) meta: Meta,
}

#[derive(Clone, Debug)]
struct ChildAttachment {
    ordinal: u16,
    parent: ToolCallOccurrence,
    model: String,
    run_title: String,
    run_status: ToolCallStatus,
    child_session_id: String,
    assistant_text: String,
    reasoning_text: String,
    notices: String,
    usage: BudgetUsage,
    final_report: Option<String>,
    final_payload: Option<serde_json::Value>,
}

impl EventForwarder {
    pub fn new(session: Arc<SessionRuntime>) -> Self {
        Self {
            session,
            assistant_message_id: fresh_message_id(),
            thought_message_id: fresh_message_id(),
            announced_tools: HashSet::new(),
            root_calls: HashMap::new(),
            child_calls: HashMap::new(),
            child_issuers: HashMap::new(),
            children: HashMap::new(),
            transport_failure_reported: AtomicBool::new(false),
        }
    }

    pub async fn run(mut self, mut events: mpsc::Receiver<AgentEvent>) {
        let stop = self.session.forwarder_stop_token();
        let mut forwarding_failed = false;
        loop {
            let event = tokio::select! {
                _ = stop.cancelled() => return,
                event = events.recv() => event,
            };
            let Some(event) = event else {
                // A healthy engine sends a terminal event before its event
                // channel is closed. Treat an early close as a fault so a
                // pending prompt cannot wait forever on a transport symptom.
                if !forwarding_failed {
                    self.session
                        .fail_active_turn("agent event stream ended before the turn completed")
                        .await;
                }
                return;
            };
            let turn_terminal = is_turn_terminal(&event);
            if let Err(error) = self.handle_event(event).await {
                tracing::warn!(
                    session_id = %self.session.session_id(),
                    %error,
                    "ACP event forwarding failed"
                );
                if !forwarding_failed {
                    self.fail_turn_and_cancel(format!("ACP event forwarding failed: {error}"))
                        .await;
                    forwarding_failed = true;
                }
            }
            if turn_terminal {
                forwarding_failed = false;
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
            AgentEvent::ApprovalRequested {
                request_id,
                issuing_message_id,
                calls,
            } => {
                for call in calls {
                    let identity = root_call_identity(issuing_message_id, &call.id);
                    self.root_calls.insert(call.id.clone(), identity.clone());
                    if self.announced_tools.insert(identity.id.clone()) {
                        self.send_tool_call(&call, &identity, ToolCallStatus::Pending)
                            .await?;
                    }
                    self.session
                        .spawn_permission(issuing_message_id, request_id.clone(), call, identity)
                        .await?;
                }
                Ok(())
            }
            AgentEvent::ToolBatch {
                issuing_message_id,
                calls,
            } => {
                for call in calls {
                    let identity = AcpCallIdentity {
                        id: root_call_id(issuing_message_id, &call.id),
                        meta: root_call_meta(issuing_message_id),
                    };
                    self.root_calls.insert(call.id.clone(), identity.clone());
                    if self.announced_tools.insert(identity.id.clone()) {
                        let tool_call = named_tool_call(identity.id.clone(), call.name)
                            .status(ToolCallStatus::Pending)
                            .meta(Some(identity.meta));
                        self.send_update(SessionUpdate::ToolCall(tool_call)).await?;
                    } else {
                        let update = ToolCallUpdate::new(
                            AcpToolCallId::new(identity.id),
                            ToolCallUpdateFields::new(),
                        )
                        .meta(Some(identity.meta));
                        self.send_update(SessionUpdate::ToolCallUpdate(update))
                            .await?;
                    }
                }
                Ok(())
            }
            AgentEvent::ToolStarted { id, name, args } => {
                let identity = self.root_calls.get(&id).cloned().unwrap_or_else(|| {
                    tracing::warn!(tool_call_id = %id, "ACP received a tool start without its batch issuer");
                    root_unissued_identity(&id)
                });
                let update = ToolCallUpdate::new(
                    AcpToolCallId::new(identity.id),
                    ToolCallUpdateFields::new()
                        .title(name)
                        .status(ToolCallStatus::InProgress)
                        .raw_input(parse_tool_args(&args)),
                )
                .meta(Some(identity.meta));
                self.send_update(SessionUpdate::ToolCallUpdate(update))
                    .await
            }
            AgentEvent::ToolResult {
                id,
                name,
                output,
                status,
            } => {
                let identity = self.root_calls.remove(&id).unwrap_or_else(|| {
                    tracing::warn!(tool_call_id = %id, "ACP received a tool result without its batch issuer");
                    root_unissued_identity(&id)
                });
                let status = match status {
                    ToolStatus::Ok => ToolCallStatus::Completed,
                    ToolStatus::Err | ToolStatus::Cancelled => ToolCallStatus::Failed,
                };
                let update = ToolCallUpdate::new(
                    AcpToolCallId::new(identity.id.clone()),
                    ToolCallUpdateFields::new()
                        .title(name)
                        .status(status)
                        .content(vec![ToolCallContent::from(ContentBlock::Text(
                            TextContent::new(output.clone()),
                        ))])
                        .raw_output(serde_json::Value::String(output)),
                )
                .meta(Some(identity.meta));
                self.announced_tools.remove(&identity.id);
                self.send_update(SessionUpdate::ToolCallUpdate(update))
                    .await
            }
            AgentEvent::Subagent { id, ordinal, event } => {
                self.handle_subagent_event(id, ordinal, *event).await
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
                    usage.cached_input_tokens.unwrap_or(0),
                    usage.cache_write_tokens,
                ))
                .await
            }
            AgentEvent::AuxiliaryUsage { usage: None }
            | AgentEvent::RequestUsageUnreported
            | AgentEvent::ContextSnapshot(_) => Ok(()),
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
            // Notices are message chunks only. Keeping these out of `end_turn`
            // leaves ACP's prompt slot live while the same root operation
            // waits for owned children and resumes the model.
            AgentEvent::ChildrenWaitStarted => {
                self.send_notice("Waiting for subagents".to_string()).await
            }
            AgentEvent::ChildrenWaitEnded => {
                self.send_notice("Finished waiting for subagents".to_string())
                    .await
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
            AgentEvent::Progress(progress) => self.send_fresh_progress_notice(progress).await,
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

    async fn handle_subagent_event(
        &mut self,
        id: SubagentId,
        ordinal: u16,
        event: SubagentEvent,
    ) -> Result<(), AcpError> {
        match event {
            SubagentEvent::Spawned {
                snapshot,
                occurrence,
                model,
                child_session_id,
            } => {
                let attachment = ChildAttachment {
                    ordinal,
                    parent: occurrence.clone(),
                    model: model.clone(),
                    run_title: child_run_title(&snapshot, &model),
                    run_status: acp_status(&snapshot.status),
                    child_session_id: child_session_id.clone(),
                    assistant_text: String::new(),
                    reasoning_text: String::new(),
                    notices: String::new(),
                    usage: BudgetUsage::default(),
                    final_report: None,
                    final_payload: None,
                };
                let mut parent_meta = root_call_meta(occurrence.issuing_message_id);
                set_pluto_field(
                    &mut parent_meta,
                    "subagentId",
                    serde_json::Value::String(id.to_string()),
                );
                let parent_id =
                    root_call_id(occurrence.issuing_message_id, occurrence.call_id.as_str());
                let parent_update =
                    ToolCallUpdate::new(AcpToolCallId::new(parent_id), ToolCallUpdateFields::new())
                        .meta(Some(parent_meta));
                self.send_update(SessionUpdate::ToolCallUpdate(parent_update))
                    .await?;

                let run_id = child_run_id(&id);
                let run_call = AcpToolCall::new(
                    AcpToolCallId::new(run_id.clone()),
                    attachment.run_title.clone(),
                )
                .status(attachment.run_status)
                .meta(Some(child_meta(&id, &attachment, None)));
                self.send_update(SessionUpdate::ToolCall(run_call)).await?;
                self.announced_tools.insert(run_id);
                self.children.insert(id, attachment);
                Ok(())
            }
            SubagentEvent::State(snapshot) => {
                let Some(attachment) = self.children.get_mut(&id) else {
                    tracing::debug!(subagent_id = %id, "ACP received child state before spawn metadata");
                    return Ok(());
                };
                if attachment.ordinal != ordinal {
                    tracing::warn!(subagent_id = %id, event_ordinal = ordinal, spawn_ordinal = attachment.ordinal, "ACP child ordinal changed within one lifecycle");
                }
                attachment.run_title = child_run_title(&snapshot, &attachment.model);
                attachment.run_status = acp_status(&snapshot.status);
                self.update_child_run(&id, None, None).await
            }
            SubagentEvent::Inner(inner) => self.handle_child_inner(id, *inner).await,
            SubagentEvent::Terminal {
                snapshot,
                outcome,
                usage,
            } => {
                self.session.cancel_child_permissions(&id).await;
                let (status, title) = {
                    let Some(attachment) = self.children.get_mut(&id) else {
                        tracing::debug!(subagent_id = %id, "ACP received child terminal before spawn metadata");
                        return Ok(());
                    };
                    attachment.usage = usage;
                    append_recent(
                        &mut attachment.notices,
                        &format!("\nTerminal status: {}", outcome.status),
                        MAX_CHILD_NOTICE_BYTES,
                    );
                    let payload = serde_json::json!({
                        "subagent_id": id.as_str(),
                        "ordinal": ordinal,
                        "child_session_id": attachment.child_session_id.as_str(),
                        "model": attachment.model.as_str(),
                        "outcome": &outcome,
                        "usage": usage_json(usage),
                    });
                    let summary = child_outcome_summary(&outcome, &attachment.assistant_text);
                    attachment.final_report = (!summary.is_empty()).then_some(summary);
                    attachment.final_payload = Some(payload);
                    (
                        terminal_tool_status(outcome.status),
                        child_run_title(&snapshot, &attachment.model),
                    )
                };
                self.update_child_run(&id, Some(status), Some(title))
                    .await?;
                self.forget_child_call_state(&id);
                self.children.remove(&id);
                self.announced_tools.remove(&child_run_id(&id));
                Ok(())
            }
            SubagentEvent::Cleanup(children) => {
                for child in children {
                    self.send_subagent_notice(
                        &id,
                        format!("child {} cleanup outcome: {:?}", child.id, child.outcome),
                    )
                    .await?;
                }
                Ok(())
            }
            SubagentEvent::ApprovalWithdrawn { request_id } => {
                self.session
                    .withdraw_child_permission(&id, &request_id)
                    .await;
                self.send_subagent_notice(&id, "approval request withdrawn".to_string())
                    .await
            }
            SubagentEvent::MessageRouted { request_id, text } => {
                self.send_subagent_notice(
                    &id,
                    format!("message {request_id} routed to child: {text}"),
                )
                .await
            }
            SubagentEvent::MessageRejected {
                request_id,
                text,
                reason,
            } => {
                self.send_subagent_notice(
                    &id,
                    format!("message {request_id} rejected ({reason:?}): {text}"),
                )
                .await
            }
        }
    }

    async fn handle_child_inner(
        &mut self,
        child_id: SubagentId,
        event: AgentEvent,
    ) -> Result<(), AcpError> {
        match event {
            AgentEvent::TextChunk(text) => {
                self.send_child_chunk(&child_id, text, false).await
            }
            AgentEvent::ReasoningChunk(text) => {
                self.send_child_chunk(&child_id, text, true).await
            }
            AgentEvent::ToolCallPreparing { .. }
            | AgentEvent::RequestUsageUnreported
            | AgentEvent::ContextSnapshot(_) => Ok(()),
            AgentEvent::ApprovalRequested {
                request_id,
                issuing_message_id,
                calls,
            } => {
                let attachment = self.child_attachment(&child_id)?.clone();
                let mut permission_calls = Vec::with_capacity(calls.len());
                for call in calls {
                    let identity = child_call_identity(
                        &child_id,
                        &attachment,
                        issuing_message_id,
                        &call.id,
                    );
                    let key = (child_id.clone(), call.id.clone());
                    self.child_calls.insert(key, identity.clone());
                    if self.announced_tools.insert(identity.id.clone()) {
                        self.send_tool_call(&call, &identity, ToolCallStatus::Pending)
                            .await?;
                    }
                    permission_calls.push((call, identity.id, identity.meta));
                }
                self.session
                    .spawn_child_permission(child_id, request_id, permission_calls)
                    .await
            }
            AgentEvent::ToolBatch {
                issuing_message_id,
                calls,
            } => {
                let attachment = self.child_attachment(&child_id)?.clone();
                self.child_issuers
                    .insert(child_id.clone(), issuing_message_id);
                if let Some(attachment) = self.children.get_mut(&child_id) {
                    attachment.usage.tool_calls = attachment
                        .usage
                        .tool_calls
                        .saturating_add(calls.len());
                }
                for call in calls {
                    let key = (child_id.clone(), call.id.clone());
                    let identity = AcpCallIdentity {
                        id: child_call_id(&child_id, issuing_message_id, &call.id),
                            meta: child_meta(&child_id, &attachment, Some(issuing_message_id)),
                    };
                    self.child_calls.insert(key, identity.clone());
                    if self.announced_tools.insert(identity.id.clone()) {
                        let tool_call = named_tool_call(identity.id.clone(), call.name)
                            .status(ToolCallStatus::Pending)
                            .meta(Some(identity.meta));
                        self.send_update(SessionUpdate::ToolCall(tool_call)).await?;
                    } else {
                        let update = ToolCallUpdate::new(
                            AcpToolCallId::new(identity.id),
                            ToolCallUpdateFields::new(),
                        )
                        .meta(Some(identity.meta));
                        self.send_update(SessionUpdate::ToolCallUpdate(update)).await?;
                    }
                }
                Ok(())
            }
            AgentEvent::ToolStarted { id, name, args } => {
                let identity = self.child_identity(&child_id, &id);
                let update = ToolCallUpdate::new(
                    AcpToolCallId::new(identity.id),
                    ToolCallUpdateFields::new()
                        .title(name)
                        .status(ToolCallStatus::InProgress)
                        .raw_input(parse_tool_args(&args)),
                )
                .meta(Some(identity.meta));
                self.send_update(SessionUpdate::ToolCallUpdate(update)).await
            }
            AgentEvent::ToolResult {
                id,
                name,
                output,
                status,
            } => {
                let identity = self.child_calls.remove(&(child_id.clone(), id.clone()))
                    .unwrap_or_else(|| self.child_identity(&child_id, &id));
                let status = match status {
                    ToolStatus::Ok => ToolCallStatus::Completed,
                    ToolStatus::Err | ToolStatus::Cancelled => ToolCallStatus::Failed,
                };
                let update = ToolCallUpdate::new(
                    AcpToolCallId::new(identity.id.clone()),
                    ToolCallUpdateFields::new()
                        .title(name)
                        .status(status)
                        .content(vec![ToolCallContent::from(ContentBlock::Text(
                            TextContent::new(output.clone()),
                        ))])
                        .raw_output(serde_json::Value::String(output)),
                )
                .meta(Some(identity.meta));
                self.announced_tools.remove(&identity.id);
                self.send_update(SessionUpdate::ToolCallUpdate(update)).await
            }
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cache_write_tokens,
            } => {
                let cached_input_tokens = cached_input_tokens.unwrap_or(0);
                if let Some(attachment) = self.children.get_mut(&child_id) {
                    attachment.usage.model_requests =
                        attachment.usage.model_requests.saturating_add(1);
                    attachment.usage.reported_input_tokens = attachment
                        .usage
                        .reported_input_tokens
                        .saturating_add(input_tokens);
                    attachment.usage.reported_output_tokens = attachment
                        .usage
                        .reported_output_tokens
                        .saturating_add(output_tokens);
                    attachment.usage.cached_input_tokens = attachment
                        .usage
                        .cached_input_tokens
                        .saturating_add(cached_input_tokens);
                    attachment.usage.cache_write_tokens = attachment
                        .usage
                        .cache_write_tokens
                        .saturating_add(cache_write_tokens);
                }
                self.send_subagent_notice(
                    &child_id,
                    format!(
                        "model usage: {input_tokens} input tokens ({cached_input_tokens} cached, {cache_write_tokens} cache writes), {output_tokens} output tokens"
                    ),
                )
                .await
            }
            AgentEvent::AuxiliaryUsage { usage: Some(usage) } => {
                self.send_subagent_notice(
                    &child_id,
                    format!(
                        "auxiliary usage: {} input tokens, {} output tokens",
                        usage.input_tokens, usage.output_tokens
                    ),
                )
                .await
            }
            AgentEvent::AuxiliaryUsage { usage: None } => Ok(()),
            AgentEvent::BudgetWarning(warning) => {
                self.send_subagent_notice(&child_id, format!("budget warning: {warning:?}"))
                    .await
            }
            AgentEvent::BudgetExhausted { kind, limit, usage } => {
                if let Some(attachment) = self.children.get_mut(&child_id) {
                    attachment.usage = usage;
                }
                self.send_subagent_notice(
                    &child_id,
                    format!(
                        "budget exhausted: {} (limit {limit}, usage {usage:?})",
                        kind.label()
                    ),
                )
                .await
            }
            AgentEvent::PromptTurnComplete { response: _ } => Ok(()),
            AgentEvent::PromptTurnCancelled => Ok(()),
            AgentEvent::ChildrenWaitStarted => {
                self.send_subagent_notice(&child_id, "waiting for subagents".to_string())
                    .await
            }
            AgentEvent::ChildrenWaitEnded => {
                self.send_subagent_notice(&child_id, "finished waiting for subagents".to_string())
                    .await
            }
            AgentEvent::SteerQueued { id } => self
                .send_subagent_notice(&child_id, format!("steering {} queued", id.as_str()))
                .await,
            AgentEvent::SteerApplied { id } => self
                .send_subagent_notice(&child_id, format!("steering {} applied", id.as_str()))
                .await,
            AgentEvent::SteerRejected { id, reason } => self
                .send_subagent_notice(
                    &child_id,
                    format!("steering {} rejected: {reason:?}", id.as_str()),
                )
                .await,
            AgentEvent::ModelSwitchAccepted { id, .. } => self
                .send_subagent_notice(&child_id, format!("model switched to {id}"))
                .await,
            AgentEvent::ModelSwitchRejected { id, reason } => self
                .send_subagent_notice(&child_id, format!("model switch to {id} rejected: {reason}"))
                .await,
            AgentEvent::AgentSwitchAccepted { agent } => self
                .send_subagent_notice(&child_id, format!("agent switched to {agent}"))
                .await,
            AgentEvent::AgentSwitchQueued { agent } => self
                .send_subagent_notice(&child_id, format!("agent switch to {agent} queued"))
                .await,
            AgentEvent::AgentSwitchRejected { agent, reason } => self
                .send_subagent_notice(
                    &child_id,
                    format!("agent switch to {agent} rejected: {reason}"),
                )
                .await,
            AgentEvent::Notice(notice) | AgentEvent::Progress(notice) => {
                self.send_subagent_notice(&child_id, notice).await
            }
            AgentEvent::ContextCompacting => self
                .send_subagent_notice(&child_id, "summarizing context".to_string())
                .await,
            AgentEvent::ContextCompacted {
                reclaimed_bytes,
                covered_entries,
            } => self
                .send_subagent_notice(
                    &child_id,
                    format!("context summarized: {covered_entries} entries, {reclaimed_bytes} bytes reclaimed"),
                )
                .await,
            AgentEvent::ContextCompactionFailed {
                reason,
                elided,
                dropped,
            } => self
                .send_subagent_notice(
                    &child_id,
                    format!("context summarization failed ({}); trimmed instead (elided {elided}, dropped {dropped})", reason.message()),
                )
                .await,
            AgentEvent::Error(error) => self
                .send_subagent_notice(&child_id, format!("child error: {error}"))
                .await,
            AgentEvent::Subagent { .. } => {
                tracing::warn!(subagent_id = %child_id, "ACP ignored nested subagent event from depth-one child");
                Ok(())
            }
        }
    }

    fn child_attachment(&self, id: &SubagentId) -> Result<&ChildAttachment, AcpError> {
        self.children.get(id).ok_or_else(|| {
            AcpError::internal_error().data("subagent event arrived before its spawn metadata")
        })
    }

    fn child_identity(&self, id: &SubagentId, provider_id: &str) -> AcpCallIdentity {
        if let Some(identity) = self.child_calls.get(&(id.clone(), provider_id.to_string())) {
            return identity.clone();
        }
        let Some(issuer) = self.child_issuers.get(id).copied() else {
            tracing::warn!(subagent_id = %id, tool_call_id = %provider_id, "ACP received child tool event without its batch issuer");
            return child_unissued_identity(id, provider_id);
        };
        match self.child_attachment(id) {
            Ok(attachment) => child_call_identity(id, attachment, issuer, provider_id),
            Err(_) => child_unissued_identity(id, provider_id),
        }
    }

    fn forget_child_call_state(&mut self, id: &SubagentId) {
        self.child_calls.retain(|(child, _), identity| {
            if child == id {
                self.announced_tools.remove(&identity.id);
                false
            } else {
                true
            }
        });
        self.child_issuers.remove(id);
    }

    async fn send_child_chunk(
        &mut self,
        id: &SubagentId,
        text: String,
        thought: bool,
    ) -> Result<(), AcpError> {
        let Some(attachment) = self.children.get_mut(id) else {
            return Err(AcpError::internal_error()
                .data("subagent output arrived before its spawn metadata"));
        };
        if thought {
            append_recent(
                &mut attachment.reasoning_text,
                &text,
                MAX_CHILD_REASONING_BYTES,
            );
        } else {
            append_recent(&mut attachment.assistant_text, &text, MAX_CHILD_TEXT_BYTES);
        }
        self.update_child_run(id, None, None).await
    }

    async fn send_subagent_notice(
        &mut self,
        id: &SubagentId,
        text: String,
    ) -> Result<(), AcpError> {
        let Some(attachment) = self.children.get_mut(id) else {
            tracing::debug!(subagent_id = %id, "ACP dropped child notice after its terminal update");
            return Ok(());
        };
        let note = format!("\n[subagent {id}] {text}");
        append_recent(&mut attachment.notices, &note, MAX_CHILD_NOTICE_BYTES);
        self.update_child_run(id, None, None).await
    }

    async fn update_child_run(
        &self,
        id: &SubagentId,
        status: Option<ToolCallStatus>,
        title: Option<String>,
    ) -> Result<(), AcpError> {
        let attachment = self.child_attachment(id)?;
        let mut fields = ToolCallUpdateFields::new()
            .title(title.unwrap_or_else(|| attachment.run_title.clone()))
            .status(status.unwrap_or(attachment.run_status))
            .content(child_run_content(attachment));
        if let Some(payload) = &attachment.final_payload {
            fields = fields.raw_output(payload.clone());
        }
        let update = ToolCallUpdate::new(AcpToolCallId::new(child_run_id(id)), fields)
            .meta(Some(child_meta(id, attachment, None)));
        self.send_update(SessionUpdate::ToolCallUpdate(update))
            .await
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

    async fn fail_turn_and_cancel(&self, reason: String) {
        self.session.fail_active_turn(reason).await;
        let session = Arc::clone(&self.session);
        tokio::spawn(async move {
            if let Err(error) = session.cancel().await {
                tracing::debug!(
                    session_id = %session.session_id(),
                    %error,
                    "ACP event forwarding failure could not cancel the agent"
                );
            }
        });
    }

    fn reset_turn_ids(&mut self) {
        self.transport_failure_reported
            .store(false, Ordering::Relaxed);
        self.assistant_message_id = fresh_message_id();
        self.thought_message_id = fresh_message_id();
        self.root_calls.clear();
        self.announced_tools
            .retain(|id| !id.starts_with("pluto:root:"));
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

    /// Background job completion can arrive between turns or mid-stream; give
    /// it its own ACP message so clients never merge it with model output.
    pub(crate) async fn send_fresh_progress_notice(
        &self,
        progress: String,
    ) -> Result<(), AcpError> {
        self.send_update(SessionUpdate::AgentMessageChunk(
            self.chunk(format!("[pluto] {progress}"), fresh_message_id()),
        ))
        .await
    }

    async fn send_tool_call(
        &self,
        call: &ApprovalCall,
        identity: &AcpCallIdentity,
        status: ToolCallStatus,
    ) -> Result<(), AcpError> {
        let id = AcpToolCallId::new(identity.id.clone());
        let tool_call = match ExternalCallFields::of(call) {
            Some(external) => AcpToolCall::new(id, external.title)
                .kind(external.kind)
                .content(external.content)
                .locations(external.locations),
            None => AcpToolCall::new(id, format!("{} ({})", call.name, call.reason)),
        }
        .status(status)
        .raw_input(parse_tool_args(&call.args))
        .meta(Some(identity.meta.clone()));
        self.send_update(SessionUpdate::ToolCall(tool_call)).await
    }

    async fn send_update(&self, update: SessionUpdate) -> Result<(), AcpError> {
        let result = self
            .session
            .connection()
            .send_notification(SessionNotification::new(
                SessionId::new(self.session.session_id().to_string()),
                update,
            ));
        if let Err(error) = result
            && !self
                .transport_failure_reported
                .swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                session_id = %self.session.session_id(),
                %error,
                "ACP notification transport failed; continuing to drain agent events"
            );
            self.fail_turn_and_cancel(format!("ACP notification transport failed: {error}"))
                .await;
        }
        Ok(())
    }
}

fn root_call_identity(issuer: EngineMessageId, provider_id: &str) -> AcpCallIdentity {
    AcpCallIdentity {
        id: root_call_id(issuer, provider_id),
        meta: root_call_meta(issuer),
    }
}

fn root_call_id(issuer: EngineMessageId, provider_id: &str) -> String {
    format!(
        "pluto:root:{}:{}",
        issuer.as_i64(),
        hex_component(provider_id)
    )
}

fn root_unissued_identity(provider_id: &str) -> AcpCallIdentity {
    AcpCallIdentity {
        id: format!("pluto:root:unissued:{}", hex_component(provider_id)),
        meta: pluto_meta([("scope", serde_json::Value::String("root".to_string()))]),
    }
}

fn root_call_meta(issuer: EngineMessageId) -> Meta {
    pluto_meta([
        ("scope", serde_json::Value::String("root".to_string())),
        ("issuingMessageId", serde_json::Value::from(issuer.as_i64())),
    ])
}

fn set_pluto_field(meta: &mut Meta, key: &str, value: serde_json::Value) {
    let mut scope = meta
        .get("pluto")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    scope.insert(key.to_string(), value);
    meta.insert("pluto".to_string(), serde_json::Value::Object(scope));
}

fn child_call_identity(
    id: &SubagentId,
    attachment: &ChildAttachment,
    issuer: EngineMessageId,
    provider_id: &str,
) -> AcpCallIdentity {
    AcpCallIdentity {
        id: child_call_id(id, issuer, provider_id),
        meta: child_meta(id, attachment, Some(issuer)),
    }
}

fn child_call_id(id: &SubagentId, issuer: EngineMessageId, provider_id: &str) -> String {
    format!(
        "pluto:subagent:{}:{}:{}",
        id.as_str(),
        issuer.as_i64(),
        hex_component(provider_id),
    )
}

fn child_unissued_identity(id: &SubagentId, provider_id: &str) -> AcpCallIdentity {
    AcpCallIdentity {
        id: format!(
            "pluto:subagent:{}:unissued:{}",
            id.as_str(),
            hex_component(provider_id),
        ),
        meta: pluto_meta([
            ("scope", serde_json::Value::String("subagent".to_string())),
            ("subagentId", serde_json::Value::String(id.to_string())),
        ]),
    }
}

fn child_run_id(id: &SubagentId) -> String {
    format!("pluto:subagent:{}:run", id.as_str())
}

fn child_meta(
    id: &SubagentId,
    attachment: &ChildAttachment,
    child_issuer: Option<EngineMessageId>,
) -> Meta {
    let parent_call_id = root_call_id(
        attachment.parent.issuing_message_id,
        attachment.parent.call_id.as_str(),
    );
    let parent = serde_json::json!({
        "sessionId": attachment.parent.parent_session_id,
        "messageId": attachment.parent.issuing_message_id.as_i64(),
        "toolCallId": attachment.parent.call_id.as_str(),
        "acpToolCallId": parent_call_id,
    });
    let mut scope = serde_json::Map::from_iter([
        (
            "scope".to_string(),
            serde_json::Value::String("subagent".to_string()),
        ),
        (
            "subagentId".to_string(),
            serde_json::Value::String(id.to_string()),
        ),
        (
            "childSessionId".to_string(),
            serde_json::Value::String(attachment.child_session_id.clone()),
        ),
        (
            "ordinal".to_string(),
            serde_json::Value::from(attachment.ordinal),
        ),
        ("parent".to_string(), parent),
        (
            "acpParentToolCallId".to_string(),
            serde_json::Value::String(parent_call_id),
        ),
    ]);
    if let Some(issuer) = child_issuer {
        scope.insert(
            "issuingMessageId".to_string(),
            serde_json::Value::from(issuer.as_i64()),
        );
    }
    let mut meta = Meta::new();
    meta.insert("pluto".to_string(), serde_json::Value::Object(scope));
    meta
}

fn pluto_meta<const N: usize>(fields: [(&str, serde_json::Value); N]) -> Meta {
    let mut scope = serde_json::Map::new();
    for (key, value) in fields {
        scope.insert(key.to_string(), value);
    }
    let mut meta = Meta::new();
    meta.insert("pluto".to_string(), serde_json::Value::Object(scope));
    meta
}

fn hex_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len().saturating_mul(2));
    for byte in value.bytes() {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

fn child_run_title(snapshot: &SubagentSnapshot, model: &str) -> String {
    format!("{} — {} ({model})", snapshot.title, snapshot.agent)
}

fn acp_status(status: &SubagentStatus) -> ToolCallStatus {
    match status {
        SubagentStatus::Working
        | SubagentStatus::WaitingApproval
        | SubagentStatus::WaitingWriter { .. }
        | SubagentStatus::Cancelling => ToolCallStatus::InProgress,
        SubagentStatus::RecoveryPending => ToolCallStatus::Failed,
        SubagentStatus::Finished(status) => terminal_tool_status(*status),
    }
}

fn terminal_tool_status(status: SubagentTerminalStatus) -> ToolCallStatus {
    match status {
        SubagentTerminalStatus::Completed => ToolCallStatus::Completed,
        SubagentTerminalStatus::Cancelled
        | SubagentTerminalStatus::Killed
        | SubagentTerminalStatus::Failed
        | SubagentTerminalStatus::BudgetExhausted => ToolCallStatus::Failed,
    }
}

fn child_outcome_summary(outcome: &SubagentOutcome, streamed_text: &str) -> String {
    let mut parts = Vec::new();
    if !outcome.summary.trim().is_empty() && streamed_text.trim() != outcome.summary.trim() {
        parts.push(format!("Final summary: {}", outcome.summary));
    }
    if !outcome.verification.is_empty() {
        parts.push(format!(
            "Verification claims: {}",
            outcome.verification.join("; ")
        ));
    }
    if !outcome.unresolved.is_empty() {
        parts.push(format!("Unfinished: {}", outcome.unresolved.join("; ")));
    }
    if !outcome.changed_files.tracked.is_empty() {
        parts.push(format!(
            "Tracked paths changed: {}",
            outcome.changed_files.tracked.join(", ")
        ));
    }
    parts.join("\n")
}

fn usage_json(usage: BudgetUsage) -> serde_json::Value {
    serde_json::json!({
        "model_requests": usage.model_requests,
        "active_millis": usage.active_millis,
        "tool_calls": usage.tool_calls,
        "input_tokens": usage.reported_input_tokens,
        "output_tokens": usage.reported_output_tokens,
        "cached_input_tokens": usage.cached_input_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
    })
}

fn child_run_content(attachment: &ChildAttachment) -> Vec<ToolCallContent> {
    let mut content = Vec::with_capacity(5);
    if !attachment.assistant_text.is_empty() {
        content.push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
            attachment.assistant_text.clone(),
        ))));
    }
    if !attachment.reasoning_text.is_empty() {
        content.push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
            format!("Reasoning:\n{}", attachment.reasoning_text),
        ))));
    }
    if !attachment.notices.is_empty() {
        content.push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
            attachment.notices.clone(),
        ))));
    }
    let usage = attachment.usage;
    if usage.model_requests > 0
        || usage.tool_calls > 0
        || usage.reported_input_tokens > 0
        || usage.reported_output_tokens > 0
    {
        content.push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
            format!(
                "Usage: {} model requests, {} tool calls, {} input tokens ({} cached), {} output tokens",
                usage.model_requests,
                usage.tool_calls,
                usage.reported_input_tokens,
                usage.cached_input_tokens,
                usage.reported_output_tokens,
            ),
        ))));
    }
    if let Some(summary) = &attachment.final_report {
        content.push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
            format!("Final report:\n{summary}"),
        ))));
    }
    content
}

fn append_recent(buffer: &mut String, incoming: &str, max_bytes: usize) {
    if max_bytes == 0 || incoming.is_empty() {
        return;
    }
    buffer.push_str(incoming);
    if buffer.len() <= max_bytes {
        return;
    }

    let marker = CHILD_TRUNCATION_MARKER;
    if marker.len() >= max_bytes {
        let end = marker
            .char_indices()
            .map(|(index, character)| index + character.len_utf8())
            .take_while(|end| *end <= max_bytes)
            .last()
            .unwrap_or(0);
        *buffer = marker[..end].to_string();
        return;
    }
    let retain_bytes = max_bytes - marker.len();
    let start_at = buffer.len().saturating_sub(retain_bytes);
    let start = buffer
        .char_indices()
        .find_map(|(index, _)| (index >= start_at).then_some(index))
        .unwrap_or(buffer.len());
    let recent = buffer[start..].to_string();
    buffer.clear();
    buffer.push_str(marker);
    buffer.push_str(&recent);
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
        // For the model only.
        HistoryEntry::Attachment { .. } => Vec::new(),
    }
}

/// Replay root history with the same issuer-scoped identities used by live
/// tool events. Tool results consume the matching issued id before a later
/// assistant message can reuse the provider's id.
pub(crate) fn identified_history_updates(
    entries: Vec<IdentifiedHistoryEntry>,
) -> Vec<SessionUpdate> {
    let mut issued_calls = HashMap::<String, AcpCallIdentity>::new();
    let mut updates = Vec::new();
    for identified in entries {
        let entry_id = identified.id;
        match identified.entry {
            HistoryEntry::Message(message) => {
                updates.extend(identified_message_updates(
                    message,
                    entry_id,
                    &mut issued_calls,
                ));
            }
            HistoryEntry::ToolCancelled {
                tool_call_id,
                cause,
            } => {
                let identity = issued_calls
                    .remove(tool_call_id.as_str())
                    .unwrap_or_else(|| root_unissued_identity(tool_call_id.as_str()));
                updates.push(identified_tool_result_update(
                    identity,
                    "tool",
                    cause.tool_result().to_string(),
                    ToolOutcome::Cancelled,
                ));
            }
            HistoryEntry::TurnInterrupted { cause } => {
                updates.extend(history_entry_updates(HistoryEntry::TurnInterrupted {
                    cause,
                }));
            }
            HistoryEntry::AgentTransition { transition } => {
                updates.extend(history_entry_updates(HistoryEntry::AgentTransition {
                    transition,
                }));
            }
            HistoryEntry::Summary {
                covers_through_id,
                content,
            } => {
                updates.extend(history_entry_updates(HistoryEntry::Summary {
                    covers_through_id,
                    content,
                }));
            }
            HistoryEntry::Attachment { .. } => {}
        }
    }
    updates
}

fn identified_message_updates(
    message: Message,
    issuer: EngineMessageId,
    issued_calls: &mut HashMap<String, AcpCallIdentity>,
) -> Vec<SessionUpdate> {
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
                let identity = root_call_identity(issuer, call.id.as_str());
                issued_calls.insert(call.id.as_str().to_string(), identity.clone());
                updates.push(SessionUpdate::ToolCall(
                    named_tool_call(identity.id.clone(), call.name)
                        .status(ToolCallStatus::Pending)
                        .raw_input(parse_tool_args(call.args.raw()))
                        .meta(Some(identity.meta)),
                ));
            }
        }
        Role::Tool => {
            if let Some(tool_call_id) = message.tool_call_id {
                let identity = issued_calls
                    .remove(tool_call_id.as_str())
                    .unwrap_or_else(|| root_unissued_identity(tool_call_id.as_str()));
                updates.push(identified_tool_result_update(
                    identity,
                    "tool",
                    message.content,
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

fn identified_tool_result_update(
    identity: AcpCallIdentity,
    title: &str,
    output: String,
    outcome: ToolOutcome,
) -> SessionUpdate {
    let status = match outcome {
        ToolOutcome::Ok => ToolCallStatus::Completed,
        ToolOutcome::Err | ToolOutcome::Cancelled => ToolCallStatus::Failed,
    };
    let update = ToolCallUpdate::new(
        AcpToolCallId::new(identity.id),
        ToolCallUpdateFields::new()
            .title(title)
            .status(status)
            .content(vec![ToolCallContent::from(ContentBlock::Text(
                TextContent::new(output.clone()),
            ))])
            .raw_output(serde_json::Value::String(output)),
    )
    .meta(Some(identity.meta));
    SessionUpdate::ToolCallUpdate(update)
}

/// Restore a child lifecycle attachment without recreating actor work or
/// loading the child's full transcript into the root session.
pub(crate) fn subagent_replay_updates(entry: SubagentReplayEntry) -> Vec<SessionUpdate> {
    let ordinal = entry.ordinal();
    let id = entry.id().cloned();
    let record = match entry.into_record() {
        Ok(record) => record,
        Err(error) => {
            let id_text = id.as_ref().map(|id| id.as_str()).unwrap_or("<invalid>");
            tracing::warn!(
                subagent_id = id_text,
                ordinal,
                %error,
                "ACP could not decode a persisted child row during session load"
            );
            return match id {
                Some(id) => unreadable_child_updates(&id, ordinal),
                None => vec![history_text_chunk(format!(
                    "[pluto] A stored subagent row at ordinal {ordinal} could not be restored."
                ))],
            };
        }
    };
    let status = match record.status {
        SubagentRecordStatus::Running => SubagentStatus::Working,
        SubagentRecordStatus::Cancelling | SubagentRecordStatus::FinalizationFailed => {
            SubagentStatus::Cancelling
        }
        SubagentRecordStatus::Terminal(status) => SubagentStatus::Finished(status),
    };
    let snapshot = SubagentSnapshot {
        id: record.id.clone(),
        ordinal: record.ordinal,
        agent: record.agent.clone(),
        title: record.title.clone(),
        mode: match record.mode {
            SubagentMode::Await => DelegateMode::Await,
            SubagentMode::Spawn => DelegateMode::Spawn,
            SubagentMode::Detached => DelegateMode::Detached,
        },
        status,
    };
    let run_status = acp_status(&snapshot.status);
    let run_title = child_run_title(&snapshot, &record.model);
    let mut attachment = ChildAttachment {
        ordinal: record.ordinal,
        parent: record.occurrence.clone(),
        model: record.model.clone(),
        run_title: run_title.clone(),
        run_status,
        child_session_id: record.child_session_id.clone(),
        assistant_text: String::new(),
        reasoning_text: String::new(),
        notices: String::new(),
        usage: BudgetUsage {
            reported_input_tokens: record.input_tokens.unwrap_or_default(),
            reported_output_tokens: record.output_tokens.unwrap_or_default(),
            ..BudgetUsage::default()
        },
        final_report: None,
        final_payload: None,
    };
    let terminal_status = match record.status {
        SubagentRecordStatus::Terminal(status) => Some(status),
        SubagentRecordStatus::Running
        | SubagentRecordStatus::Cancelling
        | SubagentRecordStatus::FinalizationFailed => None,
    };
    if let Some(status) = terminal_status {
        append_recent(
            &mut attachment.notices,
            &format!("\nTerminal status: {status}"),
            MAX_CHILD_NOTICE_BYTES,
        );
        match record
            .outcome
            .clone()
            .ok_or_else(|| "terminal outcome is missing".to_string())
            .and_then(|value| {
                serde_json::from_value::<SubagentOutcome>(value)
                    .map_err(|_| "terminal outcome is invalid".to_string())
            })
            .and_then(|mut outcome| {
                outcome.status = status;
                outcome
                    .bounded()
                    .map_err(|_| "terminal outcome could not be bounded".to_string())
            }) {
            Ok(outcome) => {
                let summary = child_outcome_summary(&outcome, "");
                attachment.final_report = (!summary.is_empty()).then_some(summary);
                attachment.final_payload = Some(serde_json::json!({
                    "subagent_id": record.id.as_str(),
                    "ordinal": record.ordinal,
                    "child_session_id": record.child_session_id,
                    "model": record.model,
                    "outcome": outcome,
                    "usage": usage_json(attachment.usage),
                }));
            }
            Err(reason) => {
                tracing::warn!(
                    subagent_id = %record.id,
                    ordinal = record.ordinal,
                    %reason,
                    "ACP could not restore a persisted child outcome"
                );
                append_recent(
                    &mut attachment.notices,
                    "\nStored child outcome is unavailable.",
                    MAX_CHILD_NOTICE_BYTES,
                );
            }
        }
    }

    let mut parent_meta = root_call_meta(record.occurrence.issuing_message_id);
    set_pluto_field(
        &mut parent_meta,
        "subagentId",
        serde_json::Value::String(record.id.to_string()),
    );
    let parent_id = root_call_id(
        record.occurrence.issuing_message_id,
        record.occurrence.call_id.as_str(),
    );
    let run_id = child_run_id(&record.id);
    let mut updates = vec![SessionUpdate::ToolCallUpdate(
        ToolCallUpdate::new(AcpToolCallId::new(parent_id), ToolCallUpdateFields::new())
            .meta(Some(parent_meta)),
    )];
    updates.push(SessionUpdate::ToolCall(
        AcpToolCall::new(AcpToolCallId::new(run_id.clone()), run_title)
            .status(run_status)
            .meta(Some(child_meta(&record.id, &attachment, None))),
    ));
    if terminal_status.is_some() {
        let mut fields = ToolCallUpdateFields::new()
            .title(attachment.run_title.clone())
            .status(run_status)
            .content(child_run_content(&attachment));
        if let Some(payload) = &attachment.final_payload {
            fields = fields.raw_output(payload.clone());
        }
        updates.push(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(AcpToolCallId::new(run_id), fields).meta(Some(child_meta(
                &record.id,
                &attachment,
                None,
            ))),
        ));
    }
    updates
}

fn unreadable_child_updates(id: &SubagentId, ordinal: i64) -> Vec<SessionUpdate> {
    let run_id = child_run_id(id);
    let meta = pluto_meta([
        ("scope", serde_json::Value::String("subagent".to_string())),
        ("subagentId", serde_json::Value::String(id.to_string())),
        ("ordinal", serde_json::Value::from(ordinal)),
        ("restoreError", serde_json::Value::Bool(true)),
    ]);
    vec![
        SessionUpdate::ToolCall(
            AcpToolCall::new(
                AcpToolCallId::new(run_id.clone()),
                "Subagent record unavailable",
            )
            .status(ToolCallStatus::Failed)
            .meta(Some(meta.clone())),
        ),
        SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(
                AcpToolCallId::new(run_id),
                ToolCallUpdateFields::new()
                    .title("Subagent record unavailable")
                    .status(ToolCallStatus::Failed)
                    .content(vec![ToolCallContent::from(ContentBlock::Text(
                        TextContent::new("Pluto could not restore this child record."),
                    ))]),
            )
            .meta(Some(meta)),
        ),
    ]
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

/// A call announced by its tool's name. The skill tools are marked as reads.
fn named_tool_call(id: impl Into<Arc<str>>, name: String) -> AcpToolCall {
    let kind = if SKILL_TOOL_NAMES.contains(&name.as_str()) {
        ToolKind::Read
    } else {
        ToolKind::Other
    };
    AcpToolCall::new(AcpToolCallId::new(id), name).kind(kind)
}

fn history_tool_call(call: &ToolCall) -> SessionUpdate {
    SessionUpdate::ToolCall(
        named_tool_call(call.id.as_str(), call.name.clone())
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

fn is_turn_terminal(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::PromptTurnComplete { .. }
            | AgentEvent::PromptTurnCancelled
            | AgentEvent::Notice(_)
            | AgentEvent::Error(_)
            | AgentEvent::BudgetExhausted { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::schema::v1::{
        ErrorCode, InitializeRequest, NewSessionRequest, PromptRequest,
    };
    use agent_client_protocol::{Channel, Client, ConnectTo, ConnectionTo, Result as AcpResult};
    use pluto_engine::agent::AgentCatalog;
    use pluto_engine::config::EngineConfig;
    use pluto_engine::credentials::Credentials;
    use pluto_engine::history::{History, HistoryError, SubagentPageEntry};
    use pluto_engine::tools::subagent::ChangedFiles;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn child_wait_events_do_not_reset_the_nonterminal_forwarding_state() {
        assert!(!is_turn_terminal(&AgentEvent::ChildrenWaitStarted));
        assert!(!is_turn_terminal(&AgentEvent::ChildrenWaitEnded));
        assert!(is_turn_terminal(&AgentEvent::PromptTurnComplete {
            response: String::new(),
        }));
    }

    #[test]
    fn replay_never_sends_an_attachment() {
        let attachment = HistoryEntry::Attachment {
            tool_call_id: "c".into(),
            content: "ATTACHED_RULES".to_string(),
        };
        assert!(history_entry_updates(attachment.clone()).is_empty());
        let identified = IdentifiedHistoryEntry {
            id: EngineMessageId::from(1),
            entry: attachment,
        };
        assert!(identified_history_updates(vec![identified]).is_empty());
    }

    #[test]
    fn replay_reports_invalid_ids_without_inventing_child_identity() {
        let invalid_id = SubagentPageEntry::Failure {
            ordinal: -1,
            id: None,
            error: HistoryError::InvalidSubagentRecord {
                subagent_id: "<invalid>".to_string(),
                detail: "id is not canonical".to_string(),
            },
        };
        let updates = subagent_replay_updates(invalid_id);
        let [SessionUpdate::AgentMessageChunk(chunk)] = updates.as_slice() else {
            panic!("an invalid identity should produce only a visible restore notice");
        };
        let ContentBlock::Text(text) = &chunk.content else {
            panic!("the restore notice should be text");
        };
        assert_eq!(
            text.text,
            "[pluto] A stored subagent row at ordinal -1 could not be restored."
        );

        let id = SubagentId::try_from(format!("sa_{:032x}", 1)).expect("canonical fixture id");
        let unreadable = SubagentPageEntry::Failure {
            ordinal: 0,
            id: Some(id),
            error: HistoryError::InvalidSubagentRecord {
                subagent_id: "sa_00000000000000000000000000000001".to_string(),
                detail: "ordinal must be positive".to_string(),
            },
        };
        assert!(matches!(
            subagent_replay_updates(unreadable).as_slice(),
            [SessionUpdate::ToolCall(_), SessionUpdate::ToolCallUpdate(_)]
        ));
    }

    #[test]
    fn call_ids_are_scoped_by_issuer_and_child_parent_metadata_is_exact() {
        let provider_id = "call/reused";
        let issuer_a = EngineMessageId::from(41);
        let issuer_b = EngineMessageId::from(42);
        let root_a = root_call_identity(issuer_a, provider_id);
        let root_b = root_call_identity(issuer_b, provider_id);
        assert_ne!(root_a.id, root_b.id);
        assert!(!root_a.id.contains(provider_id));
        assert_eq!(scope_field(&root_a.meta, "issuingMessageId"), Some(41));

        let child_id = SubagentId::generate().expect("subagent id");
        let parent = ToolCallOccurrence {
            parent_session_id: "root-session".to_string(),
            issuing_message_id: issuer_a,
            call_id: pluto_engine::providers::ToolCallId::from("delegate-call"),
        };
        let attachment = ChildAttachment {
            ordinal: 3,
            parent,
            model: "model-fixture".to_string(),
            run_title: "worker — build (model-fixture)".to_string(),
            run_status: ToolCallStatus::InProgress,
            child_session_id: "child-session".to_string(),
            assistant_text: String::new(),
            reasoning_text: String::new(),
            notices: String::new(),
            usage: BudgetUsage::default(),
            final_report: None,
            final_payload: None,
        };
        let child_a = child_call_identity(&child_id, &attachment, issuer_a, provider_id);
        let child_b = child_call_identity(&child_id, &attachment, issuer_b, provider_id);
        assert_ne!(child_a.id, child_b.id);
        assert_ne!(child_a.id, root_a.id);
        assert!(!child_a.id.contains(provider_id));
        assert_eq!(scope_field(&child_a.meta, "issuingMessageId"), Some(41));
        assert_eq!(
            scope_string(&child_a.meta, "childSessionId"),
            Some("child-session")
        );
        assert_eq!(
            scope_string(&child_a.meta, "acpParentToolCallId"),
            Some(root_call_identity(issuer_a, "delegate-call").id.as_str())
        );
        let parent = scope_value(&child_a.meta, "parent").expect("exact parent metadata");
        assert_eq!(parent["sessionId"], "root-session");
        assert_eq!(parent["messageId"], 41);
        assert_eq!(parent["toolCallId"], "delegate-call");
    }

    #[test]
    fn child_run_projection_is_cumulative_bounded_and_has_no_root_chunk_shape() {
        let child_id = SubagentId::generate().expect("subagent id");
        let mut attachment = ChildAttachment {
            ordinal: 1,
            parent: ToolCallOccurrence {
                parent_session_id: "root-session".to_string(),
                issuing_message_id: EngineMessageId::from(5),
                call_id: pluto_engine::providers::ToolCallId::from("delegate"),
            },
            model: "model-fixture".to_string(),
            run_title: "worker".to_string(),
            run_status: ToolCallStatus::InProgress,
            child_session_id: "child-session".to_string(),
            assistant_text: String::new(),
            reasoning_text: String::new(),
            notices: String::new(),
            usage: BudgetUsage::default(),
            final_report: None,
            final_payload: None,
        };
        append_recent(
            &mut attachment.assistant_text,
            "first ",
            MAX_CHILD_TEXT_BYTES,
        );
        append_recent(
            &mut attachment.assistant_text,
            "final report",
            MAX_CHILD_TEXT_BYTES,
        );
        append_recent(
            &mut attachment.reasoning_text,
            "reasoning",
            MAX_CHILD_REASONING_BYTES,
        );
        append_recent(
            &mut attachment.notices,
            "waiting for writer",
            MAX_CHILD_NOTICE_BYTES,
        );
        attachment.usage = BudgetUsage {
            model_requests: 2,
            tool_calls: 1,
            reported_input_tokens: 20,
            reported_output_tokens: 7,
            ..BudgetUsage::default()
        };

        let blocks = child_run_content(&attachment);
        let content = blocks
            .into_iter()
            .map(|block| match block {
                ToolCallContent::Content(content) => match content.content {
                    ContentBlock::Text(text) => text.text,
                    other => panic!("unexpected projected child content: {other:?}"),
                },
                other => panic!("unexpected projected tool content: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(content.len(), 4);
        assert_eq!(content[0], "first final report");
        assert!(content[1].starts_with("Reasoning:\nreasoning"));
        assert!(content[2].contains("waiting for writer"));
        assert!(content[3].contains("2 model requests, 1 tool calls"));
        assert!(child_run_id(&child_id).starts_with("pluto:subagent:"));

        let mut bounded = String::new();
        append_recent(
            &mut bounded,
            &"x".repeat(MAX_CHILD_TEXT_BYTES),
            MAX_CHILD_TEXT_BYTES,
        );
        append_recent(&mut bounded, "é", MAX_CHILD_TEXT_BYTES);
        assert!(bounded.len() <= MAX_CHILD_TEXT_BYTES);
        assert!(bounded.starts_with(CHILD_TRUNCATION_MARKER));
        let mut tiny = String::new();
        append_recent(&mut tiny, "content", 1);
        assert!(tiny.len() <= 1);
        assert!(tiny.is_char_boundary(tiny.len()));
    }

    #[test]
    fn child_terminal_keeps_the_authoritative_report_after_multiturn_truncation() {
        let mut streamed = String::new();
        append_recent(&mut streamed, "an early draft ", MAX_CHILD_TEXT_BYTES);
        append_recent(
            &mut streamed,
            &"x".repeat(MAX_CHILD_TEXT_BYTES + 32),
            MAX_CHILD_TEXT_BYTES,
        );
        append_recent(&mut streamed, " final streamed tail", MAX_CHILD_TEXT_BYTES);
        assert!(streamed.starts_with(CHILD_TRUNCATION_MARKER));
        assert!(streamed.ends_with("final streamed tail"));

        let outcome = SubagentOutcome {
            status: SubagentTerminalStatus::Completed,
            summary: "The implementation is complete and verified.".to_string(),
            changed_files: ChangedFiles::default(),
            verification: vec!["cargo test passed".to_string()],
            unresolved: Vec::new(),
            truncation: Default::default(),
        };
        let report = child_outcome_summary(&outcome, &streamed);
        assert!(report.contains("Final summary: The implementation is complete and verified."));
        assert!(report.contains("Verification claims: cargo test passed"));

        let exact_stream = child_outcome_summary(&outcome, &outcome.summary);
        assert!(!exact_stream.contains("Final summary:"));
    }

    fn scope_value<'a>(meta: &'a Meta, key: &str) -> Option<&'a serde_json::Value> {
        meta.get("pluto")?.as_object()?.get(key)
    }

    fn scope_string<'a>(meta: &'a Meta, key: &str) -> Option<&'a str> {
        scope_value(meta, key)?.as_str()
    }

    fn scope_field(meta: &Meta, key: &str) -> Option<i64> {
        scope_value(meta, key)?.as_i64()
    }

    struct ProgressFixture {
        state: Arc<crate::AcpState>,
        client_transport: Channel,
        server_task: tokio::task::JoinHandle<AcpResult<()>>,
        provider_called: Arc<AtomicBool>,
        _mock_server: MockServer,
        workspace: tempfile::TempDir,
    }

    impl ProgressFixture {
        async fn start() -> Self {
            let mock_server = MockServer::start().await;
            let provider_called = Arc::new(AtomicBool::new(false));
            let called = Arc::clone(&provider_called);
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(move |_request: &wiremock::Request| {
                    called.store(true, Ordering::Relaxed);
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(concat!(
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"model reply\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        ))
                        .set_delay(Duration::from_secs(30))
                })
                .mount(&mock_server)
                .await;

            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = tempfile::NamedTempFile::new().expect("config file");
            std::fs::write(
                config_path.path(),
                format!(
                    "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[tools]\nsandbox = \"off\"\n",
                    mock_server.uri()
                ),
            )
            .expect("write provider config");
            let config = EngineConfig::load(config_path.path()).expect("load provider config");
            let options = crate::AcpServeOptions {
                config,
                catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
                history: Arc::new(History::in_memory().await.expect("in-memory history")),
                active_agent: "build".to_string(),
                active_model: "lmstudio".to_string(),
                context_limit: Some(32_000),
                auto_approve: false,
                models: BTreeMap::new(),
                credentials: Credentials::default(),
                protected_roots: Vec::new(),
                prompt_sources: Default::default(),
                mcp: Default::default(),
            };
            let state = Arc::new(crate::AcpState::new(options));
            let (server_transport, client_transport) = Channel::duplex();
            let server_state = Arc::clone(&state);
            let server_task = tokio::spawn(async move {
                crate::build_agent(server_state)
                    .connect_to(server_transport)
                    .await
            });

            Self {
                state,
                client_transport,
                server_task,
                provider_called,
                _mock_server: mock_server,
                workspace,
            }
        }

        async fn run<F, Fut>(self, body: F)
        where
            F: FnOnce(
                Arc<SessionRuntime>,
                EventForwarder,
                mpsc::UnboundedReceiver<SessionNotification>,
                ConnectionTo<agent_client_protocol::Agent>,
                SessionId,
                Arc<AtomicBool>,
            ) -> Fut,
            Fut: std::future::Future<Output = AcpResult<()>>,
        {
            let Self {
                state,
                client_transport,
                server_task,
                provider_called,
                _mock_server,
                workspace,
            } = self;
            let workspace_path = workspace.path().to_path_buf();
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let client = Client
                .builder()
                .on_receive_notification(
                    async move |notification: SessionNotification, _connection| {
                        updates_tx
                            .send(notification)
                            .map_err(|_| agent_client_protocol::Error::internal_error())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_with(client_transport, async move |connection| {
                    connection
                        .send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let created = connection
                        .send_request(NewSessionRequest::new(workspace_path))
                        .block_task()
                        .await?;
                    let session_id = created.session_id;
                    let forwarder_session = state
                        .get_session(&session_id.to_string())
                        .await
                        .expect("created session is published");
                    let forwarder = EventForwarder::new(Arc::clone(&forwarder_session));
                    body(
                        forwarder_session,
                        forwarder,
                        updates_rx,
                        connection,
                        session_id,
                        provider_called,
                    )
                    .await
                })
                .await;
            assert!(client.is_ok(), "client scenario failed: {client:?}");
            let server = tokio::time::timeout(Duration::from_secs(15), server_task)
                .await
                .expect("server shut down after client closed")
                .expect("server task did not panic");
            assert!(server.is_ok(), "server protocol run failed: {server:?}");
        }
    }

    async fn next_agent_message(
        updates_rx: &mut mpsc::UnboundedReceiver<SessionNotification>,
    ) -> (String, MessageId) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notification = updates_rx
                    .recv()
                    .await
                    .expect("notification channel stays open");
                if let SessionUpdate::AgentMessageChunk(chunk) = notification.update {
                    let ContentBlock::Text(text) = chunk.content else {
                        panic!("agent message chunk should be text");
                    };
                    return (
                        text.text,
                        chunk
                            .message_id
                            .expect("agent message chunk has message id"),
                    );
                }
            }
        })
        .await
        .expect("timed out waiting for agent message chunk")
    }

    #[tokio::test]
    async fn idle_progress_uses_fresh_message_id_and_does_not_end_prompt() {
        ProgressFixture::start()
            .await
            .run(
                |_session,
                 mut forwarder,
                 mut updates_rx,
                 connection,
                 session_id,
                 provider_called| async move {
                    let idle_assistant_id = forwarder.assistant_message_id.clone();
                    assert!(!is_turn_terminal(&AgentEvent::Progress(
                        "idle job finished".to_string()
                    )));
                    forwarder
                        .handle_event(AgentEvent::Progress("idle job finished".to_string()))
                        .await?;
                    let (notice_text, notice_id) = next_agent_message(&mut updates_rx).await;
                    assert_eq!(notice_text, "[pluto] idle job finished");
                    assert_ne!(notice_id, idle_assistant_id);
                    assert_eq!(forwarder.assistant_message_id, idle_assistant_id);

                    forwarder
                        .handle_event(AgentEvent::TextChunk("next turn model answer".to_string()))
                        .await?;
                    let (next_text, next_id) = next_agent_message(&mut updates_rx).await;
                    assert_eq!(next_text, "next turn model answer");
                    assert_eq!(next_id, idle_assistant_id);
                    assert_ne!(next_id, notice_id);

                    let mut prompt = Box::pin(
                        connection
                            .send_request(PromptRequest::new(
                                session_id.clone(),
                                vec![ContentBlock::Text(TextContent::new("wait on provider"))],
                            ))
                            .block_task(),
                    );
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while !provider_called.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .map_err(|_| {
                        agent_client_protocol::Error::internal_error()
                            .data("provider never received the active prompt")
                    })?;

                    forwarder
                        .handle_event(AgentEvent::Progress("active job finished".to_string()))
                        .await?;
                    let (active_notice_text, active_notice_id) =
                        next_agent_message(&mut updates_rx).await;
                    assert_eq!(active_notice_text, "[pluto] active job finished");
                    assert_ne!(active_notice_id, idle_assistant_id);
                    assert_ne!(active_notice_id, notice_id);

                    assert!(
                        tokio::time::timeout(Duration::from_millis(100), &mut prompt)
                            .await
                            .is_err(),
                        "Progress must not emit a PromptResponse or complete the turn"
                    );
                    let second_prompt = connection
                        .send_request(PromptRequest::new(
                            session_id,
                            vec![ContentBlock::Text(TextContent::new("must be rejected"))],
                        ))
                        .block_task()
                        .await;
                    assert_eq!(
                        second_prompt
                            .expect_err("active prompt slot must remain reserved")
                            .code,
                        ErrorCode::InvalidParams
                    );
                    drop(prompt);
                    Ok(())
                },
            )
            .await;
    }

    #[tokio::test]
    async fn mid_turn_progress_does_not_merge_into_streaming_assistant_message() {
        ProgressFixture::start()
            .await
            .run(
                |_session,
                 mut forwarder,
                 mut updates_rx,
                 _connection,
                 _session_id,
                 _provider_called| async move {
                    let thought_id = forwarder.thought_message_id.clone();
                    forwarder
                        .handle_event(AgentEvent::TextChunk("first half ".to_string()))
                        .await?;
                    let (first_text, first_id) = next_agent_message(&mut updates_rx).await;
                    let model_message_id = forwarder.assistant_message_id.clone();
                    assert_eq!(first_text, "first half ");
                    assert_eq!(first_id, model_message_id);

                    forwarder
                        .handle_event(AgentEvent::Progress(
                            "background shell exited 0".to_string(),
                        ))
                        .await?;
                    let (notice_text, notice_id) = next_agent_message(&mut updates_rx).await;
                    assert_eq!(notice_text, "[pluto] background shell exited 0");
                    assert_ne!(notice_id, model_message_id);
                    assert_eq!(forwarder.assistant_message_id, model_message_id);
                    assert_eq!(forwarder.thought_message_id, thought_id);

                    forwarder
                        .handle_event(AgentEvent::TextChunk("second half".to_string()))
                        .await?;
                    let (second_text, second_id) = next_agent_message(&mut updates_rx).await;
                    assert_eq!(second_text, "second half");
                    assert_eq!(second_id, model_message_id);
                    assert_ne!(second_id, notice_id);
                    assert_eq!(forwarder.assistant_message_id, model_message_id);
                    Ok(())
                },
            )
            .await;
    }
}
