//! Child presentation state, kept separate from the root agent turn.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use pluto_engine::agent::{AgentEvent, BudgetUsage, ToolBatchCall, ToolStatus};
use pluto_engine::history::{
    HistoryEntry, Message, MessageId, Role, SubagentRecord, SubagentRecordStatus,
    SubagentTerminalStatus, ToolOutcome,
};
use pluto_engine::history::{IdentifiedHistoryEntry, ToolCallOccurrence};
use pluto_engine::identity::SubagentId;
use pluto_engine::registry::Named;
use pluto_engine::tools::PlanReport;
use pluto_engine::tools::subagent::{
    SubagentEvent, SubagentOutcome, SubagentSnapshot, SubagentStatus,
};

use crate::ui::contract::{TranscriptRequestId, UiEffect};
use crate::ui::modal::approval::{ApprovalSource, ApprovalState};
use crate::ui::transcript::{
    ActivityDetail, LiveContent, RestoredHistory, SavedRequest, Transcript,
};

const CHILD_NOTICE_BYTES: usize = 512;
const MAX_CHILD_TRANSCRIPT_ITEMS: usize = 96;
const MAX_CHILD_TRANSCRIPT_BYTES: usize = 256 * 1024;
const MAX_CHILD_LIVE_TEXT_BYTES: usize = 32 * 1024;
const MAX_LIFECYCLE_NOTICES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildTokenSpend {
    input: u64,
    output: u64,
}

impl ChildTokenSpend {
    fn record(&mut self, input: u64, output: u64) {
        self.input = self.input.saturating_add(input);
        self.output = self.output.saturating_add(output);
    }

