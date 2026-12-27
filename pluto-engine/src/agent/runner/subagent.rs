use super::AgentRunner;
use super::grants::SharedApprovalGrants;
use super::selection::AgentSelection;
use super::selection::ChildRuntimeSnapshot;
use super::turn::TurnState;
use crate::agent::AgentError;
use crate::agent::Result;
use crate::agent::budget::BudgetKind;
use crate::agent::budget::PromptTurnBudgetTracker;
use crate::agent::budget::SharedTokenCeiling;
use crate::agent::child::ChildActivitySink;
use crate::agent::child::ChildTerminalCause;
use crate::agent::child::ChildTerminalProposal;
use crate::agent::child::OperationChildrenSnapshot;
use crate::agent::child::SubagentRuntimeBridge;
use crate::agent::protocol::AgentEvent;
use crate::agent::protocol::AgentInput;
use crate::agent::protocol::ApprovalDecision;
use crate::agent::protocol::SteerRejection;
use crate::agent::protocol::SteerRequest;
use crate::agent::protocol::SubagentSteerAck;
use crate::history::CompletionNoticeKind;
use crate::history::DeliveryOutcome;
use crate::history::HistoryError;
use crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE;
use crate::history::MAX_SUBAGENT_PAGE_SIZE;
use crate::history::Message;
use crate::history::NoticeId;
use crate::history::NoticeState;
use crate::history::PendingCompletionNotice;
use crate::history::Role;
use crate::history::SubagentOperationScope;
use crate::history::SubagentRecordStatus;
use crate::identity::OperationId;
use crate::identity::RuntimeKey;
use crate::identity::SubagentId;
use crate::providers::StopReason;
use crate::providers::ToolCallId;
use crate::store::HistoryStore as _;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
// Three bounded retries cover transient history writes without holding the parent indefinitely.
pub(super) const MAX_COMPLETION_NOTICE_ATTEMPTS: u8 = 3;

pub(super) const COMPLETION_NOTICE_RETRY_BACKOFF: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub(super) struct OneRunMode {
    pub(super) actor_operation: OperationId,
    pub(super) seed: Mutex<Option<String>>,
    pub(super) activity: ChildActivitySink,
    pub(super) token_ceiling: Option<SharedTokenCeiling>,
    pub(super) source_usage: Arc<Mutex<crate::agent::BudgetUsage>>,
    pub(super) proposal: Arc<Mutex<Option<ChildTerminalProposal>>>,
    pub(super) producers: tokio_util::task::TaskTracker,
    pub(super) assistant_text: Mutex<String>,
}

#[derive(Debug, Default)]
pub(super) struct CompletionNoticeSweep {
    after_ordinal: Option<i64>,
    high_water_ordinal: Option<i64>,
}