    pub(crate) fn total(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    fn reconcile_cumulative(&mut self, usage: BudgetUsage) -> (u64, u64) {
        let input_delta = usage.reported_input_tokens.saturating_sub(self.input);
        let output_delta = usage.reported_output_tokens.saturating_sub(self.output);
        self.input = self.input.max(usage.reported_input_tokens);
        self.output = self.output.max(usage.reported_output_tokens);
        (input_delta, output_delta)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildView {
    pub(crate) snapshot: SubagentSnapshot,
    pub(crate) occurrence: ToolCallOccurrence,
    pub(crate) model: String,
    pub(crate) child_session_id: String,
    started_at: Instant,
    finished_elapsed: Option<Duration>,
    terminal_reconciled: bool,
    transcript: Transcript,
    current_message_id: Option<MessageId>,
    tokens: ChildTokenSpend,
    tool_count: Option<usize>,
    plan: Option<PlanReport>,
    plan_updated_live: bool,
    outcome: Option<SubagentOutcome>,
    transcript_error: Option<String>,
    dropped_oldest: bool,
    /// Current transcript generation; new loads and reduced presentation events advance it.
    transcript_request: TranscriptRequestId,
    /// Lifecycle facts no saved message records, so a history load MUST NOT
    /// replace them.
    lifecycle_notices: Vec<String>,
    /// Restored with a result that failed to save and is not yet recovered.
    recovery_pending: bool,
    /// When the child last reported anything, which is when the model last
    /// had something to say or was last handed a result.
    last_event_at: Instant,
    /// When the live region last changed kind.
    phase_started_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentConversation {
    pub(crate) session_id: String,
    pub(crate) id: SubagentId,
    /// First run number. This stays stable across follow-up runs.
    pub(crate) ordinal: u16,
    /// Current run number, paired with `id` for runtime operations.
    pub(crate) target_ordinal: u16,
    pub(crate) agent: String,
    pub(crate) title: String,
    pub(crate) status: SubagentStatus,
}

impl SubagentConversation {
    pub(crate) fn is_live(&self) -> bool {
        !matches!(
            &self.status,
            SubagentStatus::Finished(_) | SubagentStatus::RecoveryPending
        )
    }

    pub(crate) fn is_recovery_pending(&self) -> bool {
        matches!(&self.status, SubagentStatus::RecoveryPending)
    }
}

impl ChildView {
    pub(crate) fn conversation_session_id(&self) -> &str {
        if self.child_session_id.is_empty() {
            self.snapshot.id.as_str()
        } else {
            &self.child_session_id
        }
    }

    fn spawned(
        snapshot: SubagentSnapshot,
        occurrence: ToolCallOccurrence,
        model: String,
        child_session_id: String,
        detail: ActivityDetail,
        workspace_root: Option<PathBuf>,
    ) -> Self {
        let mut transcript = Transcript::default();
        transcript.set_activity_detail(detail);
        if let Some(workspace_root) = workspace_root {
            transcript.set_workspace_root(workspace_root);
        }
        let now = Instant::now();
        Self {
            snapshot,
            occurrence,
            model,
            child_session_id,
            started_at: now,
            finished_elapsed: None,
            terminal_reconciled: false,
            transcript,
            current_message_id: None,
            tokens: ChildTokenSpend {
                input: 0,
                output: 0,
            },
            tool_count: Some(0),
            plan: None,
            plan_updated_live: false,
            outcome: None,
            transcript_error: None,
            dropped_oldest: false,
            transcript_request: TranscriptRequestId::default(),
            lifecycle_notices: Vec::new(),
            recovery_pending: false,
            last_event_at: now,
            phase_started_at: now,
        }
    }

    fn restored(
        record: SubagentRecord,
        detail: ActivityDetail,
        workspace_root: Option<PathBuf>,
    ) -> Self {
        let finalization_failed = record.status == SubagentRecordStatus::FinalizationFailed;
        let status = match record.status {
            SubagentRecordStatus::Running => SubagentStatus::Working,
            SubagentRecordStatus::Cancelling => SubagentStatus::Cancelling,
            SubagentRecordStatus::FinalizationFailed => SubagentStatus::RecoveryPending,
            SubagentRecordStatus::Terminal(status) => SubagentStatus::Finished(status),
        };
        let snapshot = SubagentSnapshot {
            id: record.id,
            ordinal: record.ordinal,
            agent: record.agent,
            title: record.title,
            mode: record.mode,
            status,
        };
        let is_terminal = matches!(&record.status, SubagentRecordStatus::Terminal(_));
        let elapsed = if is_terminal {
            record
                .ended_at
                .as_ref()
                .and_then(|ended_at| ended_at.duration_since(record.started_at).ok())
                .unwrap_or_default()
        } else {
            SystemTime::now()
                .duration_since(record.started_at)
                .unwrap_or_default()
        };
        let started_at = Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(Instant::now);
        let mut transcript = Transcript::default();
        transcript.set_activity_detail(detail);
        if let Some(workspace_root) = workspace_root {
            transcript.set_workspace_root(workspace_root);
        }
        let outcome = record
            .outcome
            .and_then(|value| match serde_json::from_value::<SubagentOutcome>(value) {
                Ok(outcome) => Some(outcome),
                Err(error) => {
                    tracing::warn!(%error, subagent_id = %snapshot.id, "could not decode restored child outcome for display");
                    None
                }
            });
        Self {
            snapshot,
            occurrence: record.occurrence,
            model: record.model,
            child_session_id: record.child_session_id,
            started_at,
            finished_elapsed: is_terminal.then_some(elapsed),
            terminal_reconciled: is_terminal,
            transcript,
            current_message_id: None,
            tokens: ChildTokenSpend {
                input: record.input_tokens.unwrap_or(0),
                output: record.output_tokens.unwrap_or(0),
            },
            tool_count: None,
            plan: None,
            plan_updated_live: false,
            outcome,
            transcript_error: None,
            dropped_oldest: false,
            transcript_request: TranscriptRequestId::default(),
            lifecycle_notices: Vec::new(),
            recovery_pending: finalization_failed,
            last_event_at: Instant::now(),
            phase_started_at: Instant::now(),
        }
    }

    pub(crate) fn live(&self) -> bool {
        !matches!(
            self.snapshot.status,
            SubagentStatus::Finished(_) | SubagentStatus::RecoveryPending
        )
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.finished_elapsed
            .unwrap_or_else(|| self.started_at.elapsed())
    }

    pub(crate) fn tool_count(&self) -> Option<usize> {
        self.tool_count
    }

    pub(crate) fn tool_count_label(&self) -> String {
        self.tool_count().map_or_else(
            || "tools unknown".to_string(),
            |count| format!("{count} tools"),
        )
    }

    pub(crate) fn token_spend(&self) -> &ChildTokenSpend {
        &self.tokens
    }

    pub(crate) fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    pub(crate) fn plan(&self) -> Option<&PlanReport> {
        self.plan.as_ref()
    }

    pub(crate) fn outcome(&self) -> Option<&SubagentOutcome> {
        self.outcome.as_ref()
    }

    pub(crate) fn transcript_error(&self) -> Option<&str> {
        self.transcript_error.as_deref()
    }

    pub(crate) fn dropped_oldest(&self) -> bool {
        self.dropped_oldest
    }

    /// Lifecycle facts to show beside the transcript, oldest first.
    pub(crate) fn lifecycle_notices(&self) -> impl Iterator<Item = &str> {
        self.recovery_pending
            .then_some(
                "Result saving failed; still pending recovery with no live child. Press f to follow up and recover",
            )
            .into_iter()
            .chain(self.lifecycle_notices.iter().map(String::as_str))
    }

    /// How long ago the child last reported anything, while it is live.
    pub(crate) fn model_update_age(&self) -> Option<Duration> {
        self.live().then(|| self.last_event_at.elapsed())
    }

    /// How long the live region has shown its current kind of content.
    pub(crate) fn phase_elapsed(&self) -> Duration {
        self.phase_started_at.elapsed()
    }

    fn record_lifecycle(&mut self, notice: String) {
        if self.lifecycle_notices.len() == MAX_LIFECYCLE_NOTICES {
            self.lifecycle_notices.remove(0);
        }
        self.lifecycle_notices.push(notice);
    }

    /// Move every clock back by `elapsed`, as if that much time had passed.
    #[cfg(test)]
    pub(crate) fn age_for_test(&mut self, elapsed: Duration) {
        for instant in [
            &mut self.started_at,
            &mut self.last_event_at,
            &mut self.phase_started_at,
        ] {
            *instant = instant.checked_sub(elapsed).unwrap_or(*instant);
        }
    }

    fn invalidate_transcript_request(&mut self) {
        self.transcript_request = self.transcript_request.next();
    }

    fn update_snapshot(&mut self, snapshot: SubagentSnapshot) {
        if self.snapshot.id != snapshot.id || self.snapshot.ordinal != snapshot.ordinal {
            tracing::warn!(
                subagent_id = %snapshot.id,
                ordinal = snapshot.ordinal,
                "ignored child lifecycle event with mismatched identity"
            );
            return;
        }
        if self.finished_elapsed.is_none()
            && let SubagentStatus::Finished(status) = &snapshot.status
        {
            self.invalidate_transcript_request();
            self.finished_elapsed = Some(self.started_at.elapsed());
            self.recovery_pending = false;
            // No later event settles a finished child, so its held results
            // and live region cement now and become expandable. The engine
            // saves a cancellation for each unfinished call without emitting
            // a result, so those calls are settled here first.
            self.transcript.interrupt_running(&format!(
                "Tool call interrupted: the child ended as {}.",
                status_label(&SubagentStatus::Finished(*status))
            ));
            self.transcript.flush_batch();
            self.transcript.cement_live();
            self.transcript.end_turn_dispatch();
            if self.transcript.enforce_child_limits(
                MAX_CHILD_TRANSCRIPT_ITEMS,
                MAX_CHILD_TRANSCRIPT_BYTES,
                MAX_CHILD_LIVE_TEXT_BYTES,
            ) {
                self.dropped_oldest = true;
            }
        }
        self.snapshot = snapshot;
    }

    /// Apply one child event. `tick` is the child animation tick the rows
    /// render with, so a clock started here reads zero when it starts.
    fn on_inner(&mut self, event: AgentEvent, tick: usize) -> Option<(u64, u64)> {
        let now = Instant::now();
        let kind = std::mem::discriminant(self.transcript.live());
        self.last_event_at = now;
        let session_usage = self.apply_inner(event, tick);
        if std::mem::discriminant(self.transcript.live()) != kind {
            self.phase_started_at = now;
        }
        session_usage
    }

    fn apply_inner(&mut self, event: AgentEvent, tick: usize) -> Option<(u64, u64)> {
        let mut session_usage = None;
        match event {
            AgentEvent::TextChunk(chunk) => {
                self.invalidate_transcript_request();
                self.transcript.push_text(chunk);
            }
            AgentEvent::ReasoningChunk(chunk) => {
                self.invalidate_transcript_request();
                self.transcript.push_reasoning(chunk);
            }
            AgentEvent::ToolCallPreparing { name, args_bytes } => {
                if crate::ui::toolview::is_file_mutation_tool(&name) {
                    self.invalidate_transcript_request();
                    self.transcript.on_tool_call_preparing(
                        crate::ui::transcript::ToolCallPreparation::FileMutation,
                        name,
                        args_bytes,
                        tick,
                    );
                }
            }
            AgentEvent::ToolBatch {
                issuing_message_id,
                calls,
                ..
            } => {
                self.invalidate_transcript_request();
                self.tool_count = Some(
                    self.tool_count
                        .unwrap_or_default()
                        .saturating_add(calls.len()),
                );
                self.current_message_id = Some(issuing_message_id);
                let namespaced = calls
                    .into_iter()
                    .map(|mut call| {
                        call.id = child_call_id(&self.snapshot.id, issuing_message_id, &call.id);
                        call
                    })
                    .collect::<Vec<_>>();
                self.transcript.open_batch(&namespaced);
            }
            AgentEvent::ToolStarted { id, name, args } => {
                self.invalidate_transcript_request();
                self.transcript.on_tool_started(
                    self.current_message_id.map_or_else(
                        || id.clone(),
                        |message_id| child_call_id(&self.snapshot.id, message_id, &id),
                    ),
                    name,
                    bounded_child_text(&args, MAX_CHILD_LIVE_TEXT_BYTES),
                );
            }
            AgentEvent::ToolResult {
                id,
                name,
                output,
                status,
            } => {
                self.invalidate_transcript_request();
                if status == ToolStatus::Ok
                    && name == pluto_engine::tools::plan::UpdatePlanTool.name()
                {
                    match serde_json::from_str::<PlanReport>(&output) {
                        Ok(report) => {
                            self.plan = Some(report);
                            self.plan_updated_live = true;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "child update_plan returned an invalid report")
                        }
                    }
                }
                let display_id = self.current_message_id.map_or_else(
                    || id.clone(),
                    |message_id| child_call_id(&self.snapshot.id, message_id, &id),
                );
                self.transcript.on_tool_result(
                    &display_id,
                    name,
                    bounded_child_text(&output, MAX_CHILD_LIVE_TEXT_BYTES),
                    status,
                    false,
                );
            }
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
                ..
            } => {
                self.tokens.record(input_tokens, output_tokens);
                session_usage = Some((input_tokens, output_tokens));
            }
            AgentEvent::AuxiliaryUsage { usage: Some(usage) } => {
                self.tokens.record(usage.input_tokens, usage.output_tokens);
                session_usage = Some((usage.input_tokens, usage.output_tokens));
            }
            AgentEvent::Error(message) => {
                self.invalidate_transcript_request();
                self.transcript.cement(LiveContent::Notice(format!(
                    "Child error: {}",
                    bounded(&message)
                )));
            }
            AgentEvent::Notice(message) | AgentEvent::Progress(message) => {
                self.invalidate_transcript_request();
                self.transcript
                    .cement(LiveContent::Notice(bounded(&message)));
            }
            AgentEvent::BudgetExhausted { kind, .. } => {
                self.invalidate_transcript_request();
                self.transcript.cement(LiveContent::Notice(format!(
                    "Child stopped at the {} budget limit",
                    kind.label()
                )));
            }
            // The steer is saved before this event, so it closes the live
            // answer; the next request must not stream onto it.
            AgentEvent::SteerApplied { .. } => {
                self.invalidate_transcript_request();
                self.transcript.cement_live();
            }
            AgentEvent::ApprovalRequested { .. }
            | AgentEvent::AuxiliaryUsage { usage: None }
            | AgentEvent::RequestUsageUnreported
            | AgentEvent::ContextSnapshot(_)
            | AgentEvent::PromptTurnComplete { .. }
            | AgentEvent::ChildrenWaitStarted
            | AgentEvent::ChildrenWaitEnded
            | AgentEvent::PromptTurnCancelled
            | AgentEvent::SteerQueued { .. }
            | AgentEvent::SteerRejected { .. }
            | AgentEvent::ModelSwitchAccepted { .. }
            | AgentEvent::ModelSwitchRejected { .. }
            | AgentEvent::AgentSwitchAccepted { .. }
            | AgentEvent::AgentSwitchQueued { .. }
            | AgentEvent::AgentSwitchRejected { .. }
            | AgentEvent::Subagent { .. }
            | AgentEvent::BudgetWarning(_)
            | AgentEvent::ContextCompacting
            | AgentEvent::ContextCompacted { .. }
            | AgentEvent::ContextCompactionFailed { .. } => {}
        }
        if self.transcript.enforce_child_limits(
            MAX_CHILD_TRANSCRIPT_ITEMS,
            MAX_CHILD_TRANSCRIPT_BYTES,
            MAX_CHILD_LIVE_TEXT_BYTES,
        ) {
            self.dropped_oldest = true;
        }
        session_usage
    }

    fn expand_latest(&mut self) -> Option<u64> {
        if !self.transcript.expand_latest() {
            return None;
        }
        let expansion = self.transcript.cemented().last().map(|item| item.id);
        if self.transcript.enforce_child_limits(
            MAX_CHILD_TRANSCRIPT_ITEMS,
            MAX_CHILD_TRANSCRIPT_BYTES,
            MAX_CHILD_LIVE_TEXT_BYTES,
        ) {
            self.dropped_oldest = true;
        }
        expansion
    }

    fn restore_entries(&mut self, entries: &[IdentifiedHistoryEntry], limit: usize) {
        self.restore_child_metadata(entries);
        let namespaced = namespace_child_entries(&self.snapshot.id, entries);
        let restored = if self.live() {
            RestoredHistory::Open {
                results: namespaced
                    .iter()
                    .filter_map(|identified| match &identified.entry {
                        HistoryEntry::Message(message) => message.tool_call_id.clone(),
                        HistoryEntry::ToolCancelled { tool_call_id, .. } => {
                            Some(tool_call_id.as_str().to_string())
                        }
                        HistoryEntry::TurnInterrupted { .. }
                        | HistoryEntry::AgentTransition { .. }
                        | HistoryEntry::Summary { .. }
                        | HistoryEntry::Attachment { .. } => None,
                    })
                    .collect(),
                assistant_saved: matches!(
                    namespaced.last().map(|identified| &identified.entry),
                    Some(HistoryEntry::Message(message)) if message.role == Role::Assistant
                ),
                saved_requests: namespaced
                    .iter()
                    .rev()
                    .filter_map(|identified| match &identified.entry {
                        HistoryEntry::Message(message) => Some(message),
                        HistoryEntry::ToolCancelled { .. }
                        | HistoryEntry::TurnInterrupted { .. }
                        | HistoryEntry::AgentTransition { .. }
                        | HistoryEntry::Summary { .. }
                        | HistoryEntry::Attachment { .. } => None,
                    })
                    .take_while(|message| message.role != Role::User)
                    .filter(|message| message.role == Role::Assistant)
                    .filter_map(|message| {
                        Some(SavedRequest {
                            calls: message
                                .tool_calls
                                .iter()
                                .map(|call| call.id.as_str().to_string())
                                .collect(),
                            reasoning: message.reasoning.clone()?,
                            answered: !message.content.trim().is_empty(),
                        })
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect(),
            }
        } else {
            RestoredHistory::Complete
        };
        let plain = namespaced
            .into_iter()
            .map(|identified| identified.entry)
            .collect::<Vec<_>>();
        // Replay sees every entry so a result keeps the name and arguments of
        // a declaration older than the retained window.
        let mut blocks = crate::ui::transcript::replay::restore_entries(
            &plain,
            limit.saturating_add(1),
            self.transcript.activity_detail(),
            self.transcript.workspace_root(),
        );
        if blocks.len() > limit {
            blocks.remove(0);
            self.dropped_oldest = true;
        }
        self.transcript.clear_transcript();
        self.transcript.drop_restored_live(&restored);
        for block in blocks {
            self.transcript.cement(block);
        }
        if self.transcript.enforce_child_limits(
            MAX_CHILD_TRANSCRIPT_ITEMS,
            MAX_CHILD_TRANSCRIPT_BYTES,
            MAX_CHILD_LIVE_TEXT_BYTES,
        ) {
            self.dropped_oldest = true;
        }
        self.transcript_error = None;
    }

    fn restore_child_metadata(&mut self, entries: &[IdentifiedHistoryEntry]) {
        let update_plan_tool = pluto_engine::tools::plan::UpdatePlanTool.name();
        let mut tool_count = 0usize;
        let mut pending_plan_calls = HashSet::new();
        let mut latest_plan = None;

        for identified in entries {
            match &identified.entry {
                HistoryEntry::Message(message) => match message.role {
                    Role::Assistant => {
                        tool_count = tool_count.saturating_add(message.tool_calls.len());
                        pending_plan_calls.clear();
                        pending_plan_calls.extend(
                            message
                                .tool_calls
                                .iter()
                                .filter(|call| call.name == update_plan_tool)
                                .map(|call| call.id.as_str().to_string()),
                        );
                    }
                    Role::Tool => {
                        if let Some(call_id) = message.tool_call_id.as_deref()
                            && pending_plan_calls.remove(call_id)
                            && message.tool_status == Some(ToolOutcome::Ok)
                        {
                            match serde_json::from_str::<PlanReport>(&message.content) {
                                Ok(report) => latest_plan = Some(report),
                                Err(error) => tracing::warn!(
                                    %error,
                                    subagent_id = %self.snapshot.id,
                                    "could not restore child update_plan result"
                                ),
                            }
                        }
                    }
                    Role::User | Role::System => {}
                },
                HistoryEntry::ToolCancelled { tool_call_id, .. } => {
                    pending_plan_calls.remove(tool_call_id.as_str());
                }
                HistoryEntry::TurnInterrupted { .. }
                | HistoryEntry::AgentTransition { .. }
                | HistoryEntry::Summary { .. }
                | HistoryEntry::Attachment { .. } => {}
            }
        }

        self.tool_count = Some(self.tool_count.unwrap_or_default().max(tool_count));
        if !self.plan_updated_live {
            self.plan = latest_plan;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SubagentUiState {
    children: BTreeMap<SubagentId, ChildView>,
    conversation_ordinals: BTreeMap<String, u16>,
    order: Vec<SubagentId>,
    live_order: Vec<SubagentId>,
    selected: Option<SubagentId>,
    expanded: Option<SubagentId>,
    pending_approvals: VecDeque<ApprovalState>,
    approval_keys: HashSet<(SubagentId, String)>,
    dispatched_calls: HashSet<(MessageId, String)>,
    attached_children: HashSet<SubagentId>,
    /// Animation frame for child rows. The root turn's tick stops when the
    /// root goes idle, but a live child keeps working.
    tick: usize,
}

impl SubagentUiState {
    pub(crate) fn contains(&self, id: &SubagentId) -> bool {
        self.children.contains_key(id)
    }

    pub(crate) fn handle_event(
        &mut self,
        id: SubagentId,
        ordinal: u16,
        event: SubagentEvent,
        detail: ActivityDetail,
        workspace_root: Option<PathBuf>,
    ) -> Option<(u64, u64)> {
        if !matches!(&event, SubagentEvent::Spawned { .. }) {
            let Some(child) = self.children.get(&id) else {
                tracing::warn!(subagent_id = %id, ordinal, "ignored child event for unknown child");
                return None;
            };
            if child.snapshot.ordinal != ordinal {
                tracing::warn!(
                    subagent_id = %id,
                    expected_ordinal = child.snapshot.ordinal,
                    ordinal,
                    "ignored child event with mismatched ordinal"
                );
                return None;
            }
        }
        let mut session_usage = None;
        match event {
            SubagentEvent::Spawned {
                snapshot,
                occurrence,
                model,
                child_session_id,
            } => {
                if snapshot.id != id || snapshot.ordinal != ordinal {
                    tracing::warn!(subagent_id = %id, ordinal, "ignored child spawn with mismatched envelope");
                    return None;
                }
                if self.children.contains_key(&id) {
                    tracing::warn!(subagent_id = %id, "ignored duplicate child spawn event");
                    return None;
                }
                self.insert(ChildView::spawned(
                    snapshot,
                    occurrence,
                    model,
                    child_session_id,
                    detail,
                    workspace_root,
                ));
            }
            SubagentEvent::State(snapshot) => {
                if let Some(child) = self.children.get_mut(&id) {
                    child.update_snapshot(snapshot);
                }
                self.refresh_live_order();
            }
            SubagentEvent::Inner(event) => match *event {
                AgentEvent::ApprovalRequested {
                    request_id, calls, ..
                } => {
                    if self.children.get(&id).is_some_and(ChildView::live)
                        && self.approval_keys.insert((id.clone(), request_id.clone()))
                    {
                        self.pending_approvals.push_back(ApprovalState::new(
                            ApprovalSource::Subagent(id),
                            request_id,
                            calls,
                        ));
                    }
                }
                event => {
                    let tick = self.tick;
                    if let Some(child) = self.children.get_mut(&id)
                        && child.live()
                    {
                        session_usage = child.on_inner(event, tick);
                    }
                }
            },
            SubagentEvent::Terminal {
                snapshot,
                outcome,
                usage,
            } => {
                if let Some(child) = self.children.get_mut(&id) {
                    if !child.terminal_reconciled {
                        session_usage = Some(child.tokens.reconcile_cumulative(usage));
                        child.terminal_reconciled = true;
                        child.update_snapshot(snapshot);
                        child.outcome = Some(outcome);
                    } else {
                        tracing::warn!(subagent_id = %id, "ignored duplicate child terminal event");
                    }
                }
                self.refresh_live_order();
            }
            SubagentEvent::Cleanup(events) => {
                use pluto_engine::tools::subagent::CleanupEventOutcome;
                for event in events {
                    let finalized = matches!(event.outcome, CleanupEventOutcome::Finalized);
                    let text = match event.outcome {
                        CleanupEventOutcome::Finalized => "Child cleanup finished".to_string(),
                        CleanupEventOutcome::FinalizationFailed => {
                            "Child result could not be saved; retrying and holding admission until storage confirms recovery"
                                .to_string()
                        }
                        CleanupEventOutcome::Aborted => "Child task was aborted".to_string(),
                        CleanupEventOutcome::Panicked { .. } => {
                            "Child task panicked during cleanup".to_string()
                        }
                        CleanupEventOutcome::Incomplete(reason) => {
                            format!("Child cleanup is incomplete: {reason:?}")
                        }
                    };
                    if let Some(child) = self.children.get_mut(&event.id) {
                        if finalized {
                            child.recovery_pending = false;
                        }
                        child.record_lifecycle(text);
                    }
                }
            }
            SubagentEvent::ApprovalWithdrawn { .. }
            | SubagentEvent::MessageRouted { .. }
            | SubagentEvent::MessageRejected { .. } => {}
        }
        session_usage
    }

    pub(crate) fn queue_approval_front(&mut self, approval: ApprovalState) {
        if let Some(id) = approval.subagent_id() {
            self.approval_keys
                .insert((id.clone(), approval.request_id().to_string()));
        }
        self.pending_approvals.push_front(approval);
    }

    pub(crate) fn take_next_approval(&mut self) -> Option<ApprovalState> {
        self.pending_approvals.pop_front()
    }

    pub(crate) fn remove_approvals(&mut self, id: &SubagentId, request_id: Option<&str>) {
        self.pending_approvals.retain(|approval| {
            approval.subagent_id() != Some(id)
                || request_id.is_some_and(|request| approval.request_id() != request)
        });
        self.approval_keys.retain(|(child_id, key)| {
            child_id != id || request_id.is_some_and(|request| key != request)
        });
    }

    pub(crate) fn remove_approval_key(&mut self, id: &SubagentId, request_id: &str) {
        self.approval_keys
            .remove(&(id.clone(), request_id.to_string()));
    }

    pub(crate) fn restore_records(
        &mut self,
        records: impl IntoIterator<Item = SubagentRecord>,
        detail: ActivityDetail,
        workspace_root: Option<PathBuf>,
    ) {
        for record in records {
            let id = record.id.clone();
            if self.children.contains_key(&id) {
                continue;
            }
            self.insert(ChildView::restored(record, detail, workspace_root.clone()));
        }
    }

    pub(crate) fn note_tool_batch(
        &mut self,
        issuing_message_id: MessageId,
        calls: &[ToolBatchCall],
    ) {
        for call in calls.iter().filter(|call| call.name == "delegate") {
            self.dispatched_calls
                .insert((issuing_message_id, call.id.clone()));
        }
    }

    pub(crate) fn note_identified_entries(&mut self, entries: &[IdentifiedHistoryEntry]) {
        for identified in entries {
            let HistoryEntry::Message(message) = &identified.entry else {
                continue;
            };
            if message.role != Role::Assistant {
                continue;
            }
            for call in message
                .tool_calls
                .iter()
                .filter(|call| call.name == "delegate")
            {
                self.dispatched_calls
                    .insert((identified.id, call.id.as_str().to_string()));
            }
        }
    }

    pub(crate) fn take_dispatched_occurrence(&mut self, occurrence: &ToolCallOccurrence) -> bool {
        self.dispatched_calls.remove(&(
            occurrence.issuing_message_id,
            occurrence.call_id.as_str().to_string(),
        ))
    }

    pub(crate) fn mark_attached(&mut self, id: &SubagentId) -> bool {
        self.attached_children.insert(id.clone())
    }

    fn insert(&mut self, child: ChildView) {
        self.conversation_ordinals
            .entry(child.conversation_session_id().to_owned())
            .and_modify(|ordinal| *ordinal = (*ordinal).min(child.snapshot.ordinal))
            .or_insert(child.snapshot.ordinal);
        let id = child.snapshot.id.clone();
        self.order.push(id.clone());
        self.children.insert(id, child);
        self.order.sort_by_key(|key| {
            self.children
                .get(key)
                .map_or(u16::MAX, |item| item.snapshot.ordinal)
        });
        self.refresh_live_order();
    }

    fn refresh_live_order(&mut self) {
        self.live_order = self
            .order
            .iter()
            .filter(|id| self.children.get(*id).is_some_and(ChildView::live))
            .cloned()
            .collect();
    }

    pub(crate) fn get(&self, id: &SubagentId) -> Option<&ChildView> {
        self.children.get(id)
    }

    /// Every child this session knows about, in ordinal order.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &SubagentId> {
        self.order.iter()
    }

    /// Collapse repeated runs of one child session into a single conversation
    /// row. The latest ordinal supplies the current state and action target.
    pub(crate) fn conversations(&self) -> Vec<SubagentConversation> {
        let mut latest = BTreeMap::<&str, &ChildView>::new();
        for id in &self.order {
            let Some(child) = self.children.get(id) else {
                continue;
            };
            let key = child.conversation_session_id();
            latest.insert(key, child);
        }
        let mut conversations = latest
            .into_iter()
            .map(|(session_id, child)| SubagentConversation {
                session_id: session_id.to_owned(),
                id: child.snapshot.id.clone(),
                ordinal: self.conversation_ordinal(child),
                target_ordinal: child.snapshot.ordinal,
                agent: child.snapshot.agent.clone(),
                title: child.snapshot.title.clone(),
                status: child.snapshot.status.clone(),
            })
            .collect::<Vec<_>>();
        conversations.sort_by(|left, right| {
            left.ordinal
                .cmp(&right.ordinal)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        conversations
    }

    fn continuation_after(&self, source_id: &SubagentId) -> Option<&ChildView> {
        let source = self.children.get(source_id)?;
        let conversation_session_id = source.conversation_session_id();
        self.order
            .iter()
            .filter_map(|id| self.children.get(id))
            .find(|child| {
                child.snapshot.ordinal > source.snapshot.ordinal
                    && child.conversation_session_id() == conversation_session_id
            })
    }

    pub(crate) fn continuation_finished_after(&self, source_id: &SubagentId) -> bool {
        self.continuation_after(source_id)
            .is_some_and(|continuation| !continuation.live())
    }

    pub(crate) fn is_finished_continuation(
        &self,
        source_id: &SubagentId,
        terminal_id: &SubagentId,
        terminal_run_ordinal: u16,
    ) -> bool {
        self.continuation_after(source_id)
            .is_some_and(|continuation| {
                continuation.snapshot.id == *terminal_id
                    && continuation.snapshot.ordinal == terminal_run_ordinal
                    && !continuation.live()
            })
    }

    fn conversation_ordinal(&self, child: &ChildView) -> u16 {
        self.conversation_ordinals
            .get(child.conversation_session_id())
            .copied()
            .unwrap_or(child.snapshot.ordinal)
    }

    pub(crate) fn band_children(&self) -> impl Iterator<Item = &ChildView> {
        self.live_order
            .iter()
            .filter_map(|id| self.children.get(id))
            .chain(self.selected_child().filter(|child| !child.live()))
    }

    pub(crate) fn selected(&self) -> Option<&SubagentId> {
        self.selected.as_ref()
    }

    pub(crate) fn select(&mut self, id: &SubagentId) -> bool {
        if !self.children.contains_key(id) {
            return false;
        }
        self.selected = Some(id.clone());
        true
    }

    pub(crate) fn selected_child(&self) -> Option<&ChildView> {
        self.selected.as_ref().and_then(|id| self.children.get(id))
    }

    pub(crate) fn expanded_child(&self) -> Option<&ChildView> {
        self.expanded.as_ref().and_then(|id| self.children.get(id))
    }

    /// Expand the selected child's latest clipped block and return the
    /// expansion's item id.
    pub(crate) fn expand_selected_output(&mut self) -> Option<u64> {
        self.selected
            .as_ref()
            .and_then(|id| self.children.get_mut(id))
            .and_then(ChildView::expand_latest)
    }

    pub(crate) fn cycle_selection(&mut self, forward: bool) -> Option<SubagentId> {
        let ids = self
            .order
            .iter()
            .filter_map(|id| self.children.get(id))
            .map(|child| child.snapshot.id.clone())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            self.selected = None;
            return None;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|selected| ids.iter().position(|id| id == selected));
        let next = match (current, forward) {
            (None, true) => Some(0),
            (None, false) => Some(ids.len() - 1),
            (Some(index), true) if index + 1 < ids.len() => Some(index + 1),
            (Some(_), true) => None,
            (Some(index), false) if index > 0 => Some(index - 1),
            (Some(_), false) => None,
        };
        self.selected = next.map(|index| ids[index].clone());
        self.selected.clone()
    }

    pub(crate) fn toggle_inspection(&mut self, id: &SubagentId) -> bool {
        if self.expanded.as_ref() == Some(id) {
            self.expanded = None;
            return false;
        }
        if self.children.contains_key(id) {
            self.expanded = Some(id.clone());
            return true;
        }
        false
    }

    /// Start a transcript load for `id` in the current child generation.
    pub(crate) fn request_transcript(&mut self, id: &SubagentId) -> Option<UiEffect> {
        let child = self.children.get_mut(id)?;
        child.invalidate_transcript_request();
        Some(UiEffect::LoadSubagentTranscript {
            id: id.clone(),
            request: child.transcript_request,
        })
    }

    /// Install a load's result if no newer request or child transcript event
    /// has advanced the generation.
    pub(crate) fn install_transcript(
        &mut self,
        id: &SubagentId,
        request: TranscriptRequestId,
        result: Result<Vec<IdentifiedHistoryEntry>, String>,
        limit: usize,
    ) -> bool {
        let Some(child) = self.children.get_mut(id) else {
            return false;
        };
        if child.transcript_request != request {
            tracing::debug!(subagent_id = %id, "discarded a stale child transcript load");
            return false;
        }
        match result {
            Ok(entries) => {
                child.restore_entries(&entries, limit);
                true
            }
            Err(error) => {
                child.transcript_error = Some(bounded(&error));
                false
            }
        }
    }
}

impl super::Screen {
    pub(crate) fn subagents(&self) -> &SubagentUiState {
        &self.subagents
    }

    /// Hand the transcript the child facts this call's row will need, before
    /// the transcript has a chance to cement one.
    ///
    /// Here rather than in the transcript because child records are the
    /// transcript's sibling, not its own state — and here rather than in the
    /// renderer because a cemented row has already reached the terminal and
    /// must stop changing. `output` is empty while the call is in flight,
    /// which still joins a `subagent_send` or `subagent_cancel`: those name
    /// their children in the arguments.
    pub(crate) fn note_call_children(&mut self, name: &str, args: &str, output: &str) {
        for id in crate::ui::toolview::named_children(name, args, output) {
            let Ok(parsed) = id.parse::<SubagentId>() else {
                tracing::warn!(
                    subagent_id = id,
                    tool = name,
                    "subagent call named a child by a value that is not an id"
                );
                continue;
            };
            let Some(child) = self.subagents.get(&parsed) else {
                continue;
            };
            let facts = child_facts(child);
            self.transcript.note_child(id, facts);
        }
    }

    pub(crate) fn selected_subagent(&self) -> Option<&SubagentId> {
        self.subagents.selected()
    }

    pub(crate) fn subagent_conversations(&self) -> Vec<SubagentConversation> {
        self.subagents.conversations()
    }

    pub(crate) fn subagent_conversation_count(&self) -> usize {
        self.subagents.conversation_ordinals.len()
    }

    pub(crate) fn subagent_conversation_ordinal(&self, child: &ChildView) -> u16 {
        self.subagents.conversation_ordinal(child)
    }

    pub(crate) fn selected_subagent_is_live(&self) -> bool {
        self.subagents.selected_child().is_some_and(ChildView::live)
    }

    /// Whether a child is still working, so its rows keep animating.
    pub(crate) fn has_live_subagent(&self) -> bool {
        !self.subagents.live_order.is_empty()
    }

    pub(crate) fn subagent_tick(&self) -> usize {
        self.subagents.tick
    }

    pub(crate) fn advance_subagent_tick(&mut self) {
        if self.has_live_subagent() {
            self.subagents.tick = self.subagents.tick.wrapping_add(1);
        }
    }

    pub(crate) fn selected_subagent_child(&self) -> Option<&ChildView> {
        self.subagents.selected_child()
    }

    pub(crate) fn expanded_subagent_child(&self) -> Option<&ChildView> {
        self.subagents.expanded_child()
    }

    pub(crate) fn child(&self, id: &SubagentId) -> Option<&ChildView> {
        self.subagents.get(id)
    }

    pub(crate) fn cycle_subagent_selection(&mut self, forward: bool) -> Option<SubagentId> {
        self.subagents.cycle_selection(forward)
    }

    pub(crate) fn select_subagent_for_inspection(&mut self) -> Option<(SubagentId, bool)> {
        let id = self.subagents.selected()?.clone();
        let opened = self.subagents.toggle_inspection(&id);
        Some((id, opened))
    }

    pub(crate) fn on_subagent_event(&mut self, id: SubagentId, ordinal: u16, event: SubagentEvent) {
        let valid_envelope = match &event {
            SubagentEvent::Spawned {
                snapshot,
                occurrence,
                ..
            } => {
                snapshot.id == id
                    && snapshot.ordinal == ordinal
                    && occurrence.parent_session_id == self.session_id
            }
            SubagentEvent::State(snapshot) | SubagentEvent::Terminal { snapshot, .. } => {
                snapshot.id == id && snapshot.ordinal == ordinal
            }
            _ => true,
        };
        if !valid_envelope {
            tracing::warn!(subagent_id = %id, ordinal, "ignored child event with mismatched identity");
            return;
        }
        let withdrawal = match &event {
            SubagentEvent::ApprovalWithdrawn { request_id } => Some(request_id.clone()),
            _ => None,
        };
        let terminal = matches!(&event, SubagentEvent::Terminal { .. });
        let terminal_run_ordinal = match &event {
            SubagentEvent::State(snapshot)
                if matches!(&snapshot.status, SubagentStatus::Finished(_)) =>
            {
                Some(snapshot.ordinal)
            }
            SubagentEvent::Terminal { snapshot, .. } => Some(snapshot.ordinal),
            _ => None,
        };
        let had_terminal_outcome = self
            .subagents
            .get(&id)
            .is_some_and(|child| child.outcome().is_some());
        let is_new =
            matches!(&event, SubagentEvent::Spawned { .. }) && !self.subagents.contains(&id);
        let spawn_attachment = match &event {
            SubagentEvent::Spawned {
                snapshot,
                occurrence,
                ..
            } if is_new => Some((
                snapshot.id.clone(),
                snapshot.ordinal,
                occurrence.clone(),
                snapshot.agent.clone(),
                snapshot.title.clone(),
            )),
            _ => None,
        };
        let detail = self.transcript.activity_detail();
        let usage = self.subagents.handle_event(
            id.clone(),
            ordinal,
            event,
            detail,
            self.transcript
                .workspace_root()
                .map(|root| root.to_path_buf()),
        );
        if let Some((input_tokens, output_tokens)) = usage {
            self.tokens
                .record_auxiliary_usage(input_tokens, output_tokens);
        }
        // Update the live child index before a held batch cements its row;
        // already cemented blocks keep their frozen snapshots.
        if let Some(child) = self.subagents.get(&id) {
            let facts = child_facts(child);
            self.transcript.note_child(id.as_str(), facts);
        }
        if let Some((child_id, child_ordinal, occurrence, agent, title)) = spawn_attachment {
            self.attach_child_to_occurrence(&child_id, child_ordinal, &occurrence, &agent, &title);
        }
        if let Some(request_id) = withdrawal {
            self.subagents
                .remove_approvals(&id, Some(request_id.as_str()));
            if self.modals.approval().is_some_and(|approval| {
                approval.subagent_id() == Some(&id) && approval.request_id() == request_id.as_str()
            }) {
                self.modals.close_approval();
            }
        }
        if terminal {
            self.subagents.remove_approvals(&id, None);
            if self
                .modals
                .approval()
                .is_some_and(|approval| approval.subagent_id() == Some(&id))
            {
                self.modals.close_approval();
            }
            if !had_terminal_outcome {
                self.cement_child_outcome(&id);
            }
        }
        if let Some(terminal_run_ordinal) = terminal_run_ordinal {
            self.clear_finished_follow_up_notice(&id, terminal_run_ordinal);
        }
        self.promote_child_approval();
    }

    fn attach_child_to_occurrence(
        &mut self,
        id: &SubagentId,
        ordinal: u16,
        occurrence: &ToolCallOccurrence,
        agent: &str,
        title: &str,
    ) {
        if occurrence.parent_session_id != self.session_id {
            tracing::warn!(
                subagent_id = %id,
                expected_parent = %self.session_id,
                actual_parent = %occurrence.parent_session_id,
                "ignored child attachment from a different root session"
            );
            return;
        }
        if !self.subagents.take_dispatched_occurrence(occurrence) {
            tracing::warn!(
                subagent_id = %id,
                issuing_message_id = occurrence.issuing_message_id.as_i64(),
                "ignored child attachment without a matching root delegate call"
            );
            return;
        }
        if !self.subagents.mark_attached(id) {
            return;
        }
        self.transcript.cement(LiveContent::ChildAttachment {
            id: id.clone(),
            ordinal,
            agent: clean_display(agent, 48),
            title: clean_display(title, 120),
            issuing_message_id: occurrence.issuing_message_id,
            call_id: occurrence.call_id.clone(),
        });
    }

    fn cement_child_outcome(&mut self, id: &SubagentId) {
        let Some(child) = self.subagents.get(id) else {
            return;
        };
        if child.outcome().is_none() {
            return;
        }
        let SubagentStatus::Finished(status) = &child.snapshot.status else {
            return;
        };
        let ordinal = self.subagents.conversation_ordinal(child);
        self.transcript.cement(LiveContent::ChildOutcome {
            ordinal,
            title: clean_display(&child.snapshot.title, 120),
            follow_up: child.snapshot.ordinal != ordinal,
            status: *status,
        });
    }

    pub(crate) fn restore_subagents(&mut self, records: impl IntoIterator<Item = SubagentRecord>) {
        for record in records {
            let id = record.id.clone();
            if record.parent_session_id != self.session_id {
                tracing::warn!(
                    subagent_id = %id,
                    expected_parent = %self.session_id,
                    actual_parent = %record.parent_session_id,
                    "ignored restored child from a different root session"
                );
                continue;
            }
            if record.occurrence.parent_session_id != self.session_id {
                tracing::warn!(
                    subagent_id = %id,
                    expected_parent = %self.session_id,
                    actual_parent = %record.occurrence.parent_session_id,
                    "ignored restored child occurrence from a different root session"
                );
                continue;
            }
            if self.subagents.contains(&id) {
                continue;
            }
            let restored_usage = (
                record.input_tokens.unwrap_or_default(),
                record.output_tokens.unwrap_or_default(),
            );
            self.attach_child_to_occurrence(
                &record.id,
                record.ordinal,
                &record.occurrence,
                &record.agent,
                &record.title,
            );
            self.subagents.restore_records(
                std::iter::once(record),
                self.transcript.activity_detail(),
                self.transcript
                    .workspace_root()
                    .map(|root| root.to_path_buf()),
            );
            self.cement_child_outcome(&id);
            self.tokens
                .record_auxiliary_usage(restored_usage.0, restored_usage.1);
        }
        // The restored transcript cemented before these records arrived —
        // `note_identified_entries` has to run first, because a child
        // attachment needs its root delegate call — so every subagent row in
        // it froze with nothing to join. Re-freeze them now, which is sound
        // only because this is bootstrap and no frame has been emitted yet.
        for id in self.subagents.ids().cloned().collect::<Vec<_>>() {
            if let Some(child) = self.subagents.get(&id) {
                let facts = child_facts(child);
                self.transcript.note_child(id.as_ref(), facts);
            }
        }
        self.transcript.rejoin_cemented_children();
    }

    #[cfg(test)]
    pub(crate) fn age_subagent_for_test(&mut self, id: &SubagentId, elapsed: Duration) {
        if let Some(child) = self.subagents.children.get_mut(id) {
            child.age_for_test(elapsed);
        }
    }

    pub(crate) fn request_subagent_transcript(&mut self, id: &SubagentId) -> Option<UiEffect> {
        self.subagents.request_transcript(id)
    }

    pub(crate) fn install_subagent_transcript(
        &mut self,
        id: &SubagentId,
        request: TranscriptRequestId,
        result: Result<Vec<IdentifiedHistoryEntry>, String>,
    ) {
        let replaced = self.subagents.install_transcript(id, request, result, 64);
        if replaced && self.subagents.selected() == Some(id) {
            self.rebase_child_session_after_reload();
        }
    }

    pub(crate) fn show_root_approval(
        &mut self,
        issuing_message_id: MessageId,
        request_id: String,
        calls: Vec<pluto_engine::agent::ApprovalCall>,
    ) {
        if let Some(previous) = self.modals.take_approval()
            && previous.subagent_id().is_some()
        {
            self.subagents.queue_approval_front(previous);
        }
        self.modals.set_approval(ApprovalState::new(
            ApprovalSource::Root { issuing_message_id },
            request_id,
            calls,
        ));
    }

    pub(crate) fn promote_child_approval(&mut self) {
        if self.modals.approval().is_some() {
            return;
        }
        if let Some(approval) = self.subagents.take_next_approval() {
            self.modals.set_approval(approval);
        }
    }
}

pub(crate) fn clean_display(title: &str, limit: usize) -> String {
    title
        .chars()
        .filter(|character| !character.is_control())
        .take(limit)
        .collect()
}

fn bounded(value: &str) -> String {
    bounded_child_text(value, CHILD_NOTICE_BYTES)
}

fn bounded_child_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes.saturating_sub('…'.len_utf8());
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}…", &value[..end])
}

fn child_call_id(id: &SubagentId, message_id: MessageId, provider_call_id: &str) -> String {
    format!(
        "child:{}:message:{}:call:{}:{}",
        id,
        message_id.as_i64(),
        provider_call_id.len(),
        provider_call_id
    )
}

fn namespace_child_entries(
    child_id: &SubagentId,
    entries: &[IdentifiedHistoryEntry],
) -> Vec<IdentifiedHistoryEntry> {
    let mut issuing_message_id = None;
    entries
        .iter()
        .map(|identified| {
            let mut identified = identified.clone();
            match &mut identified.entry {
                HistoryEntry::Message(message) if message.role == Role::Assistant => {
                    if !message.tool_calls.is_empty() {
                        issuing_message_id = Some(identified.id);
                    }
                    for call in &mut message.tool_calls {
                        call.id = child_call_id(child_id, identified.id, call.id.as_str()).into();
                    }
                }
                HistoryEntry::Message(Message {
                    role: Role::Tool,
                    tool_call_id: Some(provider_id),
                    ..
                }) => {
                    *provider_id = child_call_id(
                        child_id,
                        issuing_message_id.unwrap_or(identified.id),
                        provider_id,
                    );
                }
                HistoryEntry::ToolCancelled { tool_call_id, .. } => {
                    let provider_id = tool_call_id.as_str();
                    let namespaced = child_call_id(
                        child_id,
                        issuing_message_id.unwrap_or(identified.id),
                        provider_id,
                    );
                    *tool_call_id = namespaced.into();
                }
                _ => {}
            }
            identified
        })
        .collect()
}

pub(crate) fn elapsed_label(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 60 {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

/// What a subagent row needs about a child, derived from the records in one
/// place so the live path and the restore pass cannot disagree.
///
/// The agent name is bounded and stripped here, the same way every other child
/// label in this file is, so a row and a child attachment cannot differ on
/// what an agent is called.
fn child_facts(child: &ChildView) -> crate::ui::toolview::subagent::ChildFacts {
    crate::ui::toolview::subagent::ChildFacts {
        ordinal: child.snapshot.ordinal,
        agent: clean_display(&child.snapshot.agent, 48),
    }
}

pub(crate) fn status_label(status: &SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Working => "Working",
        SubagentStatus::WaitingApproval => "Waiting for approval",
        SubagentStatus::WaitingWriter { .. } => "Waiting to write",
        SubagentStatus::Cancelling => "Cancelling",
        SubagentStatus::RecoveryPending => "Needs recovery",
        SubagentStatus::Finished(status) => match status {
            SubagentTerminalStatus::Completed => "Finished",
            SubagentTerminalStatus::Cancelled => "Cancelled",
            SubagentTerminalStatus::Killed => "Killed",
            SubagentTerminalStatus::Failed => "Failed",
            SubagentTerminalStatus::BudgetExhausted => "Budget exhausted",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{ChildView, SubagentUiState, status_label};
    use crate::ui::screen::Screen;
    use crate::ui::transcript::ActivityDetail;
    use crate::ui::transcript::LiveContent;
    use pluto_engine::agent::{AgentEvent, ToolBatchCall};
    use pluto_engine::history::ToolCallOccurrence;
    use pluto_engine::history::{
        HistoryEntry, IdentifiedHistoryEntry, Message, MessageId, NoticeState, Role, SubagentMode,
        SubagentRecord, SubagentRecordStatus, SubagentTerminalStatus,
    };
    use pluto_engine::identity::SubagentId;
    use pluto_engine::providers::{ToolCall, ToolCallId};
    use pluto_engine::tools::subagent::{SubagentSnapshot, SubagentStatus};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn child_status_labels_hide_internal_writer_identity() {
        assert_eq!(
            status_label(&SubagentStatus::WaitingApproval),
            "Waiting for approval"
        );
        assert_eq!(
            status_label(&SubagentStatus::WaitingWriter {
                holder: pluto_engine::identity::WriterId::Root,
            }),
            "Waiting to write"
        );
        assert_eq!(
            status_label(&SubagentStatus::Finished(
                SubagentTerminalStatus::BudgetExhausted,
            )),
            "Budget exhausted"
        );
    }

    fn child(ordinal: u16) -> ChildView {
        let id = SubagentId::try_from(format!("sa_{ordinal:032x}")).unwrap();
        ChildView::spawned(
            SubagentSnapshot {
                id,
                ordinal,
                agent: "review".into(),
                title: format!("Review {ordinal}"),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Working,
            },
            ToolCallOccurrence {
                parent_session_id: "root".into(),
                issuing_message_id: 1.into(),
                call_id: ToolCallId::from(format!("call-{ordinal}")),
            },
            "model".into(),
            format!("child-{ordinal}"),
            ActivityDetail::Compact,
            None,
        )
    }

    #[test]
    fn child_events_live_in_an_independent_transcript_and_selection_cycles_root() {
        let mut state = SubagentUiState::default();
        state.insert(child(1));
        state.insert(child(2));
        let first = state.cycle_selection(true).expect("first child selected");
        assert_eq!(state.selected(), Some(&first));
        assert!(state.cycle_selection(false).is_none());
        assert_eq!(state.selected(), None);
    }

    #[test]
    fn terminal_child_elapsed_time_stays_fixed_live_and_after_restore() {
        let mut live = child(4);
        std::thread::sleep(Duration::from_millis(5));
        let id = live.snapshot.id.clone();
        live.update_snapshot(SubagentSnapshot {
            id,
            ordinal: 4,
            agent: "review".into(),
            title: "Review 4".into(),
            mode: SubagentMode::Spawn,
            status: SubagentStatus::Finished(SubagentTerminalStatus::Completed),
        });
        let finished_elapsed = live.elapsed();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(live.elapsed(), finished_elapsed);

        let started_at = UNIX_EPOCH + Duration::from_secs(10_000);
        let ended_at = started_at + Duration::from_secs(7);
        let restored_id = SubagentId::try_from(format!("sa_{:032x}", 5)).unwrap();
        let restored = ChildView::restored(
            SubagentRecord {
                id: restored_id.clone(),
                parent_session_id: "root".into(),
                child_session_id: "child-5".into(),
                continuation_of: None,
                history_start_message_id: 0.into(),
                ordinal: 5,
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".into(),
                    issuing_message_id: 5.into(),
                    call_id: ToolCallId::from("call-5"),
                },
                operation_id: None,
                agent: "review".into(),
                model: "model".into(),
                mode: SubagentMode::Spawn,
                notice: NoticeState::Pending {
                    kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                    notice_id: pluto_engine::history::NoticeId::for_subagent(&restored_id),
                },
                prompt: "inspect".into(),
                title: "Review 5".into(),
                status: SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed),
                outcome: None,
                input_tokens: None,
                output_tokens: None,
                started_at,
                ended_at: Some(ended_at),
                retired_at: Some(ended_at + Duration::from_secs(1)),
            },
            ActivityDetail::Compact,
            None,
        );
        assert_eq!(restored.elapsed(), Duration::from_secs(7));
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(restored.elapsed(), Duration::from_secs(7));
    }

    #[test]
    fn restored_child_attachments_keep_the_exact_issuing_message_id() {
        fn record(id: SubagentId, ordinal: u16, message_id: MessageId) -> SubagentRecord {
            SubagentRecord {
                id: id.clone(),
                parent_session_id: "root".to_string(),
                child_session_id: format!("child-{ordinal}"),
                continuation_of: None,
                history_start_message_id: 0.into(),
                ordinal,
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".to_string(),
                    issuing_message_id: message_id,
                    call_id: ToolCallId::from("provider-reused-id"),
                },
                operation_id: None,
                agent: "review".to_string(),
                model: "test/model".to_string(),
                mode: SubagentMode::Spawn,
                notice: NoticeState::Pending {
                    kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                    notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
                },
                prompt: "inspect".to_string(),
                title: format!("Review {ordinal}"),
                status: SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed),
                outcome: None,
                input_tokens: None,
                output_tokens: None,
                started_at: std::time::SystemTime::now(),
                ended_at: Some(std::time::SystemTime::now()),
                retired_at: Some(std::time::SystemTime::now()),
            }
        }

        let call = || ToolCall {
            id: ToolCallId::from("provider-reused-id"),
            name: "delegate".to_string(),
            args: "{}".to_string().into(),
        };
        let first_message_id = MessageId::from(101);
        let second_message_id = MessageId::from(202);
        let mut screen = Screen::new();
        screen.start_session("root");
        screen.restore_identified_entries(
            &[
                IdentifiedHistoryEntry {
                    id: first_message_id,
                    entry: HistoryEntry::Message(Message {
                        role: Role::Assistant,
                        content: String::new(),
                        tool_call_id: None,
                        tool_calls: vec![call()],
                        reasoning: None,
                        tool_status: None,
                    }),
                },
                IdentifiedHistoryEntry {
                    id: second_message_id,
                    entry: HistoryEntry::Message(Message {
                        role: Role::Assistant,
                        content: String::new(),
                        tool_call_id: None,
                        tool_calls: vec![call()],
                        reasoning: None,
                        tool_status: None,
                    }),
                },
            ],
            20,
        );
        screen.restore_subagents([
            record(
                SubagentId::try_from(format!("sa_{:032x}", 1)).unwrap(),
                1,
                first_message_id,
            ),
            record(
                SubagentId::try_from(format!("sa_{:032x}", 2)).unwrap(),
                2,
                second_message_id,
            ),
        ]);

        let attachments = screen
            .transcript()
            .cemented()
            .iter()
            .filter_map(|item| match &item.content {
                LiveContent::ChildAttachment {
                    id,
                    issuing_message_id,
                    call_id,
                    ..
                } => Some((
                    id.clone(),
                    *issuing_message_id,
                    call_id.as_str().to_string(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].1, first_message_id);
        assert_eq!(attachments[1].1, second_message_id);
        assert_eq!(attachments[0].2, "provider-reused-id");
        assert_eq!(attachments[1].2, "provider-reused-id");
        assert_ne!(attachments[0].0, attachments[1].0);
    }

    #[test]
    fn live_child_attachment_uses_the_issuing_tool_batch_message_id() {
        let id = SubagentId::try_from(format!("sa_{:032x}", 3)).unwrap();
        let mut screen = Screen::new();
        screen.start_session("root");
        screen.on_event(AgentEvent::ToolBatch {
            issuing_message_id: MessageId::from(303),
            calls: vec![ToolBatchCall {
                id: "reused-provider-id".to_string(),
                name: "delegate".to_string(),
            }],
        });
        screen.on_subagent_event(
            id.clone(),
            3,
            pluto_engine::tools::subagent::SubagentEvent::Spawned {
                snapshot: pluto_engine::tools::subagent::SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 3,
                    agent: "review".to_string(),
                    title: "Review live call".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                },
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".to_string(),
                    issuing_message_id: MessageId::from(303),
                    call_id: ToolCallId::from("reused-provider-id"),
                },
                model: "test/model".to_string(),
                child_session_id: "child-live".to_string(),
            },
        );

        let attachments = screen
            .transcript()
            .cemented()
            .iter()
            .filter_map(|item| match &item.content {
                LiveContent::ChildAttachment {
                    id: attached_id,
                    issuing_message_id,
                    ..
                } => Some((attached_id, *issuing_message_id)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(attachments, vec![(&id, MessageId::from(303))]);
    }
}