#[derive(Debug, Default)]
pub(super) struct CompletionNoticeDelivery {
    delivered: HashSet<NoticeId>,
    unconfirmed: HashSet<NoticeId>,
    scan_failure: Option<CompletionNoticeScanFailure>,
    deferred: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionNoticeScanFailure {
    Query,
    HighWaterChanged,
    CursorDidNotAdvance,
    EmptyPage,
}

#[derive(Debug, Default)]
pub(super) struct OperationChildrenDurableSnapshot {
    pending_notices: Vec<PendingCompletionNotice>,
    delivered_notice_ids: HashSet<NoticeId>,
    persistence_failures: HashSet<SubagentId>,
    malformed_rows: Vec<(Option<SubagentId>, i64, String)>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingFinalAnswer {
    pub(super) response: String,
    pub(super) produced_text: bool,
    pub(super) stop_reason: Option<StopReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct OperationRecordFailureKey {
    id: Option<SubagentId>,
    ordinal: i64,
}

#[derive(Debug)]
pub(super) enum ChildrenWaitAction {
    Waiting { retry_at: Option<Instant> },
    Continue,
    Complete,
    Stop(BudgetKind),
}

impl OneRunMode {
    pub(super) fn try_admit<T>(&self, operation: impl FnOnce() -> T) -> Option<T> {
        self.activity.try_admit(operation)
    }

    pub(super) fn close_admission(&self) -> bool {
        if !self.activity.close_admission() {
            return false;
        }
        self.producers.close();
        true
    }

    pub(super) fn is_closed(&self) -> bool {
        self.activity.is_admission_closed()
    }

    pub(super) fn take_seed(&self) -> Option<String> {
        self.try_admit(|| {
            self.seed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        })
        .flatten()
    }

    pub(super) fn has_terminal_proposal(&self) -> bool {
        self.proposal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub(super) fn update_assistant_text(&self, chunk: &str) {
        let mut response = self
            .assistant_text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        response.push_str(chunk);
    }

    pub(super) fn source_usage_snapshot(&self) -> crate::agent::BudgetUsage {
        *self
            .source_usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn publish_source_usage(&self) {
        self.activity.report_usage(self.source_usage_snapshot());
    }

    pub(super) async fn wait_producers(&self) {
        self.producers.wait().await;
    }

    pub(super) fn terminal_proposal(
        &self,
        cause: ChildTerminalCause,
        usage: crate::agent::BudgetUsage,
        response: Option<String>,
    ) {
        let assistant_text = response.unwrap_or_else(|| {
            self.assistant_text
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        let mut proposal = self
            .proposal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if proposal.is_none() {
            *proposal = Some(ChildTerminalProposal {
                cause,
                assistant_text,
                usage,
            });
        }
    }
}

impl CompletionNoticeSweep {
    pub(super) fn reset(&mut self) {
        self.after_ordinal = None;
        self.high_water_ordinal = None;
    }
}

impl AgentRunner {
    pub(crate) fn configure_one_run(
        &mut self,
        actor_operation: OperationId,
        seed: String,
        activity: ChildActivitySink,
        token_ceiling: Option<SharedTokenCeiling>,
        proposal: Arc<Mutex<Option<ChildTerminalProposal>>>,
    ) -> Result<()> {
        if self.one_run.is_some() {
            return Err(AgentError::Failure(
                "a one-run child actor was configured more than once".to_string(),
            ));
        }
        *self
            .child_activity_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(activity.clone());
        self.one_run = Some(Arc::new(OneRunMode {
            actor_operation,
            seed: Mutex::new(Some(seed)),
            activity,
            token_ceiling,
            source_usage: Arc::new(Mutex::new(crate::agent::BudgetUsage::default())),
            proposal,
            producers: tokio_util::task::TaskTracker::new(),
            assistant_text: Mutex::new(String::new()),
        }));
        Ok(())
    }

    pub(crate) async fn run_child_loop(
        self: Arc<Self>,
        session_id: &str,
        input_rx: mpsc::Receiver<AgentInput>,
    ) -> Result<()> {
        if self.one_run.is_none() {
            return Err(AgentError::Failure(
                "child actor started without one-run configuration".to_string(),
            ));
        }
        let result = Arc::clone(&self).run_loop(session_id, input_rx).await;
        self.close_child_admission();
        if let Some(mode) = &self.one_run {
            mode.wait_producers().await;
        }
        if let Err(error) = &result {
            if let Some(mode) = &self.one_run {
                mode.terminal_proposal(
                    ChildTerminalCause::Failed(error.to_string()),
                    mode.source_usage_snapshot(),
                    None,
                );
            }
        } else if let Some(mode) = &self.one_run
            && !mode.has_terminal_proposal()
        {
            mode.terminal_proposal(
                ChildTerminalCause::Failed("child actor ended without a terminal result".into()),
                mode.source_usage_snapshot(),
                None,
            );
        }
        result
    }

    pub(crate) fn install_subagent_runtime(
        &self,
        runtime: Arc<dyn SubagentRuntimeBridge>,
    ) -> Result<()> {
        let mut slot = self.subagent_runtime.write().unwrap_or_else(|poisoned| {
            tracing::error!("subagent runtime lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        if slot.is_some() {
            return Err(AgentError::Failure(
                "a subagent runtime was installed more than once".to_string(),
            ));
        }
        *slot = Some(runtime);
        Ok(())
    }

    pub(crate) fn with_shared_approval_grants(mut self, grants: SharedApprovalGrants) -> Self {
        self.grants = grants;
        self
    }

    pub(crate) fn child_runtime_snapshot(
        &self,
        selection: &AgentSelection,
    ) -> Result<ChildRuntimeSnapshot> {
        let provider_snapshot = self
            .providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let active = self.resolve_with_snapshot(selection, &provider_snapshot)?;
        let reasoning_effort = *self
            .reasoning_effort
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let compaction_mode = *self
            .compaction_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(ChildRuntimeSnapshot {
            spec: active.spec,
            selection: active.selection,
            providers: provider_snapshot.registry.clone(),
            reasoning_effort,
            compaction_mode,
            tools: self.tools.clone(),
            grants: self.grants.clone(),
            retry: self.retry,
        })
    }

    pub(crate) fn bind_root_session(&self, session_id: &str) -> Result<()> {
        let runtime = self
            .subagent_runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(runtime) = runtime {
            runtime
                .bind_root_session(session_id)
                .map_err(|error| AgentError::Failure(error.to_string()))?;
        }
        Ok(())
    }

    pub(super) fn close_one_run_admission(&self, cancelling: bool) {
        if let Some(mode) = &self.one_run {
            let newly_closed = mode.close_admission();
            mode.producers.close();
            self.execution_context.mutations().close_admission();
            if newly_closed && cancelling {
                mode.activity
                    .transition(crate::agent::child::ChildActivityState::Cancelling);
            }
        }
    }

    pub(super) fn finish_one_run(
        &self,
        turn: &TurnState,
        cause: ChildTerminalCause,
        cancelling: bool,
    ) {
        let usage = turn.budget_usage().unwrap_or_default();
        self.close_one_run_admission(cancelling);
        self.finish_one_run_with_usage(cause, usage, None);
    }

    pub(super) fn finish_one_run_with_usage(
        &self,
        cause: ChildTerminalCause,
        usage: crate::agent::BudgetUsage,
        response: Option<String>,
    ) {
        self.close_one_run_admission(false);
        if let Some(mode) = &self.one_run {
            mode.terminal_proposal(cause, usage, response);
        }
    }

    pub(super) fn publish_one_run_source_usage(&self) {
        if let Some(mode) = &self.one_run {
            mode.publish_source_usage();
        }
    }

    /// Route a supervisor-owned message to the actor for the active operation.
    pub(crate) async fn route_subagent_steer(
        &self,
        operation: OperationId,
        request: SteerRequest,
    ) -> Result<SubagentSteerAck> {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let input = AgentInput::SubagentSteer {
            operation,
            request,
            ack: ack_tx,
        };
        match &self.one_run {
            Some(mode) => match mode.try_admit(|| self.input_tx.try_send(input)) {
                None => {
                    return Ok(SubagentSteerAck::Rejected(
                        SteerRejection::PromptTurnTerminated,
                    ));
                }
                Some(Ok(())) => {}
                Some(Err(mpsc::error::TrySendError::Full(AgentInput::SubagentSteer {
                    ack,
                    ..
                }))) => {
                    if ack
                        .send(SubagentSteerAck::Rejected(SteerRejection::QueueLimit))
                        .is_err()
                    {
                        tracing::debug!(%operation, "subagent steer queue rejection receiver ended");
                    }
                    return ack_rx.await.map_err(|_| AgentError::InputChannelClosed);
                }
                Some(Err(mpsc::error::TrySendError::Full(_))) => {
                    return Err(AgentError::Failure(
                        "child input queue refused a message".to_string(),
                    ));
                }
                Some(Err(mpsc::error::TrySendError::Closed(_))) => {
                    return Err(AgentError::InputChannelClosed);
                }
            },
            None => self.input_tx.send(input).await?,
        }
        ack_rx.await.map_err(|_| AgentError::InputChannelClosed)
    }

    pub(crate) async fn route_child_approval(
        &self,
        operation: OperationId,
        request_id: ToolCallId,
        decisions: Vec<(ToolCallId, ApprovalDecision)>,
    ) -> Result<crate::tools::subagent::ApprovalRouteOutcome> {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let input = AgentInput::SubagentApprovalResolved {
            operation,
            request_id,
            decisions,
            ack: Some(ack_tx),
        };
        match &self.one_run {
            Some(mode) => match mode.try_admit(|| self.input_tx.try_send(input)) {
                None => return Ok(crate::tools::subagent::ApprovalRouteOutcome::AlreadyResolved),
                Some(Ok(())) => {}
                Some(Err(mpsc::error::TrySendError::Full(_))) => {
                    return Err(AgentError::Failure(
                        "child input queue is full while routing approval".to_string(),
                    ));
                }
                Some(Err(mpsc::error::TrySendError::Closed(_))) => {
                    return Err(AgentError::InputChannelClosed);
                }
            },
            None => self.input_tx.send(input).await?,
        }
        ack_rx.await.map_err(|_| AgentError::InputChannelClosed)?
    }

    pub(crate) async fn withdraw_child_approval(
        &self,
        operation: OperationId,
        request_id: &ToolCallId,
    ) -> Result<crate::tools::subagent::ApprovalRouteOutcome> {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let input = AgentInput::SubagentApprovalWithdrawn {
            operation,
            request_id: request_id.clone(),
            ack: Some(ack_tx),
        };
        match &self.one_run {
            Some(mode) => match mode.try_admit(|| self.input_tx.try_send(input)) {
                None => return Ok(crate::tools::subagent::ApprovalRouteOutcome::AlreadyResolved),
                Some(Ok(())) => {}
                Some(Err(mpsc::error::TrySendError::Full(_))) => {
                    return Err(AgentError::Failure(
                        "child input queue is full while withdrawing approval".to_string(),
                    ));
                }
                Some(Err(mpsc::error::TrySendError::Closed(_))) => {
                    return Err(AgentError::InputChannelClosed);
                }
            },
            None => self.input_tx.send(input).await?,
        }
        ack_rx.await.map_err(|_| AgentError::InputChannelClosed)?
    }

    pub(crate) fn close_child_admission(&self) {
        if let Some(one_run) = &self.one_run {
            let newly_closed = one_run.close_admission();
            one_run.producers.close();
            self.execution_context.mutations().close_admission();
            if newly_closed {
                one_run
                    .activity
                    .transition(crate::agent::child::ChildActivityState::Cancelling);
            }
        }
    }

    pub(crate) fn child_source_usage_snapshot(&self) -> Option<crate::agent::BudgetUsage> {
        self.one_run
            .as_ref()
            .map(|mode| mode.source_usage_snapshot())
    }

    pub(crate) async fn wait_child_producers(&self) {
        if let Some(mode) = &self.one_run {
            mode.wait_producers().await;
        }
    }

    pub(super) async fn deliver_pending_completion_notices(
        &self,
        session_id: &str,
        turn: &mut TurnState,
    ) -> CompletionNoticeDelivery {
        let mut outcome = CompletionNoticeDelivery::default();
        if self.one_run.is_some() {
            return outcome;
        }

        let max_notices = usize::from(MAX_COMPLETION_NOTICE_PAGE_SIZE);
        let boundary_remaining = *turn
            .completion_notice_boundary_remaining
            .get_or_insert(max_notices);
        if boundary_remaining == 0 {
            return outcome;
        }

        let mut examined = 0usize;
        let mut delivered = 0usize;
        let mut delivered_spawn = 0usize;
        let mut delivered_detached = 0usize;
        let mut examined_spawn = 0usize;
        let mut failures = 0usize;
        let mut deferred = false;
        let has_subagent_runtime = self
            .subagent_runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();

        while examined < boundary_remaining {
            let limit =
                (boundary_remaining - examined).min(usize::from(MAX_COMPLETION_NOTICE_PAGE_SIZE));
            let after_ordinal = turn.completion_notice_sweep.after_ordinal;
            let requested_high_water = turn.completion_notice_sweep.high_water_ordinal;
            let page = match self
                .history_store
                .list_pending_completion_notices_page(
                    session_id,
                    after_ordinal,
                    requested_high_water,
                    limit as u8,
                )
                .await
            {
                Err(error @ HistoryError::UnknownSession { .. }) if !has_subagent_runtime => {
                    tracing::debug!(
                        session_id,
                        %error,
                        "skipping completion notice lookup for an unregistered standalone session"
                    );
                    turn.completion_notice_boundary_remaining = Some(0);
                    return outcome;
                }
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(
                        session_id,
                        %error,
                        "could not load pending completion notices"
                    );
                    failures = failures.saturating_add(1);
                    outcome.scan_failure = Some(CompletionNoticeScanFailure::Query);
                    break;
                }
            };
            if requested_high_water.is_some_and(|high_water| high_water != page.high_water_ordinal)
            {
                tracing::error!(
                    session_id,
                    requested_high_water,
                    actual_high_water = page.high_water_ordinal,
                    "completion notice page changed its captured high-water ordinal"
                );
                failures = failures.saturating_add(1);
                outcome.scan_failure = Some(CompletionNoticeScanFailure::HighWaterChanged);
                turn.completion_notice_sweep.reset();
                break;
            }
            turn.completion_notice_sweep
                .high_water_ordinal
                .get_or_insert(page.high_water_ordinal);
            let page_has_more = page.has_more;
            let entry_count = page.entries.len();
            let mut invalid_cursor = false;

            for entry in page.entries {
                if examined >= boundary_remaining {
                    deferred = true;
                    break;
                }
                if turn
                    .completion_notice_sweep
                    .after_ordinal
                    .is_some_and(|previous| entry.ordinal <= previous)
                {
                    tracing::error!(
                        session_id,
                        ordinal = entry.ordinal,
                        "completion notice page did not advance its raw ordinal cursor"
                    );
                    failures = failures.saturating_add(1);
                    outcome.scan_failure = Some(CompletionNoticeScanFailure::CursorDidNotAdvance);
                    invalid_cursor = true;
                    turn.completion_notice_sweep.reset();
                    break;
                }
                examined = examined.saturating_add(1);
                turn.completion_notice_sweep.after_ordinal = Some(entry.ordinal);

                let notice = match entry.notice {
                    Ok(notice)
                        if entry.subagent_id.as_ref() == Some(&notice.subagent_id)
                            && i64::from(notice.ordinal) == entry.ordinal
                            && notice.notice_id == NoticeId::for_subagent(&notice.subagent_id) =>
                    {
                        notice
                    }
                    Ok(_) => {
                        tracing::warn!(
                            session_id,
                            ordinal = entry.ordinal,
                            "completion notice slot did not match its canonical id and ordinal"
                        );
                        failures = failures.saturating_add(1);
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(
                            session_id,
                            ordinal = entry.ordinal,
                            %error,
                            "completion notice slot is malformed"
                        );
                        failures = failures.saturating_add(1);
                        continue;
                    }
                };
                if notice.kind == CompletionNoticeKind::Spawn {
                    examined_spawn = examined_spawn.saturating_add(1);
                }
                let is_owned_notice = turn.operation_owned_notice_ids.contains(&notice.notice_id);
                if is_owned_notice
                    && turn
                        .completion_notice_attempts
                        .get(&notice.notice_id)
                        .is_some_and(|attempts| *attempts >= MAX_COMPLETION_NOTICE_ATTEMPTS)
                {
                    continue;
                }

                match self
                    .history_store
                    .insert_completion_notice(session_id, &notice.notice_id, notice.message())
                    .await
                {
                    Ok(DeliveryOutcome::Delivered | DeliveryOutcome::AlreadyDelivered) => {
                        delivered = delivered.saturating_add(1);
                        turn.completion_notice_attempts.remove(&notice.notice_id);
                        match notice.kind {
                            CompletionNoticeKind::Detached => {
                                delivered_detached = delivered_detached.saturating_add(1);
                            }
                            CompletionNoticeKind::Spawn => {
                                delivered_spawn = delivered_spawn.saturating_add(1);
                            }
                        }
                        outcome.delivered.insert(notice.notice_id.clone());
                    }
                    Err(error) => {
                        if is_owned_notice {
                            let attempts = turn
                                .completion_notice_attempts
                                .entry(notice.notice_id.clone())
                                .or_default();
                            *attempts = attempts.saturating_add(1);
                        }
                        outcome.unconfirmed.insert(notice.notice_id.clone());
                        tracing::warn!(
                            session_id,
                            notice_id = %notice.notice_id.as_str(),
                            %error,
                            "could not confirm completion notice delivery"
                        );
                        failures = failures.saturating_add(1);
                    }
                }
            }

            if invalid_cursor {
                break;
            }
            if !page_has_more {
                // A completed sweep retries failed slots only at a later
                // boundary, after it has had a chance to reach usable rows.
                turn.completion_notice_sweep.reset();
                break;
            }
            if examined >= boundary_remaining {
                deferred = true;
                break;
            }
            if entry_count == 0 {
                tracing::error!(
                    session_id,
                    high_water_ordinal = turn.completion_notice_sweep.high_water_ordinal,
                    "completion notice page claimed more entries but returned an empty page"
                );
                failures = failures.saturating_add(1);
                outcome.scan_failure = Some(CompletionNoticeScanFailure::EmptyPage);
                break;
            }
        }
        turn.completion_notice_boundary_remaining =
            Some(boundary_remaining.saturating_sub(examined));
        outcome.deferred = deferred;

        let mut details = Vec::new();
        if delivered > 0 {
            if delivered_detached > 0 {
                details.push(format!(
                    "Added {delivered_detached} detached completion notice(s) to conversation history."
                ));
            }
            if delivered_spawn > 0 {
                details.push(format!(
                    "Added {delivered_spawn} spawned completion notice(s) to conversation history."
                ));
            }
        }
        if failures > 0 {
            let kind = if examined_spawn == 0 {
                "detached completion notice"
            } else {
                "completion notice"
            };
            details.push(format!(
                "Could not confirm delivery for {failures} {kind} slot(s); malformed or unconfirmed slots will be retried."
            ));
        }
        if deferred {
            let kind = if examined_spawn == 0 {
                "detached completion notices"
            } else {
                "completion notices"
            };
            details.push(format!(
                "More pending {kind} remain and will be checked at the next request boundary."
            ));
        }
        if !details.is_empty() {
            let detail = details.join(" ");
            match self.event_tx.try_send(AgentEvent::Progress(detail)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => tracing::warn!(
                    session_id,
                    "completion notice progress event was dropped because the event channel is full"
                ),
                Err(mpsc::error::TrySendError::Closed(_)) => tracing::warn!(
                    session_id,
                    "completion notice progress event was dropped because the event channel is closed"
                ),
            }
        }
        outcome
    }

    pub(super) async fn load_operation_children_durable_snapshot(
        &self,
        session_id: &str,
        operation: OperationId,
        runtime_key: &RuntimeKey,
    ) -> Result<OperationChildrenDurableSnapshot> {
        let operation_id = operation.to_string();
        let scope = SubagentOperationScope {
            parent_session_id: session_id,
            operation_id: &operation_id,
            runtime_key,
        };
        let mut snapshot = OperationChildrenDurableSnapshot::default();
        let mut after_ordinal = None;
        let mut high_water_ordinal = None;

        loop {
            let page = self
                .history_store
                .list_operation_subagents_page(
                    scope,
                    after_ordinal,
                    high_water_ordinal,
                    MAX_SUBAGENT_PAGE_SIZE,
                )
                .await?;
            if high_water_ordinal.is_some_and(|requested| requested != page.high_water_ordinal) {
                return Err(AgentError::Failure(
                    "operation child page changed its captured high-water ordinal".to_string(),
                ));
            }
            high_water_ordinal.get_or_insert(page.high_water_ordinal);
            let has_more = page.has_more;
            let entry_count = page.entries.len();
            for entry in page.entries {
                let ordinal = entry.ordinal();
                if after_ordinal.is_some_and(|previous| ordinal <= previous) {
                    return Err(AgentError::Failure(
                        "operation child page did not advance its ordinal cursor".to_string(),
                    ));
                }
                after_ordinal = Some(ordinal);
                let row_id = entry.id().cloned();
                let record = match entry.into_record() {
                    Ok(record) => record,
                    Err(error) => {
                        snapshot
                            .malformed_rows
                            .push((row_id, ordinal, error.to_string()));
                        continue;
                    }
                };
                if record.mode == crate::store::SubagentMode::Spawn
                    && matches!(record.status, SubagentRecordStatus::FinalizationFailed)
                {
                    snapshot.persistence_failures.insert(record.id.clone());
                }
                match record.notice {
                    NoticeState::Pending {
                        kind: CompletionNoticeKind::Spawn,
                        notice_id,
                    } => {
                        if let SubagentRecordStatus::Terminal(status) = record.status {
                            snapshot.pending_notices.push(PendingCompletionNotice {
                                kind: CompletionNoticeKind::Spawn,
                                notice_id,
                                subagent_id: record.id,
                                ordinal: record.ordinal,
                                title: record.title,
                                status,
                            });
                        }
                    }
                    NoticeState::Delivered {
                        kind: CompletionNoticeKind::Spawn,
                        notice_id,
                        ..
                    } => {
                        snapshot.delivered_notice_ids.insert(notice_id);
                    }
                    NoticeState::Ineligible
                    | NoticeState::Pending {
                        kind: CompletionNoticeKind::Detached,
                        ..
                    }
                    | NoticeState::Delivered {
                        kind: CompletionNoticeKind::Detached,
                        ..
                    } => {}
                }
            }
            if !has_more {
                break;
            }
            if entry_count == 0 {
                return Err(AgentError::Failure(
                    "operation child page claimed more entries but was empty".to_string(),
                ));
            }
        }
        Ok(snapshot)
    }

    pub(super) async fn report_operation_persistence_failure(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        id: &SubagentId,
        reason: &str,
    ) -> Result<bool> {
        if turn.reported_persistence_failures.contains(id) {
            return Ok(false);
        }
        let content = format!(
            "Spawned subagent {} could not persist its terminal result: {}. The runner stopped waiting for this result in this operation; a later resume may reconcile it.",
            id.as_str(),
            reason
        );
        self.append_system_progress(session_id, content).await?;
        turn.reported_persistence_failures.insert(id.clone());
        Ok(true)
    }

    pub(super) async fn report_completion_notice_failure(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        notice: &PendingCompletionNotice,
    ) -> Result<bool> {
        if turn.reported_notice_failures.contains(&notice.notice_id) {
            return Ok(false);
        }
        let subject = match notice.kind {
            CompletionNoticeKind::Spawn => "spawned subagent",
            CompletionNoticeKind::Detached => "detached subagent",
        };
        let content = format!(
            "The completion notice for {subject} {} could not be added to conversation history after {} attempts. Its durable result remains eligible and will be retried at a later boundary.",
            notice.subagent_id.as_str(),
            MAX_COMPLETION_NOTICE_ATTEMPTS
        );
        self.append_system_progress(session_id, content).await?;
        turn.reported_notice_failures
            .insert(notice.notice_id.clone());
        Ok(true)
    }

    pub(super) async fn report_operation_snapshot_failure(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        detail: &str,
    ) -> Result<bool> {
        if turn.reported_operation_query_failure {
            return Ok(false);
        }
        let content = format!(
            "The runner could not verify spawned subagent outcomes for this operation after {} attempts ({detail}). It will continue without treating those rows as notified; a later resume can reconcile them.",
            MAX_COMPLETION_NOTICE_ATTEMPTS
        );
        self.append_system_progress(session_id, content).await?;
        turn.reported_operation_query_failure = true;
        Ok(true)
    }

    pub(super) async fn report_operation_record_failures(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        failures: &[(Option<SubagentId>, i64, String)],
    ) -> Result<bool> {
        let unreported = failures
            .iter()
            .filter(|(id, ordinal, _)| {
                !turn
                    .reported_operation_record_failures
                    .contains(&OperationRecordFailureKey {
                        id: id.clone(),
                        ordinal: *ordinal,
                    })
            })
            .collect::<Vec<_>>();
        if unreported.is_empty() {
            return Ok(false);
        }
        let rows = unreported
            .iter()
            .map(|(id, ordinal, error)| match id {
                Some(id) => format!("{} (ordinal {ordinal}): {error}", id.as_str()),
                None => format!("ordinal {ordinal}: {error}"),
            })
            .collect::<Vec<_>>()
            .join("; ");
        let content = format!(
            "Some spawned subagent records for this operation could not be decoded ({rows}). The runner preserved healthy rows and will continue without claiming these records were notified."
        );
        self.append_system_progress(session_id, content).await?;
        for (id, ordinal, _) in unreported {
            turn.reported_operation_record_failures
                .insert(OperationRecordFailureKey {
                    id: id.clone(),
                    ordinal: *ordinal,
                });
        }
        Ok(true)
    }

    pub(super) async fn append_system_progress(
        &self,
        session_id: &str,
        content: String,
    ) -> Result<()> {
        self.history_store
            .save_message(
                session_id,
                Message {
                    role: Role::System,
                    content: content.clone(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await?;
        self.emit(AgentEvent::Progress(content)).await
    }

    pub(super) fn subagent_runtime_bridge(&self) -> Option<Arc<dyn SubagentRuntimeBridge>> {
        self.subagent_runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn continuation_budget_stop(&self, turn: &TurnState) -> Option<BudgetKind> {
        if turn.active_time_exhausted() {
            return Some(BudgetKind::ActiveTime);
        }
        if turn
            .token_ceiling
            .as_ref()
            .is_some_and(SharedTokenCeiling::is_exhausted)
            || turn
                .tracker
                .as_ref()
                .is_some_and(PromptTurnBudgetTracker::tokens_exhausted)
        {
            return Some(BudgetKind::TotalTokens);
        }
        let Some(tracker) = turn.tracker.as_ref() else {
            return Some(BudgetKind::ModelRequests);
        };
        if tracker.no_progress_exhausted() {
            return Some(BudgetKind::NoProgress);
        }
        if !tracker.has_model_request_available() {
            return Some(BudgetKind::ModelRequests);
        }
        None
    }

    pub(super) fn subscribe_children_for_operation(
        &self,
        turn: &mut TurnState,
        operation: OperationId,
    ) -> Result<Option<OperationChildrenSnapshot>> {
        let Some(runtime) = self.subagent_runtime_bridge() else {
            return Ok(None);
        };
        let subscription = runtime
            .subscribe_operation_children(operation)
            .map_err(|error| AgentError::Failure(error.to_string()))?;
        turn.operation_runtime_key = Some(subscription.snapshot.runtime_key.clone());
        turn.operation_children_changed = Some(subscription.changed);
        Ok(Some(subscription.snapshot))
    }

    pub(super) fn current_children_for_operation(
        &self,
        turn: &mut TurnState,
        operation: OperationId,
    ) -> Result<Option<OperationChildrenSnapshot>> {
        let Some(runtime) = self.subagent_runtime_bridge() else {
            return Ok(None);
        };
        match runtime.operation_children(operation) {
            Ok(snapshot) => {
                turn.operation_runtime_key = Some(snapshot.runtime_key.clone());
                Ok(Some(snapshot))
            }
            Err(crate::agent::child::ChildRunnerError::OperationFinished { .. }) => {
                let runtime_key = turn.operation_runtime_key.clone().ok_or_else(|| {
                    AgentError::Failure(
                        "operation finished before its child snapshot was captured".to_string(),
                    )
                })?;
                Ok(Some(OperationChildrenSnapshot {
                    runtime_key,
                    waiting: Vec::new(),
                    persistence_failures: Vec::new(),
                }))
            }
            Err(error) => Err(AgentError::Failure(error.to_string())),
        }
    }

    pub(super) async fn inspect_children_after_final_answer(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        operation: OperationId,
    ) -> Result<ChildrenWaitAction> {
        let Some(live) = self.subscribe_children_for_operation(turn, operation)? else {
            return Ok(ChildrenWaitAction::Complete);
        };
        self.inspect_children_guard(session_id, turn, operation, live)
            .await
    }

    pub(super) async fn inspect_children_after_wake(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        operation: OperationId,
    ) -> Result<ChildrenWaitAction> {
        let Some(live) = self.current_children_for_operation(turn, operation)? else {
            return Ok(ChildrenWaitAction::Complete);
        };
        self.inspect_children_guard(session_id, turn, operation, live)
            .await
    }

    pub(super) async fn inspect_children_guard(
        &self,
        session_id: &str,
        turn: &mut TurnState,
        operation: OperationId,
        live_before: OperationChildrenSnapshot,
    ) -> Result<ChildrenWaitAction> {
        let runtime_key = live_before.runtime_key.clone();
        turn.operation_runtime_key = Some(runtime_key.clone());
        let durable_before = match self
            .load_operation_children_durable_snapshot(session_id, operation, &runtime_key)
            .await
        {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                turn.operation_snapshot_attempts =
                    turn.operation_snapshot_attempts.saturating_add(1);
                let needs_follow_up = !live_before.waiting.is_empty()
                    || (turn.operation_snapshot_attempts >= MAX_COMPLETION_NOTICE_ATTEMPTS
                        && !turn.reported_operation_query_failure);
                if needs_follow_up && let Some(kind) = self.continuation_budget_stop(turn) {
                    return Ok(ChildrenWaitAction::Stop(kind));
                }
                if turn.operation_snapshot_attempts >= MAX_COMPLETION_NOTICE_ATTEMPTS {
                    let reported = self
                        .report_operation_snapshot_failure(session_id, turn, &error.to_string())
                        .await?;
                    turn.force_continuation_pending |= reported;
                    return if !live_before.waiting.is_empty() {
                        Ok(ChildrenWaitAction::Waiting { retry_at: None })
                    } else if turn.force_continuation_pending {
                        Ok(ChildrenWaitAction::Continue)
                    } else {
                        Ok(ChildrenWaitAction::Complete)
                    };
                }
                let retry_at = Some(Instant::now() + COMPLETION_NOTICE_RETRY_BACKOFF);
                turn.completion_notice_retry_at = retry_at;
                return Ok(ChildrenWaitAction::Waiting { retry_at });
            }
        };
        let Some(durable_before) = durable_before else {
            return Ok(ChildrenWaitAction::Complete);
        };
        let unreported_persistence_failure = live_before
            .persistence_failures
            .iter()
            .any(|(id, _)| !turn.reported_persistence_failures.contains(id))
            || durable_before
                .persistence_failures
                .iter()
                .any(|id| !turn.reported_persistence_failures.contains(id));
        let unreported_record_failure =
            durable_before
                .malformed_rows
                .iter()
                .any(|(id, ordinal, _)| {
                    !turn
                        .reported_operation_record_failures
                        .contains(&OperationRecordFailureKey {
                            id: id.clone(),
                            ordinal: *ordinal,
                        })
                });
        let pending_before = durable_before
            .pending_notices
            .iter()
            .any(|notice| !turn.reported_notice_failures.contains(&notice.notice_id));
        turn.operation_owned_notice_ids.extend(
            durable_before
                .pending_notices
                .iter()
                .map(|notice| notice.notice_id.clone()),
        );
        let needs_follow_up = !live_before.waiting.is_empty()
            || pending_before
            || unreported_persistence_failure
            || unreported_record_failure
            || turn.force_continuation_pending;
        if needs_follow_up && let Some(kind) = self.continuation_budget_stop(turn) {
            return Ok(ChildrenWaitAction::Stop(kind));
        }

        turn.completion_notice_boundary_remaining =
            Some(usize::from(MAX_COMPLETION_NOTICE_PAGE_SIZE));
        let delivery = self
            .deliver_pending_completion_notices(session_id, turn)
            .await;
        let live_after = self
            .current_children_for_operation(turn, operation)?
            .unwrap_or(live_before);
        let durable_after = match self
            .load_operation_children_durable_snapshot(session_id, operation, &runtime_key)
            .await
        {
            Ok(snapshot) => {
                turn.operation_snapshot_attempts = 0;
                snapshot
            }
            Err(error) => {
                turn.operation_snapshot_attempts =
                    turn.operation_snapshot_attempts.saturating_add(1);
                let should_report = turn.operation_snapshot_attempts
                    >= MAX_COMPLETION_NOTICE_ATTEMPTS
                    && !turn.reported_operation_query_failure;
                let delivered_owned_notice = durable_before.pending_notices.iter().any(|notice| {
                    notice.kind == CompletionNoticeKind::Spawn
                        && delivery.delivered.contains(&notice.notice_id)
                });
                let needs_follow_up = !live_after.waiting.is_empty()
                    || should_report
                    || delivered_owned_notice
                    || turn.force_continuation_pending;
                if needs_follow_up && let Some(kind) = self.continuation_budget_stop(turn) {
                    return Ok(ChildrenWaitAction::Stop(kind));
                }
                if should_report {
                    let reported = self
                        .report_operation_snapshot_failure(session_id, turn, &error.to_string())
                        .await?;
                    turn.force_continuation_pending |= reported;
                }
                turn.force_continuation_pending |= delivered_owned_notice;
                turn.completion_notice_retry_at = (turn.operation_snapshot_attempts
                    < MAX_COMPLETION_NOTICE_ATTEMPTS)
                    .then(|| Instant::now() + COMPLETION_NOTICE_RETRY_BACKOFF);
                if !live_after.waiting.is_empty() {
                    return Ok(ChildrenWaitAction::Waiting {
                        retry_at: turn.completion_notice_retry_at,
                    });
                }
                return if turn.force_continuation_pending {
                    Ok(ChildrenWaitAction::Continue)
                } else if turn.reported_operation_query_failure {
                    Ok(ChildrenWaitAction::Complete)
                } else {
                    Ok(ChildrenWaitAction::Waiting {
                        retry_at: turn.completion_notice_retry_at,
                    })
                };
            }
        };

        let mut force_continuation = false;
        for (id, reason) in &live_after.persistence_failures {
            force_continuation |= self
                .report_operation_persistence_failure(session_id, turn, id, reason)
                .await?;
        }
        for id in &durable_after.persistence_failures {
            if !live_after
                .persistence_failures
                .iter()
                .any(|(live_id, _)| live_id == id)
            {
                force_continuation |= self
                    .report_operation_persistence_failure(
                        session_id,
                        turn,
                        id,
                        "the supervisor no longer has a retained failure detail",
                    )
                    .await?;
            }
        }
        force_continuation |= self
            .report_operation_record_failures(session_id, turn, &durable_after.malformed_rows)
            .await?;

        for notice in &durable_after.pending_notices {
            if !turn.operation_owned_notice_ids.contains(&notice.notice_id)
                || turn.reported_notice_failures.contains(&notice.notice_id)
            {
                continue;
            }
            if delivery.scan_failure.is_some() && !delivery.unconfirmed.contains(&notice.notice_id)
            {
                let attempts = turn
                    .completion_notice_attempts
                    .entry(notice.notice_id.clone())
                    .or_default();
                if *attempts < MAX_COMPLETION_NOTICE_ATTEMPTS {
                    *attempts = attempts.saturating_add(1);
                }
            }
            if turn
                .completion_notice_attempts
                .get(&notice.notice_id)
                .is_some_and(|attempts| *attempts >= MAX_COMPLETION_NOTICE_ATTEMPTS)
                && self
                    .report_completion_notice_failure(session_id, turn, notice)
                    .await?
            {
                force_continuation = true;
            }
        }
        let newly_delivered_spawn = durable_after
            .delivered_notice_ids
            .difference(&durable_before.delivered_notice_ids)
            .next()
            .is_some();
        force_continuation |= newly_delivered_spawn;
        turn.force_continuation_pending |= force_continuation;

        turn.operation_owned_notice_ids.extend(
            durable_after
                .pending_notices
                .iter()
                .map(|notice| notice.notice_id.clone()),
        );
        let pending_owned_notice_needs_retry = durable_after
            .pending_notices
            .iter()
            .any(|notice| !turn.reported_notice_failures.contains(&notice.notice_id));
        let query_needs_retry =
            turn.operation_snapshot_attempts > 0 && !turn.reported_operation_query_failure;
        let retry_at = if pending_owned_notice_needs_retry || query_needs_retry || delivery.deferred
        {
            Some(Instant::now() + COMPLETION_NOTICE_RETRY_BACKOFF)
        } else {
            None
        };
        turn.completion_notice_retry_at = retry_at;
        if !live_after.waiting.is_empty() || pending_owned_notice_needs_retry || query_needs_retry {
            return Ok(ChildrenWaitAction::Waiting { retry_at });
        }
        if turn.force_continuation_pending {
            Ok(ChildrenWaitAction::Continue)
        } else {
            Ok(ChildrenWaitAction::Complete)
        }
    }
}
