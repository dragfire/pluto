//! Child lifetime ownership and durable reconciliation.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

use crate::{
    agent::{
        AgentError, AgentEvent, AgentInput, AgentState, ApprovalCall, ApprovalDecision,
        BudgetUsage, SteerId, SteerRejection, SteerRequest, SubagentSteerAck,
        budget::SharedTokenCeiling,
        child::{
            ChildActivitySink, ChildActorError, ChildRunRequest, ChildRunnerError,
            ChildRunnerFactory, ChildTerminalCause, ChildTerminalProposal, OneRunActor,
            OneRunControl, OperationChildrenSnapshot, OperationChildrenSubscription,
            ResolvedChildAgent,
        },
    },
    history::{
        History, HistoryEntry, IdentifiedHistoryEntry, InterruptionCause, MessageId, Role,
        SubagentFinalizationCheckpoint, SubagentMode, SubagentOperationScope, SubagentRecord,
        SubagentRecordStatus, SubagentRegistration, SubagentTerminalUpdate, SubagentTerminalWrite,
        ToolCallOccurrence,
    },
    identity::{OperationId, RuntimeKey, RuntimeKeyGenerationError, SubagentId, WriterId},
    providers::{ToolCall, ToolCallId},
    tools::subagent::{
        ApprovalRouteOutcome, CancelOutcome, ChangedFiles, ChildCleanup, ChildCleanupOutcome,
        CleanupEvent, CleanupIncompleteReason, CleanupReport, MAX_CANCEL_IDS,
        MAX_RESULT_CURSOR_BYTES, MAX_RESULT_IDS, MAX_STATUS_CURSOR_BYTES, MAX_STATUS_PAGE_SIZE,
        MessageRejectionReason, MessageRoute, ResultMode, ResultPage, ResultRequest, ResultScope,
        ResultSet, SpawnAccepted, SpawnRequest, SpawnTarget, StatusScope, StatusSet,
        SubagentChoice, SubagentCleanup, SubagentCompletion, SubagentCompletionMetrics,
        SubagentError, SubagentEvent, SubagentHost, SubagentOutcome, SubagentSnapshot,
        SubagentStatus, TerminalStatus, changed_files_for_writer,
    },
    tools::{
        MutationDrain, MutationSupervisor, WriteCapability, session_changes::ChangeLedgerHandle,
    },
};

use super::{
    ActivityAuthority, ChildActivityState, OperationActivityHandle, budget::WaiterActivityGuard,
};

const MAX_CONCURRENT_CHILDREN: usize = 4;
const MAX_RESULT_PAGE_SIZE: u8 = {
    assert!(MAX_RESULT_IDS <= u8::MAX as usize);
    MAX_RESULT_IDS as u8
};
const MAX_CHILD_EVENTS_BUFFERED: usize = 64;
const MAX_PENDING_MESSAGES: usize = 32;
const MAX_PENDING_FINALIZATION_RETRIES: usize = 16;
const MAX_COALESCED_TEXT_BYTES: usize = 8 * 1024;
const FINALIZATION_RETRY_INITIAL: Duration = Duration::from_millis(50);
const FINALIZATION_RETRY_MAX: Duration = Duration::from_secs(1);
const MAX_FINALIZATION_ATTEMPTS: usize = 8;
const MAX_CANCEL_WAIT: Duration =
    super::SUBAGENT_JOIN_TIMEOUT.saturating_add(super::SUBAGENT_DRAIN_TIMEOUT);

#[derive(Clone)]
pub(crate) struct SubagentSupervisor {
    inner: Arc<SupervisorInner>,
}

impl fmt::Debug for SubagentSupervisor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentSupervisor")
            .field("live_children", &self.live_child_count())
            .finish_non_exhaustive()
    }
}

struct SupervisorInner {
    history: Arc<History>,
    factory: Arc<dyn ChildRunnerFactory>,
    activity: ActivityAuthority,
    /// Distinguishes this runtime's persisted rows from a prior runtime's rows
    /// that reuse the same process-local operation ids.
    runtime_key: RuntimeKey,
    _live_runtime: crate::identity::LiveRuntimeGuard,
    state: Mutex<SupervisorState>,
    changed_tx: watch::Sender<u64>,
}

struct SupervisorState {
    root_session_id: Option<String>,
    globally_closed: bool,
    next_message_id: u64,
    operations: HashMap<OperationId, OperationEntry>,
    children: HashMap<SubagentId, Arc<ChildCell>>,
    retained_owners: HashMap<SubagentId, JoinHandle<()>>,
    retained_relays: HashMap<SubagentId, RetainedRelay>,
    occurrences: HashMap<OccurrenceKey, SubagentId>,
    pending_messages: HashMap<SteerId, PendingMessage>,
    pending_order: VecDeque<SteerId>,
}

struct OperationEntry {
    closed: bool,
    finish_requested: bool,
    children: HashSet<SubagentId>,
    activity: OperationActivityHandle,
    ceiling: Option<SharedTokenCeiling>,
    events: mpsc::Sender<AgentEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OccurrenceKey {
    session: String,
    message: i64,
    call: ToolCallId,
}

impl From<&ToolCallOccurrence> for OccurrenceKey {
    fn from(occurrence: &ToolCallOccurrence) -> Self {
        Self {
            session: occurrence.parent_session_id.clone(),
            message: occurrence.issuing_message_id.as_i64(),
            call: occurrence.call_id.clone(),
        }
    }
}

struct ChildCell {
    id: SubagentId,
    occurrence: ToolCallOccurrence,
    child_session_id: String,
    continuation_of: Option<SubagentId>,
    owner_operation: Option<OperationId>,
    actor_operation: OperationId,
    title: String,
    view_tx: watch::Sender<ChildView>,
    commands: mpsc::Sender<ChildCommand>,
    registration_tx: watch::Sender<RegistrationState>,
    intent_tx: watch::Sender<Option<FinalizationIntent>>,
    cancel_replies: Mutex<Vec<oneshot::Sender<Result<CancelOutcome, SubagentError>>>>,
    mutations: Mutex<Option<MutationSupervisor>>,
    control: Mutex<Option<OneRunControl>>,
    pending_approvals: Mutex<HashMap<ToolCallId, Vec<ApprovalCall>>>,
    activity_sink: Mutex<Option<ChildActivitySink>>,
    events: EventRelay,
}

#[derive(Clone, Debug)]
enum RegistrationState {
    Starting,
    Registered(SpawnAccepted),
    Failed(SubagentError),
}

#[derive(Clone, Copy, Debug)]
struct FinalizationIntent {
    claimed_at: Instant,
    cancelled: bool,
    forced_kill: bool,
}

impl fmt::Debug for ChildCell {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChildCell")
            .field("id", &self.id)
            .field("owner_operation", &self.owner_operation)
            .field("actor_operation", &self.actor_operation)
            .field("title_bytes", &self.title.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct ChildView {
    snapshot: SubagentSnapshot,
    completion: Option<SubagentCompletion>,
    started_at: Option<SystemTime>,
    owner_retired: bool,
    cleanup: Option<ChildCleanupOutcome>,
}

enum ChildCommand {
    Send {
        request_id: SteerId,
        text: String,
        reply: oneshot::Sender<Result<MessageRoute, SubagentError>>,
    },
    ResolveApproval {
        request_id: ToolCallId,
        decisions: Vec<(ToolCallId, ApprovalDecision)>,
        reply: oneshot::Sender<Result<ApprovalRouteOutcome, SubagentError>>,
    },
    WithdrawApproval {
        request_id: ToolCallId,
        reply: oneshot::Sender<Result<ApprovalRouteOutcome, SubagentError>>,
    },
    RetryFinalization {
        reply: oneshot::Sender<Result<(), SubagentError>>,
    },
}

struct PendingMessage {
    reservation: MessageReservation,
}

struct MessageReservation {
    relay: EventRelay,
    child: SubagentId,
    ordinal: u16,
    request_id: SteerId,
    text: String,
    completed: bool,
}

#[derive(Clone)]
struct EventRelay {
    inner: Arc<EventRelayInner>,
}

struct EventRelayInner {
    state: Mutex<EventRelayState>,
    notify: Notify,
    space: Notify,
    drained_tx: watch::Sender<bool>,
}

#[derive(Clone)]
struct RetainedRelay {
    relay: EventRelay,
    finalization_failure: Option<Arc<crate::history::HistoryError>>,
}

struct EventRelayState {
    next_sequence: u64,
    critical: VecDeque<RelayEvent>,
    critical_in_flight: bool,
    critical_reservations: usize,
    message_reservations: usize,
    volatile: VecDeque<RelayEvent>,
    volatile_bytes: usize,
    spawned: Option<RelayEvent>,
    latest_state: Option<RelayEvent>,
    cleanup: Option<RelayEvent>,
    terminal: Option<RelayEvent>,
    closing: bool,
    closed: bool,
}

struct RelayEvent {
    sequence: u64,
    event: AgentEvent,
}

#[derive(Clone, Copy)]
enum RelaySource {
    Critical,
    Volatile,
    Spawned,
    State,
    Cleanup,
    Terminal,
}

impl EventRelay {
    fn new(root_events: mpsc::Sender<AgentEvent>) -> Self {
        let (drained_tx, _) = watch::channel(false);
        let inner = Arc::new(EventRelayInner {
            state: Mutex::new(EventRelayState {
                next_sequence: 0,
                critical: VecDeque::new(),
                critical_in_flight: false,
                critical_reservations: 0,
                message_reservations: 0,
                volatile: VecDeque::new(),
                volatile_bytes: 0,
                spawned: None,
                latest_state: None,
                cleanup: None,
                terminal: None,
                closing: false,
                closed: false,
            }),
            notify: Notify::new(),
            space: Notify::new(),
            drained_tx,
        });
        let worker = Arc::clone(&inner);
        tokio::spawn(async move {
            loop {
                let notified = worker.notify.notified();
                let next = {
                    let mut state = worker
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let event = take_oldest_event(&mut state);
                    let critical = event
                        .as_ref()
                        .is_some_and(|item| is_critical_event(&item.event));
                    if critical {
                        state.critical_in_flight = true;
                    }
                    if let Some(event) = &event
                        && is_volatile_event(&event.event)
                    {
                        state.volatile_bytes = state
                            .volatile_bytes
                            .saturating_sub(volatile_text(&event.event).map_or(0, str::len));
                    }
                    if event.is_none()
                        && state.closing
                        && state.critical_reservations == 0
                        && state.message_reservations == 0
                    {
                        state.closed = true;
                    }
                    event
                };
                match next {
                    Some(event) => {
                        if root_events.send(event.event).await.is_err() {
                            tracing::debug!(
                                "root event receiver closed while relaying child events"
                            );
                            let mut state = worker
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            state.closed = true;
                            state.critical.clear();
                            state.critical_in_flight = false;
                            state.critical_reservations = 0;
                            state.message_reservations = 0;
                            state.volatile.clear();
                            state.volatile_bytes = 0;
                            state.spawned = None;
                            state.latest_state = None;
                            state.cleanup = None;
                            state.terminal = None;
                            worker.drained_tx.send_replace(true);
                            worker.space.notify_waiters();
                            return;
                        } else {
                            let mut state = worker
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if state.critical_in_flight {
                                state.critical_in_flight = false;
                                drop(state);
                                worker.space.notify_one();
                            }
                        }
                    }
                    None => {
                        let closed = {
                            worker
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .closed
                        };
                        if closed {
                            worker.drained_tx.send_replace(true);
                            return;
                        }
                        notified.await;
                    }
                }
            }
        });
        Self { inner }
    }

    fn publish(&self, event: AgentEvent) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closing || state.closed {
            tracing::debug!("child event ignored after its relay closed");
            return;
        }
        let queued = RelayEvent {
            sequence: next_sequence(&mut state),
            event,
        };
        match state_event_kind(&queued.event) {
            Some(RelaySlot::Spawned) => state.spawned = Some(queued),
            Some(RelaySlot::State) => state.latest_state = Some(queued),
            Some(RelaySlot::Cleanup) => state.cleanup = Some(queued),
            Some(RelaySlot::Terminal) => state.terminal = Some(queued),
            None if is_volatile_event(&queued.event) => push_volatile(&mut state, queued),
            None => {
                tracing::warn!("critical child event bypassed bounded relay admission");
                return;
            }
        }
        drop(state);
        self.inner.notify.notify_one();
    }

    fn reserve_message(
        &self,
        child: SubagentId,
        ordinal: u16,
        request_id: SteerId,
        text: String,
    ) -> Option<MessageReservation> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closing
            || state.closed
            || state.critical.len()
                + usize::from(state.critical_in_flight)
                + state.critical_reservations
                + state.message_reservations
                >= MAX_CHILD_EVENTS_BUFFERED
            || state.message_reservations >= MAX_PENDING_MESSAGES
        {
            return None;
        }
        state.message_reservations += 1;
        Some(MessageReservation {
            relay: self.clone(),
            child,
            ordinal,
            request_id,
            text,
            completed: false,
        })
    }

    async fn publish_critical(&self, event: AgentEvent) {
        if let Some(reservation) = self.reserve_critical().await {
            reservation.publish(event);
        }
    }

    async fn reserve_critical(&self) -> Option<CriticalReservation> {
        loop {
            let available = self.inner.space.notified();
            {
                let mut state = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.closed || state.closing {
                    tracing::debug!("critical child event ignored after its relay closed");
                    return None;
                }
                if state.critical.len()
                    + usize::from(state.critical_in_flight)
                    + state.critical_reservations
                    + state.message_reservations
                    < MAX_CHILD_EVENTS_BUFFERED
                {
                    state.critical_reservations += 1;
                    return Some(CriticalReservation {
                        relay: self.clone(),
                        completed: false,
                    });
                }
            }
            available.await;
        }
    }

    fn close(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closing = true;
        drop(state);
        self.inner.notify.notify_one();
        self.inner.space.notify_waiters();
    }

    async fn drain(&self) {
        let mut drained = self.inner.drained_tx.subscribe();
        loop {
            if *drained.borrow_and_update() {
                return;
            }
            if drained.changed().await.is_err() {
                return;
            }
        }
    }
}

fn next_sequence(state: &mut EventRelayState) -> u64 {
    let sequence = state.next_sequence;
    state.next_sequence = state.next_sequence.saturating_add(1);
    sequence
}

fn take_oldest_event(state: &mut EventRelayState) -> Option<RelayEvent> {
    let mut oldest = None;
    consider_oldest(state.critical.front(), RelaySource::Critical, &mut oldest);
    consider_oldest(state.volatile.front(), RelaySource::Volatile, &mut oldest);
    consider_oldest(state.spawned.as_ref(), RelaySource::Spawned, &mut oldest);
    consider_oldest(state.latest_state.as_ref(), RelaySource::State, &mut oldest);
    consider_oldest(state.cleanup.as_ref(), RelaySource::Cleanup, &mut oldest);
    consider_oldest(state.terminal.as_ref(), RelaySource::Terminal, &mut oldest);
    match oldest.map(|(_, source)| source) {
        Some(RelaySource::Critical) => state.critical.pop_front(),
        Some(RelaySource::Volatile) => state.volatile.pop_front(),
        Some(RelaySource::Spawned) => state.spawned.take(),
        Some(RelaySource::State) => state.latest_state.take(),
        Some(RelaySource::Cleanup) => state.cleanup.take(),
        Some(RelaySource::Terminal) => state.terminal.take(),
        None => None,
    }
}

fn consider_oldest(
    event: Option<&RelayEvent>,
    source: RelaySource,
    oldest: &mut Option<(u64, RelaySource)>,
) {
    let Some(event) = event else {
        return;
    };
    if oldest.is_none_or(|(sequence, _)| event.sequence < sequence) {
        *oldest = Some((event.sequence, source));
    }
}

struct CriticalReservation {
    relay: EventRelay,
    completed: bool,
}

impl CriticalReservation {
    fn publish(mut self, event: AgentEvent) {
        let mut state = self
            .relay
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.critical_reservations = state.critical_reservations.saturating_sub(1);
        self.completed = true;
        if !state.closed {
            let sequence = next_sequence(&mut state);
            state.critical.push_back(RelayEvent { sequence, event });
        }
        drop(state);
        self.relay.inner.notify.notify_one();
    }
}

impl Drop for CriticalReservation {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut state = self
            .relay
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.critical_reservations = state.critical_reservations.saturating_sub(1);
        drop(state);
        self.relay.inner.space.notify_one();
        self.relay.inner.notify.notify_one();
    }
}

impl MessageReservation {
    fn publish(mut self, event: SubagentEvent) {
        let mut state = self
            .relay
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.message_reservations = state.message_reservations.saturating_sub(1);
        if !state.closed {
            let sequence = next_sequence(&mut state);
            state.critical.push_back(RelayEvent {
                sequence,
                event: wrap_event(&self.child, self.ordinal, event),
            });
        }
        self.completed = true;
        drop(state);
        self.relay.inner.notify.notify_one();
        self.relay.inner.space.notify_one();
    }
}

impl Drop for MessageReservation {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut state = self
            .relay
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.message_reservations = state.message_reservations.saturating_sub(1);
        if !state.closed {
            let sequence = next_sequence(&mut state);
            state.critical.push_back(RelayEvent {
                sequence,
                event: wrap_event(
                    &self.child,
                    self.ordinal,
                    SubagentEvent::MessageRejected {
                        request_id: self.request_id.as_str().to_string(),
                        text: bounded_event_text(&self.text),
                        reason: MessageRejectionReason::AdmissionClosed,
                    },
                ),
            });
        }
        drop(state);
        self.relay.inner.notify.notify_one();
        self.relay.inner.space.notify_one();
    }
}

#[derive(Clone, Copy)]
enum RelaySlot {
    Spawned,
    State,
    Cleanup,
    Terminal,
}

fn state_event_kind(event: &AgentEvent) -> Option<RelaySlot> {
    match event {
        AgentEvent::Subagent { event, .. } => match event.as_ref() {
            SubagentEvent::Spawned { .. } => Some(RelaySlot::Spawned),
            SubagentEvent::State(_) => Some(RelaySlot::State),
            SubagentEvent::Cleanup(_) => Some(RelaySlot::Cleanup),
            SubagentEvent::Terminal { .. } => Some(RelaySlot::Terminal),
            _ => None,
        },
        _ => None,
    }
}

fn is_critical_event(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::Subagent { event, .. } => match event.as_ref() {
            SubagentEvent::Spawned { .. }
            | SubagentEvent::State(_)
            | SubagentEvent::Terminal { .. }
            | SubagentEvent::Cleanup(_) => false,
            SubagentEvent::Inner(inner) => !matches!(
                inner.as_ref(),
                AgentEvent::TextChunk(_) | AgentEvent::ReasoningChunk(_)
            ),
            SubagentEvent::ApprovalWithdrawn { .. }
            | SubagentEvent::MessageRouted { .. }
            | SubagentEvent::MessageRejected { .. } => true,
        },
        _ => false,
    }
}

fn wrap_event(id: &SubagentId, ordinal: u16, event: SubagentEvent) -> AgentEvent {
    AgentEvent::Subagent {
        id: id.clone(),
        ordinal,
        event: Box::new(event),
    }
}

fn is_volatile_event(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::Subagent { event, .. }
            if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                if matches!(inner.as_ref(), AgentEvent::TextChunk(_) | AgentEvent::ReasoningChunk(_)))
    )
}

fn push_volatile(state: &mut EventRelayState, mut item: RelayEvent) {
    const EARLIER_MARKER: &str = "…[earlier output truncated]";
    const CHUNK_MARKER: &str = "…[output truncated]";
    let Some(text) = volatile_text(&item.event) else {
        return;
    };
    if text.is_empty() {
        return;
    }
    let chunk_truncated = text.len() > MAX_COALESCED_TEXT_BYTES;
    let text = text.to_string();
    let mut discarded_older = false;
    loop {
        let marker = if discarded_older {
            EARLIER_MARKER
        } else if chunk_truncated {
            CHUNK_MARKER
        } else {
            ""
        };
        let incoming_bytes = marker.len().saturating_add(
            text.len()
                .min(MAX_COALESCED_TEXT_BYTES.saturating_sub(marker.len())),
        );
        if state.volatile_bytes.saturating_add(incoming_bytes) <= MAX_COALESCED_TEXT_BYTES
            && state.volatile.len() < MAX_CHILD_EVENTS_BUFFERED
        {
            break;
        }
        let Some(removed) = state.volatile.pop_front() else {
            break;
        };
        state.volatile_bytes = state
            .volatile_bytes
            .saturating_sub(volatile_text(&removed.event).map_or(0, str::len));
        discarded_older = true;
    }
    let marker = if discarded_older {
        Some(EARLIER_MARKER)
    } else if chunk_truncated {
        Some(CHUNK_MARKER)
    } else {
        None
    };
    let budget = MAX_COALESCED_TEXT_BYTES.saturating_sub(marker.map_or(0, str::len));
    let suffix = utf8_suffix(&text, budget);
    let text = match marker {
        Some(marker) => format!("{marker}{suffix}"),
        None => suffix.to_string(),
    };
    if text != volatile_text(&item.event).unwrap_or_default() {
        item.event = with_volatile_text(item.event, text.clone());
    }
    state.volatile_bytes = state.volatile_bytes.saturating_add(text.len());
    state.volatile.push_back(item);
}

fn volatile_text(event: &AgentEvent) -> Option<&str> {
    match event {
        AgentEvent::Subagent { event, .. } => match event.as_ref() {
            SubagentEvent::Inner(inner) => match inner.as_ref() {
                AgentEvent::TextChunk(text) | AgentEvent::ReasoningChunk(text) => Some(text),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn with_volatile_text(event: AgentEvent, text: String) -> AgentEvent {
    match event {
        AgentEvent::Subagent { id, ordinal, event } => {
            let event = match *event {
                SubagentEvent::Inner(inner) => match *inner {
                    AgentEvent::TextChunk(_) => AgentEvent::TextChunk(text),
                    AgentEvent::ReasoningChunk(_) => AgentEvent::ReasoningChunk(text),
                    other => other,
                },
                other => {
                    return AgentEvent::Subagent {
                        id,
                        ordinal,
                        event: Box::new(other),
                    };
                }
            };
            AgentEvent::Subagent {
                id,
                ordinal,
                event: Box::new(SubagentEvent::Inner(Box::new(event))),
            }
        }
        event => event,
    }
}

fn utf8_suffix(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Runtime-owned, UI-safe access to child state. The handle is opaque and
/// scoped to the root session bound by the supervisor.
#[derive(Clone)]
pub struct SubagentRuntimeHandle {
    supervisor: SubagentSupervisor,
}

impl fmt::Debug for SubagentRuntimeHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentRuntimeHandle")
            .field("live_children", &self.supervisor.live_child_count())
            .finish_non_exhaustive()
    }
}

/// Admission occupancy in the active supervisor, including pending registrations
/// and children whose retained finalizers have not been confirmed and retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubagentOccupancySnapshot {
    pub capacity: usize,
    pub operation_owned: usize,
}

impl SubagentOccupancySnapshot {
    /// Returns the total number of occupied admission slots represented here.
    pub const fn total(&self) -> usize {
        self.operation_owned
    }
}

impl Default for SubagentOccupancySnapshot {
    fn default() -> Self {
        Self {
            capacity: MAX_CONCURRENT_CHILDREN,
            operation_owned: 0,
        }
    }
}

/// What the bounded retained-owner drain observed for each child.
#[derive(Clone, Debug, Default)]
pub struct SupervisorDrainReport {
    pub children: Vec<ChildCleanup>,
    pub mutations: Vec<(SubagentId, MutationDrain)>,
}

impl SubagentRuntimeHandle {
    pub(crate) fn new(supervisor: SubagentSupervisor) -> Self {
        Self { supervisor }
    }

    /// Returns the counts used by live child admission in this runtime.
    pub fn occupancy(&self) -> SubagentOccupancySnapshot {
        self.supervisor.occupancy_snapshot()
    }

    pub async fn cancel_selected(
        &self,
        ids: &[SubagentId],
    ) -> Vec<(SubagentId, Result<CancelOutcome, SubagentError>)> {
        self.supervisor.cancel_ids(ids).await
    }

    /// Route a steering message to one live child selected by the user.
    pub async fn send_to_child(
        &self,
        id: &SubagentId,
        text: String,
    ) -> Result<MessageRoute, SubagentError> {
        self.supervisor.send_message(id, text).await
    }

    pub async fn resolve_child_approval(
        &self,
        id: &SubagentId,
        request_id: &ToolCallId,
        decisions: Vec<(ToolCallId, ApprovalDecision)>,
    ) -> Result<ApprovalRouteOutcome, SubagentError> {
        self.supervisor
            .route_approval(id, request_id, decisions)
            .await
    }

    pub async fn withdraw_child_approval(
        &self,
        id: &SubagentId,
        request_id: &ToolCallId,
    ) -> Result<ApprovalRouteOutcome, SubagentError> {
        self.supervisor.withdraw_approval(id, request_id).await
    }

    pub async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError> {
        self.supervisor.status(scope).await
    }

    pub async fn result(&self, id: &SubagentId) -> Result<Option<SubagentOutcome>, SubagentError> {
        self.supervisor.result(id).await
    }

    pub async fn restore_transcript(
        &self,
        id: &SubagentId,
    ) -> Result<Option<Vec<IdentifiedHistoryEntry>>, SubagentError> {
        self.supervisor.restore_transcript(id).await
    }

    pub async fn shutdown_all(&self, deadline: Duration) -> CleanupReport {
        self.supervisor.shutdown_all(deadline).await
    }

    pub async fn drain_retained(&self, deadline: Duration) -> SupervisorDrainReport {
        self.supervisor.drain_retained(deadline).await
    }
}

impl SubagentSupervisor {
    pub(crate) fn new(
        history: Arc<History>,
        factory: Arc<dyn ChildRunnerFactory>,
    ) -> Result<Self, RuntimeKeyGenerationError> {
        let runtime_key = RuntimeKey::generate()?;
        let live_runtime = crate::identity::register_live_runtime(&runtime_key);
        let (changed_tx, _) = watch::channel(0);
        Ok(Self {
            inner: Arc::new(SupervisorInner {
                history,
                factory,
                activity: ActivityAuthority::default(),
                runtime_key,
                _live_runtime: live_runtime,
                state: Mutex::new(SupervisorState {
                    root_session_id: None,
                    globally_closed: false,
                    next_message_id: 0,
                    operations: HashMap::new(),
                    children: HashMap::new(),
                    retained_owners: HashMap::new(),
                    retained_relays: HashMap::new(),
                    occurrences: HashMap::new(),
                    pending_messages: HashMap::new(),
                    pending_order: VecDeque::new(),
                }),
                changed_tx,
            }),
        })
    }

    pub(crate) fn runtime_handle(&self) -> SubagentRuntimeHandle {
        SubagentRuntimeHandle::new(self.clone())
    }

    pub(crate) fn host(&self) -> Arc<dyn SubagentHost> {
        Arc::new(self.clone())
    }

    pub(crate) fn cleanup(&self) -> Arc<dyn SubagentCleanup> {
        Arc::new(self.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SupervisorState> {
        self.inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        })
    }

    fn live_child_count(&self) -> usize {
        self.lock().children.len()
    }

    fn occupancy_snapshot(&self) -> SubagentOccupancySnapshot {
        SubagentOccupancySnapshot {
            operation_owned: self.live_child_count(),
            ..SubagentOccupancySnapshot::default()
        }
    }

    fn operation_children_snapshot_locked(
        &self,
        state: &SupervisorState,
        operation: OperationId,
    ) -> Result<OperationChildrenSnapshot, ChildRunnerError> {
        if state.globally_closed
            || !state
                .operations
                .get(&operation)
                .is_some_and(|entry| !entry.closed && !entry.finish_requested)
        {
            return Err(ChildRunnerError::OperationFinished { operation });
        }

        let mut snapshot = OperationChildrenSnapshot {
            runtime_key: self.inner.runtime_key.clone(),
            waiting: Vec::new(),
            persistence_failures: Vec::new(),
        };
        for cell in state
            .children
            .values()
            .filter(|cell| cell.owner_operation == Some(operation))
        {
            match cell.view_tx.borrow().cleanup.as_ref() {
                Some(ChildCleanupOutcome::FinalizationFailed(error)) => snapshot
                    .persistence_failures
                    .push((cell.id.clone(), error.to_string())),
                None
                | Some(
                    ChildCleanupOutcome::Finalized
                    | ChildCleanupOutcome::Aborted
                    | ChildCleanupOutcome::Panicked(_)
                    | ChildCleanupOutcome::Incomplete(_),
                ) => snapshot.waiting.push(cell.id.clone()),
            }
        }
        snapshot
            .waiting
            .sort_by(|left, right| left.as_str().cmp(right.as_str()));
        snapshot
            .persistence_failures
            .sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
        Ok(snapshot)
    }

    fn bound_session(&self) -> Result<String, ChildRunnerError> {
        self.lock()
            .root_session_id
            .clone()
            .ok_or(ChildRunnerError::RootSessionUnbound)
    }

    fn child(&self, id: &SubagentId) -> Option<Arc<ChildCell>> {
        self.lock().children.get(id).cloned()
    }

    fn operation(&self, id: OperationId) -> Option<OperationEntrySnapshot> {
        self.lock()
            .operations
            .get(&id)
            .map(|entry| OperationEntrySnapshot {
                closed: entry.closed,
                activity: entry.activity.clone(),
            })
    }
}

async fn run_registration_owner(
    weak_supervisor: Weak<SupervisorInner>,
    weak_cell: Weak<ChildCell>,
    request: SpawnRequest,
    resolved: ResolvedChildAgent,
    token_ceiling: Option<SharedTokenCeiling>,
    mut command_rx: mpsc::Receiver<ChildCommand>,
) {
    let Some(cell) = weak_cell.upgrade() else {
        return;
    };
    let Some(inner) = weak_supervisor.upgrade() else {
        return;
    };
    let history = Arc::clone(&inner.history);
    let factory = Arc::clone(&inner.factory);
    let activity = inner.activity.clone();
    let runtime_key = inner.runtime_key.clone();
    let operation_activity = cell.owner_operation.and_then(|operation| {
        let state = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        state
            .operations
            .get(&operation)
            .map(|entry| entry.activity.clone())
    });
    drop(inner);

    let registration = SubagentRegistration {
        id: cell.id.clone(),
        child_session_id: cell.child_session_id.clone(),
        continuation_of: cell.continuation_of.clone(),
        occurrence: cell.occurrence.clone(),
        operation_id: cell.owner_operation.map(|operation| operation.to_string()),
        runtime_key: runtime_key.clone(),
        agent: resolved.spec().name().to_string(),
        model: resolved.selection().model.clone(),
        mode: SubagentMode::Spawn,
        prompt: request.prompt.clone(),
        title: cell.title.clone(),
        started_at: SystemTime::now(),
    };
    let registration_result = match register_subagent_with_reconciliation(
        &weak_supervisor,
        &history,
        registration,
        &runtime_key,
    )
    .await
    {
        Ok(result) => Ok(result),
        Err(original) => match history.get_subagent_by_occurrence(&cell.occurrence).await {
            Ok(Some(record)) => {
                if record.id == cell.id {
                    Ok(crate::history::SubagentRegistrationResult {
                        record,
                        created: true,
                    })
                } else {
                    Err(SubagentError::SubagentInProgress(record.id))
                }
            }
            Ok(None) => Err(persistence_error(original)),
            Err(read_error) => Err(persistence_error(read_error)),
        },
    };

    match registration_result {
        Ok(registration) if registration.record.id == cell.id && registration.created => {
            let outcome = None;
            let accepted = SpawnAccepted {
                id: cell.id.clone(),
                ordinal: registration.record.ordinal,
                completion: outcome,
            };
            cell.view_tx.send_modify(|view| {
                view.snapshot.ordinal = registration.record.ordinal;
                view.started_at = Some(registration.record.started_at);
            });
            cell.registration_tx
                .send_replace(RegistrationState::Registered(accepted));
            publish_event(
                &cell.events,
                &cell.id,
                registration.record.ordinal,
                SubagentEvent::Spawned {
                    snapshot: cell.view_tx.borrow().snapshot.clone(),
                    occurrence: cell.occurrence.clone(),
                    model: registration.record.model.clone(),
                    child_session_id: cell.child_session_id.clone(),
                },
            );
        }
        Ok(registration)
            if registration.record.id == cell.id
                && !registration.created
                && matches!(
                    registration.record.status,
                    SubagentRecordStatus::Terminal(_)
                ) =>
        {
            match accepted_from_record(&registration.record) {
                Ok(accepted) => {
                    cell.view_tx.send_modify(|view| {
                        view.snapshot.ordinal = accepted.ordinal;
                        view.snapshot.status = SubagentStatus::Finished(
                            accepted
                                .completion
                                .as_ref()
                                .map(|completion| completion.outcome.status)
                                .unwrap_or(TerminalStatus::Failed),
                        );
                        view.completion = accepted.completion.clone();
                        view.started_at = Some(registration.record.started_at);
                    });
                    cell.registration_tx
                        .send_replace(RegistrationState::Registered(accepted.clone()));
                    publish_event(
                        &cell.events,
                        &cell.id,
                        accepted.ordinal,
                        SubagentEvent::Spawned {
                            snapshot: cell.view_tx.borrow().snapshot.clone(),
                            occurrence: cell.occurrence.clone(),
                            model: registration.record.model.clone(),
                            child_session_id: cell.child_session_id.clone(),
                        },
                    );
                    if let Some(completion) = accepted.completion {
                        publish_event(
                            &cell.events,
                            &cell.id,
                            accepted.ordinal,
                            SubagentEvent::Terminal {
                                snapshot: cell.view_tx.borrow().snapshot.clone(),
                                outcome: completion.outcome,
                                usage: usage_from_record(&registration.record),
                            },
                        );
                    }
                    retire_registration_owner(&weak_supervisor, &cell, &activity);
                    return;
                }
                Err(error) => {
                    cell.registration_tx
                        .send_replace(RegistrationState::Failed(error));
                }
            }
            reject_child_pending(
                &weak_supervisor,
                &cell,
                MessageRejectionReason::AdmissionClosed,
            );
            retire_registration_owner(&weak_supervisor, &cell, &activity);
            return;
        }
        Ok(registration) => {
            cell.registration_tx.send_replace(RegistrationState::Failed(
                SubagentError::SubagentInProgress(registration.record.id.clone()),
            ));
            reject_child_pending(
                &weak_supervisor,
                &cell,
                MessageRejectionReason::AdmissionClosed,
            );
            retire_registration_owner(&weak_supervisor, &cell, &activity);
            return;
        }
        Err(error) => {
            cell.registration_tx
                .send_replace(RegistrationState::Failed(error));
            reject_child_pending(
                &weak_supervisor,
                &cell,
                MessageRejectionReason::AdmissionClosed,
            );
            retire_registration_owner(&weak_supervisor, &cell, &activity);
            return;
        }
    };

    let child_activity = activity.register_child(cell.id.clone(), cell.owner_operation);
    let child_activity = ChildActivitySink::new({
        let child_activity = child_activity.clone();
        let cell = Arc::downgrade(&cell);
        move |next| {
            child_activity.transition(next.clone());
            if let Some(cell) = cell.upgrade() {
                update_child_activity(&cell, next);
            }
        }
    })
    .with_usage_reporter({
        let operation_activity = operation_activity.clone();
        let child = cell.id.clone();
        move |usage| {
            if let Some(operation) = &operation_activity {
                operation.update_child_usage(&child, usage);
            }
        }
    });
    *cell
        .activity_sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child_activity.clone());

    let pending_finalization: Option<FinalizationIntent>;
    let mut finalization_proposal: Option<ChildTerminalProposal> = None;
    let mut cleanup_outcome: Option<ChildCleanupOutcome> = None;
    let actor_start_cancelled = cell
        .intent_tx
        .borrow()
        .is_some_and(|intent| intent.cancelled);
    if actor_start_cancelled {
        child_activity.close_admission();
        child_activity.transition(ChildActivityState::Cancelling);
        let claimed_at = cell
            .intent_tx
            .borrow()
            .map(|intent| intent.claimed_at)
            .unwrap_or_else(Instant::now);
        pending_finalization = Some(FinalizationIntent {
            claimed_at,
            cancelled: true,
            forced_kill: false,
        });
    } else {
        let actor_operation = cell.actor_operation;
        let child_request = ChildRunRequest {
            session_id: cell.child_session_id.clone(),
            id: cell.id.clone(),
            owner_operation: cell.owner_operation,
            actor_operation,
            prompt: request.prompt,
            agent: resolved.clone(),
            token_ceiling,
        };
        let host: Arc<dyn SubagentHost> = Arc::new(WeakSubagentHost {
            supervisor: weak_supervisor.clone(),
        });
        match start_child_actor(
            &weak_supervisor,
            Arc::clone(&factory),
            child_request,
            host,
            child_activity.clone(),
            &cell,
        )
        .await
        {
            Ok(mut actor) => {
                let mutations = actor.mutations().clone();
                let ledger = actor.change_ledger();
                let event_forwarder = actor.take_events().map(|events| {
                    let cell = Arc::clone(&cell);
                    tokio::spawn(async move { forward_child_events(cell, events).await })
                });
                *cell
                    .mutations
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mutations.clone());
                *cell
                    .control
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(actor.control());
                let (proposal, intent, cleanup, usage) = run_child_actor(
                    &weak_supervisor,
                    &cell,
                    actor,
                    &mut command_rx,
                    &mutations,
                    &child_activity,
                )
                .await;
                finalization_proposal = proposal;
                pending_finalization = intent;
                cleanup_outcome = cleanup;
                if let Some(proposal) = finalization_proposal.as_mut() {
                    merge_source_usage(&mut proposal.usage, usage);
                }
                if let Some(operation_activity) = &operation_activity {
                    operation_activity.update_child_usage(&cell.id, usage);
                }
                finalize_retained_child(
                    FinalizationContext {
                        weak_supervisor: &weak_supervisor,
                        cell: &cell,
                        history: &history,
                        activity: &activity,
                        ledger: Some(&ledger),
                        write_capability: resolved.write_capability(),
                        proposal: finalization_proposal.clone(),
                        usage,
                        intent: pending_finalization,
                        cleanup: cleanup_outcome.clone(),
                        event_forwarder,
                    },
                    command_rx,
                )
                .await;
                return;
            }
            Err(error) => {
                finalization_proposal = Some(ChildTerminalProposal {
                    cause: ChildTerminalCause::Failed(error.to_string()),
                    assistant_text: String::new(),
                    usage: BudgetUsage::default(),
                });
                pending_finalization = Some(claim_completion_intent(&weak_supervisor, &cell));
            }
        }
    }

    if let Some(proposal) = &finalization_proposal
        && let Some(operation_activity) = &operation_activity
    {
        operation_activity.update_child_usage(&cell.id, proposal.usage);
    }
    finalize_retained_child(
        FinalizationContext {
            weak_supervisor: &weak_supervisor,
            cell: &cell,
            history: &history,
            activity: &activity,
            ledger: None,
            write_capability: resolved.write_capability(),
            proposal: finalization_proposal,
            usage: BudgetUsage::default(),
            intent: pending_finalization,
            cleanup: cleanup_outcome,
            event_forwarder: None,
        },
        command_rx,
    )
    .await;
}

fn has_live_child_owner(weak_supervisor: &Weak<SupervisorInner>, id: &SubagentId) -> bool {
    let Some(inner) = weak_supervisor.upgrade() else {
        return true;
    };
    inner
        .state
        .lock()
        .unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        })
        .children
        .contains_key(id)
}

async fn register_subagent_with_reconciliation(
    weak_supervisor: &Weak<SupervisorInner>,
    history: &History,
    registration: SubagentRegistration,
    requesting_runtime: &RuntimeKey,
) -> Result<crate::history::SubagentRegistrationResult, crate::history::HistoryError> {
    let mut reconciled = HashSet::new();
    loop {
        let error = match history.register_subagent(registration.clone()).await {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let blocker_id = match &error {
            crate::history::HistoryError::SubagentContinuationInProgress { subagent_id }
            | crate::history::HistoryError::SubagentContinuationNotFinished { subagent_id } => {
                SubagentId::try_from(subagent_id.clone()).ok()
            }
            _ => None,
        };
        let Some(blocker_id) = blocker_id else {
            return Err(error);
        };
        if reconciled.contains(&blocker_id) || has_live_child_owner(weak_supervisor, &blocker_id) {
            return Err(error);
        }
        let stale = history
            .get_subagent(&registration.occurrence.parent_session_id, &blocker_id)
            .await?;
        if !matches!(
            &stale,
            Some(record)
                if record.status == SubagentRecordStatus::FinalizationFailed
                    && record.child_session_id == registration.child_session_id
        ) {
            return Err(error);
        }
        reconciled.insert(blocker_id.clone());
        let reconciled_row = history
            .reconcile_unowned_subagent(
                &registration.occurrence.parent_session_id,
                &blocker_id,
                requesting_runtime,
            )
            .await?;
        if let Some(record) = reconciled_row
            && record.status != SubagentRecordStatus::FinalizationFailed
        {
            continue;
        }
        return Err(error);
    }
}

async fn await_registration(cell: &ChildCell) -> Result<SpawnAccepted, SubagentError> {
    let mut registration = cell.registration_tx.subscribe();
    loop {
        match registration.borrow_and_update().clone() {
            RegistrationState::Starting => {}
            RegistrationState::Registered(accepted) => return Ok(accepted),
            RegistrationState::Failed(error) => return Err(error),
        }
        registration
            .changed()
            .await
            .map_err(|_| SubagentError::HostGone)?;
    }
}

async fn start_child_actor(
    weak_supervisor: &Weak<SupervisorInner>,
    factory: Arc<dyn ChildRunnerFactory>,
    request: ChildRunRequest,
    host: Arc<dyn SubagentHost>,
    activity: ChildActivitySink,
    cell: &ChildCell,
) -> Result<OneRunActor, ChildRunnerError> {
    let mut start = Box::pin(factory.start_one_run(request, host, activity.clone()));
    let mut intent = cell.intent_tx.subscribe();
    let mut cancellation_deadline = None;
    let mut cancellation_observed = false;

    if let Some(claimed) = *intent.borrow_and_update()
        && claimed.cancelled
    {
        activity.close_admission();
        activity.transition(ChildActivityState::Cancelling);
        cancellation_deadline = Some(claimed.claimed_at + super::SUBAGENT_JOIN_TIMEOUT);
        cancellation_observed = true;
    }

    loop {
        tokio::select! {
            biased;
            result = &mut start => return result,
            changed = intent.changed(), if !cancellation_observed => {
                if changed.is_err() {
                    continue;
                }
                if let Some(claimed) = *intent.borrow_and_update()
                    && claimed.cancelled
                {
                    activity.close_admission();
                    activity.transition(ChildActivityState::Cancelling);
                    cancellation_deadline = Some(claimed.claimed_at + super::SUBAGENT_JOIN_TIMEOUT);
                    cancellation_observed = true;
                }
            }
            _ = sleep_until_or_pending(cancellation_deadline), if cancellation_deadline.is_some() => {
                set_child_cleanup(
                    weak_supervisor,
                    cell,
                    ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::ProducerStopPending),
                );
                cancellation_deadline = None;
            }
        }
    }
}

struct WeakSubagentHost {
    supervisor: Weak<SupervisorInner>,
}

impl fmt::Debug for WeakSubagentHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WeakSubagentHost")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl SubagentHost for WeakSubagentHost {
    async fn spawn(&self, request: SpawnRequest) -> Result<SpawnAccepted, SubagentError> {
        let Some(inner) = self.supervisor.upgrade() else {
            return Err(SubagentError::HostGone);
        };
        SubagentSupervisor { inner }.spawn(request).await
    }

    async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError> {
        let Some(inner) = self.supervisor.upgrade() else {
            return Err(SubagentError::HostGone);
        };
        SubagentSupervisor { inner }.status(scope).await
    }

    async fn send(&self, id: &SubagentId, text: String) -> Result<MessageRoute, SubagentError> {
        let Some(inner) = self.supervisor.upgrade() else {
            return Err(SubagentError::HostGone);
        };
        SubagentSupervisor { inner }.send_message(id, text).await
    }

    async fn collect(&self, request: ResultRequest) -> Result<ResultSet, SubagentError> {
        let Some(inner) = self.supervisor.upgrade() else {
            return Err(SubagentError::HostGone);
        };
        SubagentSupervisor { inner }.collect_results(request).await
    }

    async fn cancel(
        &self,
        ids: &[SubagentId],
    ) -> Result<Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>, SubagentError> {
        let Some(inner) = self.supervisor.upgrade() else {
            return Err(SubagentError::HostGone);
        };
        Ok(SubagentSupervisor { inner }.cancel_ids(ids).await)
    }

    fn roster(&self) -> Vec<SubagentChoice> {
        self.supervisor
            .upgrade()
            .map(|inner| inner.factory.choices())
            .unwrap_or_default()
    }
}

async fn run_child_actor(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &Arc<ChildCell>,
    mut actor: OneRunActor,
    command_rx: &mut mpsc::Receiver<ChildCommand>,
    mutations: &MutationSupervisor,
    activity: &ChildActivitySink,
) -> (
    Option<ChildTerminalProposal>,
    Option<FinalizationIntent>,
    Option<ChildCleanupOutcome>,
    BudgetUsage,
) {
    let control = actor.control();
    let mut intent_rx = cell.intent_tx.subscribe();
    let mut cancel_task: Option<ChildCancellationFuture> = None;
    let mut pending_commands = FuturesUnordered::<Pin<Box<dyn Future<Output = ()> + Send>>>::new();
    let mut cancel_deadline = None;
    let mut forced_kill = false;

    if let Some(intent) = *intent_rx.borrow()
        && intent.cancelled
    {
        control.close_admission();
        mutations.close_admission();
        activity.transition(ChildActivityState::Cancelling);
        cancel_deadline = Some(intent.claimed_at + super::SUBAGENT_JOIN_TIMEOUT);
        let cancelling = control.clone();
        cancel_task = Some(Box::pin(async move { cancelling.cancel().await }));
    }

    let mut join = Box::pin(actor.join());
    let joined = loop {
        tokio::select! {
            result = &mut join => {
                break result;
            }
            command = command_rx.recv() => {
                if let Some(command) = command {
                    let weak_supervisor = weak_supervisor.clone();
                    let cell = Arc::clone(cell);
                    let control = control.clone();
                    pending_commands.push(Box::pin(async move {
                        handle_child_command(&weak_supervisor, cell, &control, command).await;
                    }));
                }
            }
            _ = pending_commands.next(), if !pending_commands.is_empty() => {}
            changed = intent_rx.changed(), if cancel_deadline.is_none() => {
                if changed.is_err() {
                    continue;
                }
                if let Some(intent) = *intent_rx.borrow()
                    && intent.cancelled
                {
                    control.close_admission();
                    mutations.close_admission();
                    activity.transition(ChildActivityState::Cancelling);
                    cancel_deadline = Some(intent.claimed_at + super::SUBAGENT_JOIN_TIMEOUT);
                    let cancelling = control.clone();
                    cancel_task = Some(Box::pin(async move { cancelling.cancel().await }));
                }
            }
            result = async {
                match cancel_task.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            }, if cancel_task.is_some() => {
                if let Err(error) = result {
                    tracing::debug!(%error, child = %cell.id, "child cancellation input was not accepted");
                }
                cancel_task = None;
            }
            _ = sleep_until_or_pending(cancel_deadline), if cancel_deadline.is_some() => {
                set_child_cleanup(
                    weak_supervisor,
                    cell,
                    ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::ProducerStopPending),
                );
                control.abort();
                forced_kill = true;
                cancel_deadline = None;
                update_forced_kill(weak_supervisor, cell);
            }
        }
    };

    control.close_admission();
    control.wait_producers().await;

    let intent = Some(claim_completion_intent(weak_supervisor, cell));
    let source_usage = control.source_usage_snapshot();
    if forced_kill {
        update_forced_kill(weak_supervisor, cell);
    }
    let (proposal, cleanup) = match joined {
        Ok(proposal) => (Some(proposal), None),
        Err(ChildActorError::Aborted) => (None, Some(ChildCleanupOutcome::Aborted)),
        Err(ChildActorError::Panicked) => (
            None,
            Some(ChildCleanupOutcome::panicked("child actor panicked")),
        ),
        Err(ChildActorError::Runner(_)) | Err(ChildActorError::MissingProposal) => (None, None),
    };
    (proposal, intent, cleanup, source_usage)
}

fn merge_source_usage(proposal: &mut BudgetUsage, source: BudgetUsage) {
    proposal.model_requests = proposal.model_requests.max(source.model_requests);
    proposal.tool_calls = proposal.tool_calls.max(source.tool_calls);
    proposal.reported_input_tokens = proposal
        .reported_input_tokens
        .max(source.reported_input_tokens);
    proposal.reported_output_tokens = proposal
        .reported_output_tokens
        .max(source.reported_output_tokens);
    proposal.cached_input_tokens = proposal.cached_input_tokens.max(source.cached_input_tokens);
    proposal.cache_write_tokens = proposal.cache_write_tokens.max(source.cache_write_tokens);
}

async fn sleep_until_or_pending(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn claim_completion_intent(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &ChildCell,
) -> FinalizationIntent {
    if let Some(inner) = weak_supervisor.upgrade() {
        let _lifecycle = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        if let Some(existing) = *cell.intent_tx.borrow() {
            return existing;
        }
        let intent = FinalizationIntent {
            claimed_at: Instant::now(),
            cancelled: false,
            forced_kill: false,
        };
        cell.intent_tx.send_replace(Some(intent));
        intent
    } else {
        FinalizationIntent {
            claimed_at: Instant::now(),
            cancelled: false,
            forced_kill: false,
        }
    }
}

fn update_forced_kill(weak_supervisor: &Weak<SupervisorInner>, cell: &ChildCell) {
    if let Some(inner) = weak_supervisor.upgrade() {
        let _lifecycle = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        let current_intent = *cell.intent_tx.borrow();
        if let Some(mut intent) = current_intent {
            intent.forced_kill = true;
            cell.intent_tx.send_replace(Some(intent));
        }
    }
}

fn update_child_activity(cell: &ChildCell, state: ChildActivityState) {
    let mut view = cell.view_tx.borrow().clone();
    view.snapshot.status = match state {
        ChildActivityState::Working => SubagentStatus::Working,
        ChildActivityState::WaitingApproval => SubagentStatus::WaitingApproval,
        ChildActivityState::WaitingWriter { holder } => SubagentStatus::WaitingWriter { holder },
        ChildActivityState::Cancelling => SubagentStatus::Cancelling,
        ChildActivityState::Finished => view.snapshot.status.clone(),
    };
    cell.view_tx.send_replace(view.clone());
    publish_event(
        &cell.events,
        &cell.id,
        view.snapshot.ordinal,
        SubagentEvent::State(view.snapshot),
    );
}

async fn forward_child_events(cell: Arc<ChildCell>, mut events: mpsc::Receiver<AgentEvent>) {
    while let Some(event) = events.recv().await {
        forward_child_event(Arc::clone(&cell), event).await;
    }
}

async fn forward_child_event(cell: Arc<ChildCell>, mut event: AgentEvent) {
    match &event {
        AgentEvent::ApprovalRequested {
            request_id, calls, ..
        } => {
            cell.pending_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(ToolCallId::from(request_id.as_str()), calls.clone());
        }
        AgentEvent::PromptTurnComplete { .. }
        | AgentEvent::PromptTurnCancelled
        | AgentEvent::BudgetExhausted { .. } => return,
        AgentEvent::Subagent { .. } => {
            tracing::warn!(child = %cell.id, "nested subagent lifecycle event was suppressed");
            return;
        }
        _ => {}
    }
    if let AgentEvent::Error(detail) = &mut event {
        *detail = bounded_event_text(detail);
    }
    let snapshot = cell.view_tx.borrow().snapshot.clone();
    let event = wrap_event(
        &cell.id,
        snapshot.ordinal,
        SubagentEvent::Inner(Box::new(event)),
    );
    if is_volatile_event(&event) {
        cell.events.publish(event);
    } else {
        cell.events.publish_critical(event).await;
    }
}

fn publish_event(relay: &EventRelay, id: &SubagentId, ordinal: u16, event: SubagentEvent) {
    relay.publish(wrap_event(id, ordinal, event));
}

fn bounded_event_text(text: &str) -> String {
    const MARKER: &str = "…[truncated]";
    if text.len() <= MAX_COALESCED_TEXT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_COALESCED_TEXT_BYTES.saturating_sub(MARKER.len());
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}{}", &text[..end], MARKER)
}

async fn handle_child_command(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: Arc<ChildCell>,
    control: &OneRunControl,
    command: ChildCommand,
) {
    match command {
        ChildCommand::Send {
            request_id,
            text,
            reply,
        } => {
            let ack = control
                .send_message(SteerRequest::new(request_id.clone(), text))
                .await;
            let (result, event_reason) = match ack {
                Ok(SubagentSteerAck::Queued) => (Ok(MessageRoute::Steered), None),
                Ok(SubagentSteerAck::Rejected(reason)) => {
                    let error = message_rejection(cell.as_ref(), reason);
                    let event = match &error {
                        SubagentError::MessageRejected { reason, .. } => Some(*reason),
                        SubagentError::MessagePersistenceFailed(_) => {
                            Some(MessageRejectionReason::PersistenceFailed)
                        }
                        _ => None,
                    };
                    (Err(error), event)
                }
                Err(_) => (
                    Err(SubagentError::MessageRejected {
                        id: cell.id.clone(),
                        reason: MessageRejectionReason::AdmissionClosed,
                    }),
                    Some(MessageRejectionReason::AdmissionClosed),
                ),
            };
            if let Some(pending) = take_pending_message(weak_supervisor, &request_id) {
                let text = bounded_event_text(&pending.reservation.text);
                let event = match event_reason {
                    Some(reason) => SubagentEvent::MessageRejected {
                        request_id: request_id.as_str().to_string(),
                        text,
                        reason,
                    },
                    None => SubagentEvent::MessageRouted {
                        request_id: request_id.as_str().to_string(),
                        text,
                    },
                };
                pending.reservation.publish(event);
            }
            if reply.send(result).is_err() {
                tracing::debug!(child = %cell.id, "steering caller ended before receiving its result");
            }
        }
        ChildCommand::ResolveApproval {
            request_id,
            decisions,
            reply,
        } => {
            let result = control
                .resolve_approval(request_id.clone(), decisions)
                .await
                .map_err(|_| SubagentError::HostGone);
            if result.is_ok() {
                cell.pending_approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&request_id);
            }
            if reply.send(result).is_err() {
                tracing::debug!(child = %cell.id, "approval caller ended before receiving its result");
            }
        }
        ChildCommand::WithdrawApproval { request_id, reply } => {
            let event_reservation = cell.events.reserve_critical().await;
            let result = control
                .withdraw_approval(&request_id)
                .await
                .map_err(|_| SubagentError::HostGone);
            if let Ok(ApprovalRouteOutcome::Withdrawn) = result {
                cell.pending_approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&request_id);
                let ordinal = cell.view_tx.borrow().snapshot.ordinal;
                if let Some(reservation) = event_reservation {
                    reservation.publish(wrap_event(
                        &cell.id,
                        ordinal,
                        SubagentEvent::ApprovalWithdrawn {
                            request_id: request_id.as_str().to_string(),
                        },
                    ));
                } else {
                    tracing::warn!(child = %cell.id, "approval withdrawal committed after event relay closed");
                }
            } else if result.is_ok() {
                cell.pending_approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&request_id);
            }
            if reply.send(result).is_err() {
                tracing::debug!(child = %cell.id, "approval withdrawal caller ended before receiving its result");
            }
        }
        ChildCommand::RetryFinalization { reply } => {
            if reply
                .send(Err(SubagentError::SubagentStopping(cell.id.clone())))
                .is_err()
            {
                tracing::debug!(child = %cell.id, "retry caller ended before receiving its result");
            }
        }
    }
}

fn message_rejection(cell: &ChildCell, reason: SteerRejection) -> SubagentError {
    match reason {
        SteerRejection::QueueLimit => SubagentError::MessageRejected {
            id: cell.id.clone(),
            reason: MessageRejectionReason::QueueFull,
        },
        SteerRejection::ByteLimit => SubagentError::MessageRejected {
            id: cell.id.clone(),
            reason: MessageRejectionReason::PayloadTooLarge,
        },
        SteerRejection::DuplicateId => SubagentError::MessageRejected {
            id: cell.id.clone(),
            reason: MessageRejectionReason::DuplicatePending,
        },
        SteerRejection::PersistenceFailed => {
            SubagentError::MessagePersistenceFailed(cell.id.clone())
        }
        SteerRejection::OperationMismatch
        | SteerRejection::NoActivePromptTurn
        | SteerRejection::PromptTurnCancelled
        | SteerRejection::PromptTurnTerminated => SubagentError::MessageRejected {
            id: cell.id.clone(),
            reason: MessageRejectionReason::AdmissionClosed,
        },
    }
}

fn take_pending_message(
    weak_supervisor: &Weak<SupervisorInner>,
    request_id: &SteerId,
) -> Option<PendingMessage> {
    let inner = weak_supervisor.upgrade()?;
    let mut state = inner.state.lock().unwrap_or_else(|poisoned| {
        tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
        poisoned.into_inner()
    });
    let message = state.pending_messages.remove(request_id)?;
    state.pending_order.retain(|pending| pending != request_id);
    Some(message)
}

fn reject_child_pending(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &ChildCell,
    reason: MessageRejectionReason,
) {
    let Some(inner) = weak_supervisor.upgrade() else {
        return;
    };
    let pending = {
        let mut state = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        let ids = state
            .pending_order
            .iter()
            .filter(|id| {
                state
                    .pending_messages
                    .get(*id)
                    .is_some_and(|message| message.reservation.child == cell.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        ids.into_iter()
            .filter_map(|id| {
                state.pending_order.retain(|queued| queued != &id);
                state
                    .pending_messages
                    .remove(&id)
                    .map(|message| (id, message))
            })
            .collect::<Vec<_>>()
    };
    for (request_id, message) in pending {
        let text = bounded_event_text(&message.reservation.text);
        message.reservation.publish(SubagentEvent::MessageRejected {
            request_id: request_id.as_str().to_string(),
            text,
            reason,
        });
    }
}

fn retire_registration_owner(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &ChildCell,
    activity: &ActivityAuthority,
) {
    activity.retire_child(&cell.id);
    cell.events.close();
    let Some(inner) = weak_supervisor.upgrade() else {
        return;
    };
    let mut state = inner.state.lock().unwrap_or_else(|poisoned| {
        tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
        poisoned.into_inner()
    });
    track_retained_relay(&inner, &mut state, cell);
    state.children.remove(&cell.id);
    state.retained_owners.remove(&cell.id);
    state.occurrences.retain(|_, id| id != &cell.id);
    if let Some(operation) = cell.owner_operation {
        let release = state.operations.get_mut(&operation).is_some_and(|entry| {
            entry.children.remove(&cell.id);
            entry.finish_requested && entry.closed && entry.children.is_empty()
        });
        if release {
            state.operations.remove(&operation);
        }
    }
    signal_lifecycle_change(&inner);
}

fn signal_lifecycle_change(inner: &SupervisorInner) {
    inner
        .changed_tx
        .send_modify(|generation| *generation = generation.wrapping_add(1));
}

fn track_retained_relay(
    inner: &Arc<SupervisorInner>,
    state: &mut SupervisorState,
    cell: &ChildCell,
) {
    let id = cell.id.clone();
    let relay = cell.events.clone();
    let finalization_failure = match cell.view_tx.borrow().cleanup.clone() {
        Some(ChildCleanupOutcome::FinalizationFailed(error)) => Some(error),
        Some(
            ChildCleanupOutcome::Finalized
            | ChildCleanupOutcome::Aborted
            | ChildCleanupOutcome::Panicked(_)
            | ChildCleanupOutcome::Incomplete(_),
        )
        | None => None,
    };
    state.retained_relays.insert(
        id.clone(),
        RetainedRelay {
            relay: relay.clone(),
            finalization_failure,
        },
    );
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        relay.drain().await;
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let mut state = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        state.retained_relays.remove(&id);
    });
}

async fn publish_child_terminal(
    cell: Arc<ChildCell>,
    event_forwarder: Option<JoinHandle<()>>,
    snapshot: SubagentSnapshot,
    outcome: SubagentOutcome,
    usage: BudgetUsage,
) {
    if let Some(forwarder) = event_forwarder
        && let Err(error) = forwarder.await
    {
        tracing::warn!(child = %cell.id, %error, "child event forwarder ended before relay drain");
    }
    let mut request_ids = {
        let mut pending = cell
            .pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request_ids = pending.keys().cloned().collect::<Vec<_>>();
        pending.clear();
        request_ids
    };
    request_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    for request_id in request_ids {
        cell.events
            .publish_critical(wrap_event(
                &cell.id,
                snapshot.ordinal,
                SubagentEvent::ApprovalWithdrawn {
                    request_id: request_id.as_str().to_string(),
                },
            ))
            .await;
    }
    publish_event(
        &cell.events,
        &cell.id,
        snapshot.ordinal,
        SubagentEvent::Terminal {
            snapshot,
            outcome,
            usage,
        },
    );
    cell.events.close();
}

struct FinalizationContext<'a> {
    weak_supervisor: &'a Weak<SupervisorInner>,
    cell: &'a Arc<ChildCell>,
    history: &'a Arc<History>,
    activity: &'a ActivityAuthority,
    ledger: Option<&'a ChangeLedgerHandle>,
    write_capability: WriteCapability,
    proposal: Option<ChildTerminalProposal>,
    usage: BudgetUsage,
    intent: Option<FinalizationIntent>,
    cleanup: Option<ChildCleanupOutcome>,
    event_forwarder: Option<JoinHandle<()>>,
}

struct FinalizationRecordContext<'a> {
    history: &'a History,
    cell: &'a ChildCell,
    ledger: Option<&'a ChangeLedgerHandle>,
    write_capability: WriteCapability,
    proposal: Option<&'a ChildTerminalProposal>,
    usage: BudgetUsage,
    intent: FinalizationIntent,
    cleanup: Option<&'a ChildCleanupOutcome>,
}

enum FinalizationRetryPhase {
    TerminalAttempt(usize),
    Checkpoint(Arc<crate::history::HistoryError>),
}

type ChildCancellationFuture = Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send>>;

async fn finalize_retained_child(
    context: FinalizationContext<'_>,
    mut command_rx: mpsc::Receiver<ChildCommand>,
) {
    let FinalizationContext {
        weak_supervisor,
        cell,
        history,
        activity,
        mut ledger,
        write_capability,
        mut proposal,
        usage,
        intent,
        cleanup,
        mut event_forwarder,
    } = context;
    let intent = intent.unwrap_or_else(|| claim_completion_intent(weak_supervisor, cell));
    let mut terminal_usage = proposal
        .as_ref()
        .map(|proposal| proposal.usage)
        .unwrap_or_default();
    merge_source_usage(&mut terminal_usage, usage);
    let deadline = intent.claimed_at
        + if intent.cancelled {
            MAX_CANCEL_WAIT
        } else {
            super::SUBAGENT_DRAIN_TIMEOUT
        };
    if let Some(activity_sink) = cell
        .activity_sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        activity_sink.close_admission();
        activity_sink.transition(ChildActivityState::Cancelling);
    }
    cell.view_tx.send_modify(|view| {
        if view.completion.is_none() {
            view.snapshot.status = SubagentStatus::Cancelling;
        }
    });
    cell.control
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .inspect(|control| control.close_admission());
    let mut mutations = cell
        .mutations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(mutations) = &mutations {
        mutations.close_admission();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if mutations.close_admission_and_settle_within(remaining).await
            == MutationDrain::StillRunning
        {
            set_child_cleanup(
                weak_supervisor,
                cell,
                ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::MutationsStillRunning),
            );
            reject_child_pending(
                weak_supervisor,
                cell,
                MessageRejectionReason::AdmissionClosed,
            );
            mutations.settle().await;
        }
    }
    cell.view_tx.send_modify(|view| view.cleanup = None);
    reject_child_pending(
        weak_supervisor,
        cell,
        MessageRejectionReason::AdmissionClosed,
    );

    let mut retry_replies = Vec::<oneshot::Sender<Result<(), SubagentError>>>::new();
    let mut retry_delay = FINALIZATION_RETRY_INITIAL;
    let mut marker_attempted = false;
    let mut phase = FinalizationRetryPhase::TerminalAttempt(1);
    loop {
        match phase {
            FinalizationRetryPhase::Checkpoint(source) => {
                match history
                    .checkpoint_subagent_finalization_failed(
                        &cell.occurrence.parent_session_id,
                        &cell.id,
                    )
                    .await
                {
                    Ok(
                        SubagentFinalizationCheckpoint::Marked
                        | SubagentFinalizationCheckpoint::AlreadyTerminal
                        | SubagentFinalizationCheckpoint::Missing,
                    ) => {
                        activity.retire_child(&cell.id);
                        retire_failed_child_owner(
                            weak_supervisor,
                            cell,
                            command_rx,
                            Arc::clone(&source),
                            &mut retry_replies,
                            event_forwarder.take(),
                        );
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(
                            child = %cell.id,
                            %error,
                            "could not confirm failed subagent finalization; retaining owner"
                        );
                        reply_finalization_retries(
                            cell,
                            &mut retry_replies,
                            Err(Arc::clone(&source)),
                        );
                        wait_for_finalization_retry(
                            cell,
                            &mut command_rx,
                            retry_delay,
                            &source,
                            &mut retry_replies,
                        )
                        .await;
                        phase = FinalizationRetryPhase::Checkpoint(source);
                    }
                }
            }
            FinalizationRetryPhase::TerminalAttempt(attempt) => {
                let result = finalize_record(FinalizationRecordContext {
                    history,
                    cell: cell.as_ref(),
                    ledger,
                    write_capability,
                    proposal: proposal.as_ref(),
                    usage: terminal_usage,
                    intent,
                    cleanup: cleanup.as_ref(),
                })
                .await;
                match result {
                    Ok((status, completion)) => {
                        let outcome = completion.outcome.clone();
                        let cleanup = cleanup.clone().unwrap_or(ChildCleanupOutcome::Finalized);
                        if !matches!(cleanup, ChildCleanupOutcome::Finalized) {
                            let cleanup_event = CleanupEvent::from(&ChildCleanup {
                                id: cell.id.clone(),
                                outcome: cleanup.clone(),
                            });
                            publish_event(
                                &cell.events,
                                &cell.id,
                                cell.view_tx.borrow().snapshot.ordinal,
                                SubagentEvent::Cleanup(vec![cleanup_event]),
                            );
                        }
                        cell.view_tx.send_modify(|view| {
                            view.snapshot.status = SubagentStatus::Finished(status);
                            view.completion = Some(completion.clone());
                            view.cleanup = Some(cleanup);
                            view.owner_retired = false;
                        });
                        cell.control
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        let snapshot = cell.view_tx.borrow().snapshot.clone();
                        let event_forwarder = event_forwarder.take();
                        tokio::spawn(publish_child_terminal(
                            Arc::clone(cell),
                            event_forwarder,
                            snapshot,
                            outcome,
                            terminal_usage,
                        ));
                        activity.retire_child(&cell.id);
                        reply_finalization_retries(cell, &mut retry_replies, Ok(()));
                        complete_child_owner(weak_supervisor, cell, status, intent);
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(
                            child = %cell.id,
                            %error,
                            attempt,
                            max_attempts = MAX_FINALIZATION_ATTEMPTS,
                            "failed to finalize subagent result; retaining owner for retry"
                        );
                        if !marker_attempted {
                            marker_attempted = true;
                            if let Err(mark_error) = history
                                .mark_subagent_finalization_failed(
                                    &cell.occurrence.parent_session_id,
                                    &cell.id,
                                )
                                .await
                            {
                                tracing::warn!(child = %cell.id, error = %mark_error, "failed to mark subagent finalization for reconciliation");
                            }
                        }
                        let source = Arc::new(error);
                        set_child_cleanup(
                            weak_supervisor,
                            cell,
                            ChildCleanupOutcome::FinalizationFailed(Arc::clone(&source)),
                        );
                        reply_finalization_retries(
                            cell,
                            &mut retry_replies,
                            Err(Arc::clone(&source)),
                        );
                        if attempt == MAX_FINALIZATION_ATTEMPTS {
                            proposal = None;
                            ledger = None;
                            cell.control
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take();
                            cell.mutations
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take();
                            mutations.take();
                            phase = FinalizationRetryPhase::Checkpoint(Arc::clone(&source));
                        } else {
                            phase = FinalizationRetryPhase::TerminalAttempt(attempt + 1);
                            wait_for_finalization_retry(
                                cell,
                                &mut command_rx,
                                retry_delay,
                                &source,
                                &mut retry_replies,
                            )
                            .await;
                        }
                    }
                }
            }
        }
        retry_delay = retry_delay.saturating_mul(2).min(FINALIZATION_RETRY_MAX);
    }
}

async fn wait_for_finalization_retry(
    cell: &ChildCell,
    command_rx: &mut mpsc::Receiver<ChildCommand>,
    retry_delay: Duration,
    source: &Arc<crate::history::HistoryError>,
    retry_replies: &mut Vec<oneshot::Sender<Result<(), SubagentError>>>,
) {
    let retry_at = Instant::now() + retry_delay;
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(retry_at) => return,
                command = command_rx.recv() => match command {
                Some(ChildCommand::RetryFinalization { reply }) => {
                    if retry_replies.len() < MAX_PENDING_FINALIZATION_RETRIES {
                        retry_replies.push(reply);
                    } else if reply.send(Err(SubagentError::Persistence(Arc::clone(source)))).is_err() {
                        tracing::debug!(child = %cell.id, "retry caller ended after finalization retry queue filled");
                    }
                }
                Some(command) => reject_finalization_command(cell, command),
                None => {
                    tokio::time::sleep_until(retry_at).await;
                    return;
                }
            }
        }
    }
}

fn reply_finalization_retries(
    cell: &ChildCell,
    replies: &mut Vec<oneshot::Sender<Result<(), SubagentError>>>,
    result: Result<(), Arc<crate::history::HistoryError>>,
) {
    for reply in replies.drain(..) {
        let response = match result.as_ref() {
            Ok(()) => Ok(()),
            Err(source) => Err(SubagentError::Persistence(Arc::clone(source))),
        };
        if reply.send(response).is_err() {
            tracing::debug!(child = %cell.id, "retry caller ended before receiving its result");
        }
    }
}

fn retire_failed_child_owner(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &Arc<ChildCell>,
    mut command_rx: mpsc::Receiver<ChildCommand>,
    source: Arc<crate::history::HistoryError>,
    retry_replies: &mut Vec<oneshot::Sender<Result<(), SubagentError>>>,
    event_forwarder: Option<JoinHandle<()>>,
) {
    command_rx.close();
    let cancel_replies = if let Some(inner) = weak_supervisor.upgrade() {
        let mut state = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        cell.view_tx.send_modify(|view| {
            view.cleanup = Some(ChildCleanupOutcome::FinalizationFailed(Arc::clone(&source)));
            view.owner_retired = true;
        });
        let cancel_replies = cell
            .cancel_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect::<Vec<_>>();
        track_retained_relay(&inner, &mut state, cell);
        state.children.remove(&cell.id);
        state.retained_owners.remove(&cell.id);
        state.occurrences.retain(|_, id| id != &cell.id);
        if let Some(operation) = cell.owner_operation {
            let release = state.operations.get_mut(&operation).is_some_and(|entry| {
                entry.children.remove(&cell.id);
                entry.finish_requested && entry.closed && entry.children.is_empty()
            });
            if release {
                state.operations.remove(&operation);
            }
        }
        signal_lifecycle_change(&inner);
        cancel_replies
    } else {
        cell.view_tx.send_modify(|view| {
            view.cleanup = Some(ChildCleanupOutcome::FinalizationFailed(Arc::clone(&source)));
            view.owner_retired = true;
        });
        cell.cancel_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect::<Vec<_>>()
    };

    for reply in cancel_replies {
        if reply
            .send(Err(SubagentError::Persistence(Arc::clone(&source))))
            .is_err()
        {
            tracing::debug!(child = %cell.id, "cancel caller ended before failed retirement");
        }
    }
    reply_finalization_retries(cell, retry_replies, Err(Arc::clone(&source)));
    let command_cell = Arc::clone(cell);
    tokio::spawn(async move {
        drain_retired_commands(command_cell, command_rx, source).await;
    });
    let cell = Arc::clone(cell);
    tokio::spawn(async move {
        cleanup_failed_child_forwarding(cell, event_forwarder).await;
    });
}

async fn drain_retired_commands(
    cell: Arc<ChildCell>,
    mut command_rx: mpsc::Receiver<ChildCommand>,
    source: Arc<crate::history::HistoryError>,
) {
    command_rx.close();
    let deadline = Instant::now() + super::SUBAGENT_DRAIN_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, command_rx.recv()).await {
            Ok(Some(command)) => reject_retired_command(&cell, command, &source),
            Ok(None) => return,
            Err(_) => {
                tracing::warn!(child = %cell.id, "retired child command senders did not drain before their bound");
                return;
            }
        }
    }
}

fn reject_retired_command(
    cell: &ChildCell,
    command: ChildCommand,
    source: &Arc<crate::history::HistoryError>,
) {
    match command {
        ChildCommand::RetryFinalization { reply } => {
            if reply
                .send(Err(SubagentError::Persistence(Arc::clone(source))))
                .is_err()
            {
                tracing::debug!(child = %cell.id, "retry caller ended before failed retirement");
            }
        }
        ChildCommand::Send { .. }
        | ChildCommand::ResolveApproval { .. }
        | ChildCommand::WithdrawApproval { .. } => reject_finalization_command(cell, command),
    }
}

async fn cleanup_failed_child_forwarding(
    cell: Arc<ChildCell>,
    event_forwarder: Option<JoinHandle<()>>,
) {
    let deadline = Instant::now() + super::SUBAGENT_DRAIN_TIMEOUT;
    if let Some(mut forwarder) = event_forwarder {
        match tokio::time::timeout_at(deadline, &mut forwarder).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(child = %cell.id, %error, "failed child event forwarder panicked");
            }
            Err(_) => {
                forwarder.abort();
                if let Err(error) = forwarder.await
                    && !error.is_cancelled()
                {
                    tracing::warn!(child = %cell.id, %error, "failed child event forwarder did not stop");
                }
            }
        }
    }
    let mut request_ids = {
        let mut pending = cell
            .pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request_ids = pending.keys().cloned().collect::<Vec<_>>();
        pending.clear();
        request_ids
    };
    request_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    for request_id in request_ids {
        let publish = cell.events.publish_critical(wrap_event(
            &cell.id,
            cell.view_tx.borrow().snapshot.ordinal,
            SubagentEvent::ApprovalWithdrawn {
                request_id: request_id.as_str().to_string(),
            },
        ));
        if tokio::time::timeout_at(deadline, publish).await.is_err() {
            tracing::warn!(child = %cell.id, "approval withdrawal relay stayed blocked after failed retirement");
            break;
        }
    }
    cell.events.close();
    if tokio::time::timeout_at(deadline, cell.events.drain())
        .await
        .is_err()
    {
        tracing::warn!(child = %cell.id, "failed child event relay did not drain before its bound");
    }
}

async fn finalize_record(
    context: FinalizationRecordContext<'_>,
) -> Result<(TerminalStatus, SubagentCompletion), crate::history::HistoryError> {
    let FinalizationRecordContext {
        history,
        cell,
        ledger,
        write_capability,
        proposal,
        usage,
        intent,
        cleanup,
    } = context;
    let state = history.get_state(&cell.child_session_id).await?;
    let mut unresolved = unresolved_tool_calls(&state);
    let (mut status, interruption) = terminal_disposition(proposal, intent, cleanup);
    if status == TerminalStatus::Completed && !unresolved.is_empty() {
        status = TerminalStatus::Failed;
    }
    let partial_text = match proposal {
        Some(proposal) => proposal.assistant_text.clone(),
        None => {
            let record = history
                .get_subagent(&cell.occurrence.parent_session_id, &cell.id)
                .await?
                .ok_or_else(|| crate::history::HistoryError::InvalidSubagentRecord {
                    subagent_id: cell.id.as_str().to_string(),
                    detail: "cannot recover the history boundary of an unregistered run"
                        .to_string(),
                })?;
            partial_assistant_text(
                history,
                &cell.child_session_id,
                record.history_start_message_id,
            )
            .await?
        }
    };
    let writer = WriterId::Subagent(cell.id.clone());
    let changed_files = ledger
        .map(|ledger| changed_files_for_writer(ledger, &writer, write_capability))
        .unwrap_or(ChangedFiles {
            untracked_writes_possible: write_capability == WriteCapability::Untracked,
            ..ChangedFiles::default()
        });
    let mut outcome = report_outcome(status, partial_text, changed_files);

    let cause = if status == TerminalStatus::Failed && interruption.is_none() {
        Some(InterruptionCause::AgentFault)
    } else {
        interruption
    };
    if let Some(cause) = cause {
        unresolved = history
            .finalize_interruption(&cell.child_session_id, &unresolved, cause)
            .await?;
    } else if unresolved.is_empty() {
        history
            .update_state(&cell.child_session_id, AgentState::Idle)
            .await?;
    }
    for call_id in unresolved {
        outcome
            .unresolved
            .push(format!("Tool call {} did not complete.", call_id.as_str()));
    }
    outcome =
        outcome.bounded().map_err(
            |error| crate::history::HistoryError::InvalidSubagentRecord {
                subagent_id: cell.id.as_str().to_string(),
                detail: format!("could not encode bounded terminal outcome: {error}"),
            },
        )?;
    let value = serde_json::to_value(&outcome).map_err(|error| {
        crate::history::HistoryError::InvalidSubagentRecord {
            subagent_id: cell.id.as_str().to_string(),
            detail: format!("could not encode terminal outcome: {error}"),
        }
    })?;
    let now = SystemTime::now();
    let write = history
        .finish_subagent(
            &cell.occurrence.parent_session_id,
            &cell.id,
            SubagentTerminalUpdate {
                status,
                outcome: value,
                input_tokens: Some(usage.reported_input_tokens),
                output_tokens: Some(usage.reported_output_tokens),
                ended_at: now,
                retired_at: now,
            },
        )
        .await?;
    match write {
        SubagentTerminalWrite::Applied | SubagentTerminalWrite::AlreadyApplied => {
            let metrics = completion_metrics(
                Some(usage.reported_input_tokens),
                Some(usage.reported_output_tokens),
                cell.view_tx.borrow().started_at,
                Some(now),
            );
            Ok((status, SubagentCompletion { outcome, metrics }))
        }
        SubagentTerminalWrite::AlreadyTerminal(record) => {
            let SubagentRecordStatus::Terminal(status) = record.status else {
                return Err(crate::history::HistoryError::InvalidSubagentRecord {
                    subagent_id: cell.id.as_str().to_string(),
                    detail: "terminal write returned a nonterminal row".to_string(),
                });
            };
            let completion = completion_from_record(&record).map_err(|_| {
                crate::history::HistoryError::InvalidSubagentRecord {
                    subagent_id: cell.id.as_str().to_string(),
                    detail: "durable terminal outcome could not be decoded".to_string(),
                }
            })?;
            Ok((status, completion))
        }
        SubagentTerminalWrite::NotFound => {
            Err(crate::history::HistoryError::InvalidSubagentRecord {
                subagent_id: cell.id.as_str().to_string(),
                detail: "subagent row disappeared before terminal write".to_string(),
            })
        }
    }
}

fn terminal_disposition(
    proposal: Option<&ChildTerminalProposal>,
    intent: FinalizationIntent,
    cleanup: Option<&ChildCleanupOutcome>,
) -> (TerminalStatus, Option<InterruptionCause>) {
    if intent.forced_kill
        || matches!(cleanup, Some(ChildCleanupOutcome::Aborted)) && !intent.cancelled
    {
        return (TerminalStatus::Killed, Some(InterruptionCause::Killed));
    }
    if intent.cancelled {
        if intent.forced_kill {
            return (TerminalStatus::Killed, Some(InterruptionCause::Killed));
        }
        return (
            TerminalStatus::Cancelled,
            Some(InterruptionCause::UserCancellation),
        );
    }
    if matches!(cleanup, Some(ChildCleanupOutcome::Panicked(_))) {
        return (TerminalStatus::Failed, Some(InterruptionCause::AgentFault));
    }
    match proposal.map(|proposal| &proposal.cause) {
        Some(ChildTerminalCause::Completed) => (TerminalStatus::Completed, None),
        Some(ChildTerminalCause::Cancelled) => (
            TerminalStatus::Cancelled,
            Some(InterruptionCause::UserCancellation),
        ),
        Some(ChildTerminalCause::BudgetExhausted(kind)) => (
            TerminalStatus::BudgetExhausted,
            Some(InterruptionCause::BudgetExhausted(*kind)),
        ),
        Some(ChildTerminalCause::Failed(_)) | None => {
            (TerminalStatus::Failed, Some(InterruptionCause::AgentFault))
        }
    }
}

async fn partial_assistant_text(
    history: &History,
    session_id: &str,
    history_start_message_id: MessageId,
) -> Result<String, crate::history::HistoryError> {
    let entries = history.load_identified_entries(session_id).await?;
    let mut text = String::new();
    for identified in entries {
        if identified.id.as_i64() > history_start_message_id.as_i64()
            && let HistoryEntry::Message(message) = identified.entry
            && message.role == Role::Assistant
            && !message.content.is_empty()
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&message.content);
        }
    }
    Ok(text)
}

fn report_outcome(
    status: TerminalStatus,
    text: String,
    changed_files: ChangedFiles,
) -> SubagentOutcome {
    let mut summary = String::new();
    let mut verification = Vec::new();
    let mut unresolved = Vec::new();
    let mut section = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let heading = trimmed
            .trim_start_matches('#')
            .trim()
            .trim_end_matches(':')
            .to_ascii_lowercase();
        match heading.as_str() {
            "summary" => section = Some("summary"),
            "verification" => section = Some("verification"),
            "unresolved" | "remaining work" => section = Some("unresolved"),
            _ => match section {
                Some("summary") => append_report_line(&mut summary, trimmed),
                Some("verification") if !trimmed.is_empty() => {
                    verification.push(trimmed.trim_start_matches(['-', '*', ' ']).to_string())
                }
                Some("unresolved") if !trimmed.is_empty() => {
                    unresolved.push(trimmed.trim_start_matches(['-', '*', ' ']).to_string())
                }
                None => append_report_line(&mut summary, trimmed),
                _ => {}
            },
        }
    }
    if summary.trim().is_empty() {
        summary = match status {
            TerminalStatus::Completed => {
                "The child completed without an explicit summary.".to_string()
            }
            TerminalStatus::Cancelled => {
                "The child was cancelled before completing its report.".to_string()
            }
            TerminalStatus::Killed => {
                "The child was stopped before completing its report.".to_string()
            }
            TerminalStatus::Failed => "The child failed before completing its report.".to_string(),
            TerminalStatus::BudgetExhausted => {
                "The child exhausted its budget before completing its report.".to_string()
            }
        };
    }
    if matches!(
        status,
        TerminalStatus::Cancelled | TerminalStatus::Killed | TerminalStatus::Failed
    ) {
        unresolved.push("The child did not complete all requested work.".to_string());
    }
    SubagentOutcome {
        status,
        summary,
        changed_files,
        verification,
        unresolved,
        truncation: Default::default(),
    }
}

fn append_report_line(target: &mut String, line: &str) {
    if line.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(line);
}

fn unresolved_tool_calls(state: &AgentState) -> Vec<ToolCallId> {
    let calls: Vec<_> = match state {
        AgentState::AwaitingApproval { calls, .. } => calls
            .iter()
            .map(|call: &ToolCall| call.id.clone())
            .collect(),
        AgentState::ExecutingTools { pending } => pending.iter().cloned().collect(),
        AgentState::Idle
        | AgentState::AwaitingLlm { .. }
        | AgentState::AwaitingChildren
        | AgentState::Faulted(_) => Vec::new(),
    };
    let mut seen = HashSet::new();
    calls
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

fn set_child_cleanup(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &ChildCell,
    outcome: ChildCleanupOutcome,
) {
    let supervisor = matches!(&outcome, ChildCleanupOutcome::FinalizationFailed(_))
        .then(|| weak_supervisor.upgrade())
        .flatten();
    if let Some(inner) = supervisor {
        let _state = inner.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
            poisoned.into_inner()
        });
        let mut entered_finalization_failure = false;
        cell.view_tx.send_modify(|view| {
            entered_finalization_failure =
                matches!(&outcome, ChildCleanupOutcome::FinalizationFailed(_))
                    && !matches!(
                        view.cleanup.as_ref(),
                        Some(ChildCleanupOutcome::FinalizationFailed(_))
                    );
            view.cleanup = Some(outcome.clone());
        });
        if entered_finalization_failure {
            signal_lifecycle_change(&inner);
        }
    } else {
        cell.view_tx
            .send_modify(|view| view.cleanup = Some(outcome.clone()));
    }
    let cleanup_event = CleanupEvent::from(&ChildCleanup {
        id: cell.id.clone(),
        outcome,
    });
    publish_event(
        &cell.events,
        &cell.id,
        cell.view_tx.borrow().snapshot.ordinal,
        SubagentEvent::Cleanup(vec![cleanup_event]),
    );
}

fn reject_finalization_command(cell: &ChildCell, command: ChildCommand) {
    match command {
        ChildCommand::Send {
            request_id: _,
            text: _,
            reply,
        } => {
            if reply
                .send(Err(SubagentError::SubagentStopping(cell.id.clone())))
                .is_err()
            {
                tracing::debug!(child = %cell.id, "stopping caller ended before receiving its result");
            }
        }
        ChildCommand::ResolveApproval { reply, .. }
        | ChildCommand::WithdrawApproval { reply, .. } => {
            if reply
                .send(Ok(ApprovalRouteOutcome::AlreadyResolved))
                .is_err()
            {
                tracing::debug!(child = %cell.id, "stale approval caller ended before receiving its result");
            }
        }
        ChildCommand::RetryFinalization { reply } => {
            if reply
                .send(Err(SubagentError::SubagentStopping(cell.id.clone())))
                .is_err()
            {
                tracing::debug!(child = %cell.id, "retry caller ended before receiving its result");
            }
        }
    }
}

fn complete_child_owner(
    weak_supervisor: &Weak<SupervisorInner>,
    cell: &ChildCell,
    status: TerminalStatus,
    intent: FinalizationIntent,
) {
    let cancel_outcome = if intent.forced_kill || status == TerminalStatus::Killed {
        CancelOutcome::Killed
    } else if intent.cancelled || status == TerminalStatus::Cancelled {
        CancelOutcome::Cancelled
    } else {
        CancelOutcome::AlreadyFinished
    };
    let Some(inner) = weak_supervisor.upgrade() else {
        for reply in cell
            .cancel_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            if reply.send(Ok(cancel_outcome)).is_err() {
                tracing::debug!(child = %cell.id, "cancel caller ended before receiving its result");
            }
        }
        return;
    };
    let mut state = inner.state.lock().unwrap_or_else(|poisoned| {
        tracing::error!("subagent lifecycle lock poisoned; recovering its contents");
        poisoned.into_inner()
    });
    let replies = cell
        .cancel_replies
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
        .collect::<Vec<_>>();
    track_retained_relay(&inner, &mut state, cell);
    state.children.remove(&cell.id);
    state.retained_owners.remove(&cell.id);
    state.occurrences.retain(|_, id| id != &cell.id);
    if let Some(operation) = cell.owner_operation {
        let release = state.operations.get_mut(&operation).is_some_and(|entry| {
            entry.children.remove(&cell.id);
            entry.finish_requested && entry.closed && entry.children.is_empty()
        });
        if release {
            state.operations.remove(&operation);
        }
    }
    signal_lifecycle_change(&inner);
    drop(state);
    for reply in replies {
        if reply.send(Ok(cancel_outcome)).is_err() {
            tracing::debug!(child = %cell.id, "cancel caller ended before receiving its result");
        }
    }
}

fn accepted_from_record(record: &SubagentRecord) -> Result<SpawnAccepted, SubagentError> {
    match record.status {
        SubagentRecordStatus::Terminal(_) => Ok(SpawnAccepted {
            id: record.id.clone(),
            ordinal: record.ordinal,
            completion: Some(completion_from_record(record)?),
        }),
        SubagentRecordStatus::Running
        | SubagentRecordStatus::Cancelling
        | SubagentRecordStatus::FinalizationFailed => {
            Err(SubagentError::SubagentInProgress(record.id.clone()))
        }
    }
}

fn completion_from_record(record: &SubagentRecord) -> Result<SubagentCompletion, SubagentError> {
    Ok(SubagentCompletion {
        outcome: outcome_from_record(record)?,
        metrics: completion_metrics(
            record.input_tokens,
            record.output_tokens,
            Some(record.started_at),
            record.ended_at,
        ),
    })
}

fn completion_metrics(
    reported_input_tokens: Option<u64>,
    reported_output_tokens: Option<u64>,
    started_at: Option<SystemTime>,
    ended_at: Option<SystemTime>,
) -> Option<SubagentCompletionMetrics> {
    let (
        Some(reported_input_tokens),
        Some(reported_output_tokens),
        Some(started_at),
        Some(ended_at),
    ) = (
        reported_input_tokens,
        reported_output_tokens,
        started_at,
        ended_at,
    )
    else {
        return None;
    };
    let started_ms = started_at
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let ended_ms = ended_at
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let elapsed_ms = u64::try_from(ended_ms.checked_sub(started_ms)?).ok()?;
    Some(SubagentCompletionMetrics {
        reported_input_tokens,
        reported_output_tokens,
        elapsed_ms,
    })
}

fn usage_from_record(record: &SubagentRecord) -> BudgetUsage {
    BudgetUsage {
        reported_input_tokens: record.input_tokens.unwrap_or_default(),
        reported_output_tokens: record.output_tokens.unwrap_or_default(),
        ..BudgetUsage::default()
    }
}

#[derive(Clone)]
struct OperationEntrySnapshot {
    closed: bool,
    activity: OperationActivityHandle,
}

#[async_trait]
impl super::super::child::SubagentRuntimeBridge for SubagentSupervisor {
    fn cleanup(&self) -> Arc<dyn SubagentCleanup> {
        SubagentSupervisor::cleanup(self)
    }

    fn bind_root_session(&self, session_id: &str) -> Result<(), ChildRunnerError> {
        let mut state = self.lock();
        match state.root_session_id.as_deref() {
            Some(bound) if bound != session_id => {
                return Err(ChildRunnerError::RuntimeFailure(
                    "root session binding cannot be changed".to_string(),
                ));
            }
            Some(_) => return Ok(()),
            None => state.root_session_id = Some(session_id.to_string()),
        }
        self.inner.activity.bind_root_session(session_id);
        Ok(())
    }

    fn finish_operation(&self, operation: OperationId) {
        let mut state = self.lock();
        let remove = match state.operations.get_mut(&operation) {
            Some(entry) => {
                entry.finish_requested = true;
                entry.closed && entry.children.is_empty()
            }
            None => {
                tracing::debug!(%operation, "root operation was already released");
                false
            }
        };
        if remove {
            state.operations.remove(&operation);
        }
        signal_lifecycle_change(&self.inner);
    }

    fn subscribe_operation_children(
        &self,
        operation: OperationId,
    ) -> Result<OperationChildrenSubscription, ChildRunnerError> {
        let state = self.lock();
        let changed = self.inner.changed_tx.subscribe();
        let snapshot = self.operation_children_snapshot_locked(&state, operation)?;
        Ok(OperationChildrenSubscription { snapshot, changed })
    }

    fn operation_children(
        &self,
        operation: OperationId,
    ) -> Result<OperationChildrenSnapshot, ChildRunnerError> {
        let state = self.lock();
        self.operation_children_snapshot_locked(&state, operation)
    }

    fn open_operation(
        &self,
        operation: OperationId,
        ceiling: Option<SharedTokenCeiling>,
        wake_tx: mpsc::Sender<AgentInput>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<OperationActivityHandle, ChildRunnerError> {
        let mut state = self.lock();
        if state.root_session_id.is_none() {
            return Err(ChildRunnerError::RootSessionUnbound);
        }
        if state.globally_closed || state.operations.contains_key(&operation) {
            return Err(ChildRunnerError::RuntimeFailure(
                "root operation cannot be opened".to_string(),
            ));
        }
        let activity = self
            .inner
            .activity
            .open_operation(operation, ceiling.clone(), wake_tx);
        state.operations.insert(
            operation,
            OperationEntry {
                closed: false,
                finish_requested: false,
                children: HashSet::new(),
                activity: activity.clone(),
                ceiling,
                events: event_tx,
            },
        );
        signal_lifecycle_change(&self.inner);
        Ok(activity)
    }
}

#[async_trait]
impl SubagentHost for SubagentSupervisor {
    async fn spawn(&self, request: SpawnRequest) -> Result<SpawnAccepted, SubagentError> {
        self.spawn_child(request).await
    }

    async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError> {
        self.status(scope).await
    }

    async fn send(&self, id: &SubagentId, text: String) -> Result<MessageRoute, SubagentError> {
        self.send_message(id, text).await
    }

    async fn collect(&self, request: ResultRequest) -> Result<ResultSet, SubagentError> {
        self.collect_results(request).await
    }

    async fn cancel(
        &self,
        ids: &[SubagentId],
    ) -> Result<Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>, SubagentError> {
        if ids.is_empty() || ids.len() > MAX_CANCEL_IDS {
            return Err(SubagentError::InvalidCancelIdCount {
                requested: ids.len(),
                max: MAX_CANCEL_IDS,
            });
        }
        Ok(self.cancel_ids(ids).await)
    }

    fn roster(&self) -> Vec<SubagentChoice> {
        self.inner.factory.choices()
    }
}

#[async_trait]
impl SubagentCleanup for SubagentSupervisor {
    async fn close_and_cancel(&self, operation: OperationId) -> CleanupReport {
        self.close_operation(operation).await
    }
}

impl SubagentSupervisor {
    async fn spawn_child(&self, request: SpawnRequest) -> Result<SpawnAccepted, SubagentError> {
        let operation = request
            .operation_id
            .ok_or(SubagentError::MissingOperation)?;
        let session = self.bound_session().map_err(|_| SubagentError::HostGone)?;
        if request.occurrence.parent_session_id != session {
            return Err(SubagentError::MissingOccurrence);
        }
        let occurrence_key = OccurrenceKey::from(&request.occurrence);
        let (live, persisted) = {
            let state = self.lock();
            if state.globally_closed {
                return Err(SubagentError::OperationClosed { operation });
            }
            let Some(op) = state.operations.get(&operation) else {
                return Err(SubagentError::OperationClosed { operation });
            };
            if op.closed {
                return Err(SubagentError::OperationClosed { operation });
            }
            if let Some(existing_id) = state.occurrences.get(&occurrence_key) {
                if let Some(existing) = state.children.get(existing_id) {
                    (Some(Arc::clone(existing)), None)
                } else {
                    (None, Some(existing_id.clone()))
                }
            } else {
                (None, None)
            }
        };
        if let Some(cell) = live {
            return await_registration(&cell).await;
        }
        if let Some(id) = persisted {
            let record = self
                .inner
                .history
                .get_subagent(&session, &id)
                .await
                .map_err(persistence_error)?
                .ok_or(SubagentError::InvalidHostResponse)?;
            return accepted_from_record(&record);
        }

        if let Some(record) = self
            .inner
            .history
            .get_subagent_by_occurrence(&request.occurrence)
            .await
            .map_err(persistence_error)?
        {
            return accepted_from_record(&record);
        }

        let (agent_name, child_session_id, continuation_of, inherited_title) = match &request.target
        {
            SpawnTarget::Agent(agent) => (agent.clone(), None, None, None),
            SpawnTarget::Continue(source_id) => {
                let mut source = self
                    .inner
                    .history
                    .get_subagent(&session, source_id)
                    .await
                    .map_err(persistence_error)?
                    .ok_or_else(|| SubagentError::ContinuationUnavailable(source_id.clone()))?;
                if source.status == SubagentRecordStatus::FinalizationFailed
                    && self.child(&source.id).is_none()
                {
                    source = self
                        .inner
                        .history
                        .reconcile_unowned_subagent(&session, source_id, &self.inner.runtime_key)
                        .await
                        .map_err(persistence_error)?
                        .ok_or_else(|| SubagentError::ContinuationUnavailable(source_id.clone()))?;
                    if source.status == SubagentRecordStatus::FinalizationFailed {
                        return Err(SubagentError::ContinuationInProgress(source.id.clone()));
                    }
                }
                if !matches!(source.status, SubagentRecordStatus::Terminal(_)) {
                    return Err(SubagentError::ContinuationNotFinished(source_id.clone()));
                }
                (
                    source.agent.clone(),
                    Some(source.child_session_id.clone()),
                    Some(source.id.clone()),
                    Some(source.title.clone()),
                )
            }
        };

        let cell = {
            let mut state = self.lock();
            if state.globally_closed {
                return Err(SubagentError::OperationClosed { operation });
            }
            let Some(op) = state.operations.get(&operation) else {
                return Err(SubagentError::OperationClosed { operation });
            };
            if op.closed {
                return Err(SubagentError::OperationClosed { operation });
            }
            if let Some(existing_id) = state.occurrences.get(&occurrence_key) {
                if let Some(existing) = state.children.get(existing_id) {
                    Arc::clone(existing)
                } else {
                    return Err(SubagentError::SubagentInProgress(existing_id.clone()));
                }
            } else {
                if state.children.len() >= MAX_CONCURRENT_CHILDREN {
                    return Err(SubagentError::ConcurrencyLimit {
                        live: state.children.len(),
                        max: MAX_CONCURRENT_CHILDREN,
                    });
                }

                let id = SubagentId::generate().map_err(|error| {
                    spawn_error(ChildRunnerError::RuntimeFailure(error.to_string()))
                })?;
                let actor_operation = OperationId::generate()
                    .map_err(|error| spawn_error(ChildRunnerError::OperationId(error)))?;
                let owner_operation = Some(operation);
                let resolved = self
                    .inner
                    .factory
                    .resolve(&agent_name)
                    .map_err(spawn_error)?;
                let title = request
                    .title
                    .clone()
                    .filter(|title| !title.trim().is_empty())
                    .or(inherited_title)
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| agent_name.clone());
                let (event_tx, operation_ceiling) = {
                    let op = state
                        .operations
                        .get(&operation)
                        .ok_or(SubagentError::OperationClosed { operation })?;
                    (op.events.clone(), op.ceiling.clone())
                };
                let initial = SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 0,
                    agent: resolved.spec().name().to_string(),
                    title: title.clone(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                };
                let (view_tx, _) = watch::channel(ChildView {
                    snapshot: initial,
                    completion: None,
                    started_at: None,
                    owner_retired: false,
                    cleanup: None,
                });
                let (registration_tx, _) = watch::channel(RegistrationState::Starting);
                let (intent_tx, _) = watch::channel(None);
                let (commands, command_rx) = mpsc::channel(16);
                let events = EventRelay::new(event_tx);
                let cell = Arc::new(ChildCell {
                    id: id.clone(),
                    occurrence: request.occurrence.clone(),
                    child_session_id: child_session_id.unwrap_or_else(|| format!("subagent-{id}")),
                    continuation_of,
                    owner_operation,
                    actor_operation,
                    title,
                    view_tx,
                    commands,
                    registration_tx,
                    intent_tx,
                    cancel_replies: Mutex::new(Vec::new()),
                    mutations: Mutex::new(None),
                    control: Mutex::new(None),
                    pending_approvals: Mutex::new(HashMap::new()),
                    activity_sink: Mutex::new(None),
                    events,
                });
                state.occurrences.insert(occurrence_key, id.clone());
                state.children.insert(id.clone(), Arc::clone(&cell));
                if let Some(op) = owner_operation.and_then(|owner| state.operations.get_mut(&owner))
                {
                    op.children.insert(id.clone());
                }
                let weak_supervisor = Arc::downgrade(&self.inner);
                let weak_cell = Arc::downgrade(&cell);
                let request = request.clone();
                let owner_task = tokio::spawn(async move {
                    run_registration_owner(
                        weak_supervisor,
                        weak_cell,
                        request,
                        resolved,
                        operation_ceiling,
                        command_rx,
                    )
                    .await;
                });
                state.retained_owners.insert(id, owner_task);
                signal_lifecycle_change(&self.inner);
                cell
            }
        };
        await_registration(&cell).await
    }

    async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError> {
        let session = self.bound_session().map_err(|_| SubagentError::HostGone)?;
        match scope {
            StatusScope::Ids { ids } => {
                if ids.is_empty() || ids.len() > MAX_RESULT_IDS {
                    return Err(SubagentError::InvalidStatusIdCount {
                        requested: ids.len(),
                        max: MAX_RESULT_IDS,
                    });
                }
                let ids = deduplicate_ids(ids);
                let mut set = StatusSet {
                    ordered_ids: ids.clone(),
                    subagents: Vec::new(),
                    failed: Vec::new(),
                    failed_rows: Vec::new(),
                    next_cursor: None,
                };
                for id in ids {
                    match self.inner.history.get_subagent(&session, &id).await {
                        Ok(Some(record)) => match self.snapshot_from_record(&record) {
                            Ok(snapshot) => set.subagents.push(snapshot),
                            Err(error) => set.failed.push((id, error)),
                        },
                        Ok(None) => set
                            .failed
                            .push((id.clone(), SubagentError::UnknownSubagent(id))),
                        Err(error) => set.failed.push((id, persistence_error(error))),
                    }
                }
                Ok(set)
            }
            StatusScope::Page { cursor, limit } => {
                let limit = limit.unwrap_or(MAX_STATUS_PAGE_SIZE as u8);
                if limit == 0 || usize::from(limit) > MAX_STATUS_PAGE_SIZE {
                    return Err(SubagentError::InvalidStatusPageLimit {
                        requested: usize::from(limit),
                        max: MAX_STATUS_PAGE_SIZE,
                    });
                }
                let (after, high_water) = match cursor.as_deref() {
                    Some(cursor) => parse_cursor(&session, cursor)?,
                    None => (None, None),
                };
                let page = self
                    .inner
                    .history
                    .list_subagents_page(&session, after, high_water, limit)
                    .await
                    .map_err(persistence_error)?;
                let mut set = StatusSet {
                    ordered_ids: Vec::with_capacity(page.entries.len()),
                    subagents: Vec::new(),
                    failed: Vec::new(),
                    failed_rows: Vec::new(),
                    next_cursor: None,
                };
                let last_ordinal = page
                    .entries
                    .last()
                    .map(crate::history::SubagentPageEntry::ordinal);
                for entry in page.entries {
                    let ordinal = entry.ordinal();
                    let id = entry.id().cloned();
                    match entry.into_record() {
                        Ok(record) => {
                            let id = record.id.clone();
                            set.ordered_ids.push(id.clone());
                            match self.snapshot_from_record(&record) {
                                Ok(snapshot) => set.subagents.push(snapshot),
                                Err(error) => set.failed.push((id, error)),
                            }
                        }
                        Err(error) => match id {
                            Some(id) => {
                                set.ordered_ids.push(id.clone());
                                set.failed.push((id, persistence_error(error)));
                            }
                            None => set.failed_rows.push((ordinal, persistence_error(error))),
                        },
                    }
                }
                if page.has_more
                    && let Some(after) = last_ordinal
                {
                    set.next_cursor = Some(make_cursor(&session, after, page.high_water_ordinal));
                }
                Ok(set)
            }
        }
    }

    async fn result(&self, id: &SubagentId) -> Result<Option<SubagentOutcome>, SubagentError> {
        let session = self.bound_session().map_err(|_| SubagentError::HostGone)?;
        let Some(record) = self
            .inner
            .history
            .get_subagent(&session, id)
            .await
            .map_err(persistence_error)?
        else {
            return Ok(None);
        };
        match record.status {
            SubagentRecordStatus::Terminal(_) => outcome_from_record(&record).map(Some),
            SubagentRecordStatus::Running | SubagentRecordStatus::Cancelling => Ok(None),
            SubagentRecordStatus::FinalizationFailed => {
                if let Some(ChildCleanupOutcome::FinalizationFailed(error)) = self
                    .child(id)
                    .and_then(|cell| cell.view_tx.borrow().cleanup.clone())
                {
                    Err(SubagentError::Persistence(error))
                } else {
                    Err(unconfirmed_finalization_error(id))
                }
            }
        }
    }

    async fn restore_transcript(
        &self,
        id: &SubagentId,
    ) -> Result<Option<Vec<IdentifiedHistoryEntry>>, SubagentError> {
        let session = self.bound_session().map_err(|_| SubagentError::HostGone)?;
        let Some(record) = self
            .inner
            .history
            .get_subagent(&session, id)
            .await
            .map_err(persistence_error)?
        else {
            return Ok(None);
        };
        self.inner
            .history
            .load_identified_entries(&record.child_session_id)
            .await
            .map(Some)
            .map_err(persistence_error)
    }

    async fn send_message(
        &self,
        id: &SubagentId,
        text: String,
    ) -> Result<MessageRoute, SubagentError> {
        if text.trim().is_empty() {
            return Err(SubagentError::EmptyMessage);
        }
        if text.len() > crate::agent::MAX_PENDING_STEER_BYTES {
            return Err(SubagentError::MessageRejected {
                id: id.clone(),
                reason: MessageRejectionReason::PayloadTooLarge,
            });
        }
        let Some(existing) = self.child(id) else {
            return Err(self.retired_child_error(id).await);
        };
        let (cell, request_id) = {
            let mut state = self.lock();
            let cell = state.children.get(id).cloned().unwrap_or(existing);
            if cell.view_tx.borrow().completion.is_some() {
                return Err(SubagentError::SubagentFinished(id.clone()));
            }
            if cell.intent_tx.borrow().is_some() {
                return Err(SubagentError::SubagentStopping(id.clone()));
            }
            let request_id = state.next_message_id;
            state.next_message_id = state.next_message_id.checked_add(1).ok_or_else(|| {
                SubagentError::MessageRejected {
                    id: id.clone(),
                    reason: MessageRejectionReason::AdmissionClosed,
                }
            })?;
            let request_id = SteerId::from(format!("subagent-msg-{request_id}"));
            if state.pending_messages.contains_key(&request_id) {
                return Err(SubagentError::MessageRejected {
                    id: id.clone(),
                    reason: MessageRejectionReason::DuplicatePending,
                });
            }
            if state.pending_messages.len() >= MAX_CONCURRENT_CHILDREN * 8 {
                return Err(SubagentError::MessageRejected {
                    id: id.clone(),
                    reason: MessageRejectionReason::QueueFull,
                });
            }
            let reservation = cell
                .events
                .reserve_message(
                    id.clone(),
                    cell.view_tx.borrow().snapshot.ordinal,
                    request_id.clone(),
                    text.clone(),
                )
                .ok_or(SubagentError::MessageRejected {
                    id: id.clone(),
                    reason: MessageRejectionReason::QueueFull,
                })?;
            state.pending_order.push_back(request_id.clone());
            state
                .pending_messages
                .insert(request_id.clone(), PendingMessage { reservation });
            (Arc::clone(&cell), request_id)
        };
        let (reply, response) = oneshot::channel();
        if let Err(error) = cell.commands.try_send(ChildCommand::Send {
            request_id: request_id.clone(),
            text: text.clone(),
            reply,
        }) {
            let reason = match error {
                mpsc::error::TrySendError::Full(_) => MessageRejectionReason::QueueFull,
                mpsc::error::TrySendError::Closed(_) => MessageRejectionReason::AdmissionClosed,
            };
            self.publish_pending_rejection(&request_id, reason);
            return Err(SubagentError::MessageRejected {
                id: id.clone(),
                reason,
            });
        }
        match response.await {
            Ok(result) => result,
            Err(_) => Err(SubagentError::HostGone),
        }
    }

    fn publish_pending_rejection(&self, request_id: &SteerId, reason: MessageRejectionReason) {
        if let Some(pending) = self.take_pending_message(request_id) {
            let text = bounded_event_text(&pending.reservation.text);
            pending.reservation.publish(SubagentEvent::MessageRejected {
                request_id: request_id.as_str().to_string(),
                text,
                reason,
            });
        }
    }

    fn take_pending_message(&self, request_id: &SteerId) -> Option<PendingMessage> {
        let mut state = self.lock();
        let message = state.pending_messages.remove(request_id)?;
        state.pending_order.retain(|pending| pending != request_id);
        Some(message)
    }

    async fn collect_results(&self, request: ResultRequest) -> Result<ResultSet, SubagentError> {
        let session = self.bound_session().map_err(|_| SubagentError::HostGone)?;
        if request.occurrence.parent_session_id != session {
            return Err(SubagentError::MissingOccurrence);
        }
        let ResultRequest {
            occurrence,
            operation_id,
            scope,
            mode,
            timeout_secs,
        } = request;
        let (ids, page, mut waiter) = match scope {
            ResultScope::Ids { ids } => {
                if ids.is_empty() || ids.len() > MAX_RESULT_IDS {
                    return Err(SubagentError::InvalidResultIdCount {
                        requested: ids.len(),
                        max: MAX_RESULT_IDS,
                    });
                }
                let ids = deduplicate_ids(ids);
                let waiter = match mode {
                    ResultMode::Ready => None,
                    ResultMode::Any | ResultMode::All => {
                        let (_, activity) = self.active_operation(operation_id)?;
                        Some(subscribe_result_waiter(&activity, &occurrence, &ids)?)
                    }
                };
                (ids, None, waiter)
            }
            ResultScope::OperationPage { cursor, limit } => {
                let (operation, activity) = self.active_operation(operation_id)?;
                let page = self
                    .select_operation_page(&session, operation, cursor.as_deref(), limit)
                    .await?;
                let ids = page.ordered_ids.clone();
                let waiter = match mode {
                    ResultMode::Ready => None,
                    ResultMode::Any | ResultMode::All => {
                        Some(subscribe_result_waiter(&activity, &occurrence, &ids)?)
                    }
                };
                (ids, Some(page), waiter)
            }
        };
        let mut changed = self.inner.changed_tx.subscribe();
        let deadline =
            timeout_secs.map(|timeout| Instant::now() + Duration::from_secs(u64::from(timeout)));
        loop {
            if let Some(waiter) = waiter.as_mut() {
                waiter.set_waiting(false);
            }
            let set = ResultSet {
                page: page.clone(),
                ..self.read_result_set(&session, &ids).await
            };
            let done = match mode {
                ResultMode::Ready => true,
                ResultMode::Any => !set.finished.is_empty() || set.pending.is_empty(),
                ResultMode::All => set.pending.is_empty(),
            };
            if done {
                return Ok(set);
            }
            let Some(deadline) = deadline else {
                if let Some(waiter) = waiter.as_mut() {
                    waiter.set_waiting(true);
                }
                if changed.changed().await.is_err() {
                    return Err(SubagentError::HostGone);
                }
                continue;
            };
            if Instant::now() >= deadline {
                return Ok(ResultSet {
                    timed_out: true,
                    ..set
                });
            }
            if let Some(waiter) = waiter.as_mut() {
                waiter.set_waiting(true);
            }
            let changed_result = tokio::select! {
                result = changed.changed() => result.map(|_| false).map_err(|_| SubagentError::HostGone),
                _ = tokio::time::sleep_until(deadline) => Ok(true),
            };
            if let Some(waiter) = waiter.as_mut() {
                waiter.set_waiting(false);
            }
            match changed_result {
                Ok(true) => {
                    return Ok(ResultSet {
                        timed_out: true,
                        ..set
                    });
                }
                Ok(false) => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn active_operation(
        &self,
        operation: Option<OperationId>,
    ) -> Result<(OperationId, OperationActivityHandle), SubagentError> {
        let operation = operation.ok_or(SubagentError::MissingOperation)?;
        self.operation(operation)
            .filter(|entry| !entry.closed)
            .map(|entry| (operation, entry.activity))
            .ok_or(SubagentError::OperationClosed { operation })
    }

    /// Selects one page of `operation`'s durable rows for this runtime, in
    /// ordinal order. Rows with no canonical ID are reported by ordinal.
    async fn select_operation_page(
        &self,
        session: &str,
        operation: OperationId,
        cursor: Option<&str>,
        limit: Option<u8>,
    ) -> Result<ResultPage, SubagentError> {
        let limit = limit.unwrap_or(MAX_RESULT_PAGE_SIZE);
        if limit == 0 || limit > MAX_RESULT_PAGE_SIZE {
            return Err(SubagentError::InvalidResultPageLimit {
                requested: usize::from(limit),
                max: MAX_RESULT_IDS,
            });
        }
        let runtime_key = &self.inner.runtime_key;
        let fingerprint = result_scope_fingerprint(session, operation, runtime_key);
        let (after, high_water) = match cursor {
            Some(cursor) => {
                let (after, high_water) = parse_result_cursor(&fingerprint, cursor)?;
                (Some(after), Some(high_water))
            }
            None => (None, None),
        };
        let operation_text = operation.to_string();
        let page = self
            .inner
            .history
            .list_operation_subagents_page(
                SubagentOperationScope {
                    parent_session_id: session,
                    operation_id: &operation_text,
                    runtime_key,
                },
                after,
                high_water,
                limit,
            )
            .await
            .map_err(persistence_error)?;
        let last_ordinal = page
            .entries
            .last()
            .map(crate::history::SubagentPageEntry::ordinal);
        let mut ordered_ids = Vec::with_capacity(page.entries.len());
        let mut failed_rows = Vec::new();
        for entry in page.entries {
            let ordinal = entry.ordinal();
            let id = entry.id().cloned();
            match entry.into_record() {
                Ok(record) => ordered_ids.push(record.id),
                Err(error) => match id {
                    Some(id) => ordered_ids.push(id),
                    None => failed_rows.push((ordinal, persistence_error(error))),
                },
            }
        }
        let next_cursor = match (page.has_more, last_ordinal) {
            (true, Some(after)) => Some(make_result_cursor(
                &fingerprint,
                after,
                page.high_water_ordinal,
            )),
            (true, None) | (false, _) => None,
        };
        Ok(ResultPage {
            ordered_ids,
            failed_rows,
            next_cursor,
        })
    }

    async fn read_result_set(&self, session: &str, ids: &[SubagentId]) -> ResultSet {
        let mut set = ResultSet {
            finished: Vec::new(),
            pending: Vec::new(),
            failed: Vec::new(),
            timed_out: false,
            page: None,
        };
        for id in ids {
            match self.inner.history.get_subagent(session, id).await {
                Ok(Some(record)) => match record.status {
                    SubagentRecordStatus::Terminal(_) => match outcome_from_record(&record) {
                        Ok(outcome) => set.finished.push((id.clone(), outcome)),
                        Err(error) => set.failed.push((id.clone(), error)),
                    },
                    SubagentRecordStatus::Running | SubagentRecordStatus::Cancelling => {
                        set.pending.push(id.clone())
                    }
                    SubagentRecordStatus::FinalizationFailed => {
                        if let Some(ChildCleanupOutcome::FinalizationFailed(error)) = self
                            .child(id)
                            .and_then(|cell| cell.view_tx.borrow().cleanup.clone())
                        {
                            set.failed
                                .push((id.clone(), SubagentError::Persistence(error)));
                        } else {
                            set.failed
                                .push((id.clone(), unconfirmed_finalization_error(id)));
                        }
                    }
                },
                Ok(None) => set
                    .failed
                    .push((id.clone(), SubagentError::UnknownSubagent(id.clone()))),
                Err(error) => set.failed.push((id.clone(), persistence_error(error))),
            }
        }
        set
    }

    async fn cancel_ids(
        &self,
        ids: &[SubagentId],
    ) -> Vec<(SubagentId, Result<CancelOutcome, SubagentError>)> {
        let ids = deduplicate_ids(ids.to_vec());
        join_all(ids.into_iter().map(|id| async move {
            let result = self.cancel_one(&id).await;
            (id, result)
        }))
        .await
    }

    async fn cancel_one(&self, id: &SubagentId) -> Result<CancelOutcome, SubagentError> {
        let Some(cell) = self.child(id) else {
            return self.cancel_retired_child(id).await;
        };
        let waiting = {
            let state = self.lock();
            match state.children.get(id) {
                Some(registered) if Arc::ptr_eq(registered, &cell) => {
                    let view = cell.view_tx.borrow().clone();
                    if view.owner_retired {
                        if let Some(ChildCleanupOutcome::FinalizationFailed(error)) = view.cleanup {
                            return Err(SubagentError::Persistence(error));
                        }
                        return Err(unconfirmed_finalization_error(id));
                    }
                    if view.completion.is_some() {
                        return Ok(CancelOutcome::AlreadyFinished);
                    }
                    let (reply, response) = oneshot::channel();
                    let mut replies = cell
                        .cancel_replies
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    replies.push(reply);
                    if cell.intent_tx.borrow().is_none() {
                        if let Some(activity) = cell
                            .activity_sink
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                        {
                            activity.close_admission();
                            activity.transition(ChildActivityState::Cancelling);
                        }
                        cell.intent_tx.send_replace(Some(FinalizationIntent {
                            claimed_at: Instant::now(),
                            cancelled: true,
                            forced_kill: false,
                        }));
                    }
                    let deadline = match *cell.intent_tx.borrow() {
                        Some(intent) if intent.cancelled => intent.claimed_at + MAX_CANCEL_WAIT,
                        Some(intent) => intent.claimed_at + super::SUBAGENT_DRAIN_TIMEOUT,
                        None => Instant::now() + MAX_CANCEL_WAIT,
                    };
                    drop(replies);
                    Some((response, deadline))
                }
                _ => None,
            }
        };
        let Some((response, deadline)) = waiting else {
            return self.cancel_retired_child(id).await;
        };
        match tokio::time::timeout_at(deadline, response).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(SubagentError::HostGone),
            Err(_) => Err(SubagentError::CleanupIncomplete {
                reason: CleanupIncompleteReason::ProducerStopPending,
            }),
        }
    }

    async fn cancel_retired_child(&self, id: &SubagentId) -> Result<CancelOutcome, SubagentError> {
        match self.retired_child_error(id).await {
            SubagentError::SubagentFinished(_) => Ok(CancelOutcome::AlreadyFinished),
            SubagentError::SubagentInProgress(_) => Err(SubagentError::CleanupIncomplete {
                reason: CleanupIncompleteReason::FinalizationPending,
            }),
            error => Err(error),
        }
    }

    async fn route_approval(
        &self,
        id: &SubagentId,
        request_id: &ToolCallId,
        decisions: Vec<(ToolCallId, ApprovalDecision)>,
    ) -> Result<ApprovalRouteOutcome, SubagentError> {
        let Some(cell) = self.child(id) else {
            return self.retired_approval_outcome(id).await;
        };
        let expected = cell
            .pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(request_id)
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| ToolCallId::from(call.id.as_str()))
                    .collect::<HashSet<_>>()
            });
        let Some(expected) = expected else {
            return Ok(ApprovalRouteOutcome::AlreadyResolved);
        };
        let provided = decisions
            .iter()
            .map(|(call_id, _)| call_id.clone())
            .collect::<HashSet<_>>();
        if decisions.len() != provided.len() || provided != expected {
            return Err(SubagentError::InvalidHostResponse);
        }
        let (reply, response) = oneshot::channel();
        if cell
            .commands
            .send(ChildCommand::ResolveApproval {
                request_id: request_id.clone(),
                decisions,
                reply,
            })
            .await
            .is_err()
        {
            return self.retired_approval_outcome(id).await;
        }
        match response.await {
            Ok(result) => result,
            Err(_) => self.retired_approval_outcome(id).await,
        }
    }

    async fn withdraw_approval(
        &self,
        id: &SubagentId,
        request_id: &ToolCallId,
    ) -> Result<ApprovalRouteOutcome, SubagentError> {
        let Some(cell) = self.child(id) else {
            return self.retired_approval_outcome(id).await;
        };
        if !cell
            .pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(request_id)
        {
            return Ok(ApprovalRouteOutcome::AlreadyResolved);
        }
        let (reply, response) = oneshot::channel();
        if cell
            .commands
            .send(ChildCommand::WithdrawApproval {
                request_id: request_id.clone(),
                reply,
            })
            .await
            .is_err()
        {
            return self.retired_approval_outcome(id).await;
        }
        match response.await {
            Ok(result) => result,
            Err(_) => self.retired_approval_outcome(id).await,
        }
    }

    async fn close_operation(&self, operation: OperationId) -> CleanupReport {
        let children = {
            let mut state = self.lock();
            let Some(entry) = state.operations.get_mut(&operation) else {
                return CleanupReport::default();
            };
            let newly_closed = !entry.closed;
            entry.closed = true;
            let children = entry.children.iter().cloned().collect::<Vec<_>>();
            for id in &children {
                if let Some(cell) = state.children.get(id)
                    && cell.intent_tx.borrow().is_none()
                {
                    if let Some(activity) = cell
                        .activity_sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                    {
                        activity.close_admission();
                        activity.transition(ChildActivityState::Cancelling);
                    }
                    cell.intent_tx.send_replace(Some(FinalizationIntent {
                        claimed_at: Instant::now(),
                        cancelled: true,
                        forced_kill: false,
                    }));
                }
            }
            if newly_closed {
                signal_lifecycle_change(&self.inner);
            }
            children
        };
        let mut outcomes = Vec::with_capacity(children.len());
        for id in children {
            let Some(cell) = self.child(&id) else {
                outcomes.push(ChildCleanup {
                    id,
                    outcome: ChildCleanupOutcome::Finalized,
                });
                continue;
            };
            let deadline = cell
                .intent_tx
                .borrow()
                .map(|intent| intent.claimed_at + MAX_CANCEL_WAIT)
                .unwrap_or_else(|| Instant::now() + MAX_CANCEL_WAIT);
            let mut outcome = observe_child_until(&cell, deadline).await;
            let view = cell.view_tx.borrow().clone();
            if view.completion.is_some()
                && tokio::time::timeout_at(deadline, cell.events.drain())
                    .await
                    .is_err()
            {
                outcome =
                    ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::EventRelayPending);
            }
            outcomes.push(ChildCleanup { id, outcome });
        }
        let mut state = self.lock();
        let release = state.operations.get(&operation).is_some_and(|entry| {
            entry.closed && entry.finish_requested && entry.children.is_empty()
        });
        if release {
            state.operations.remove(&operation);
        }
        CleanupReport { children: outcomes }
    }

    async fn shutdown_all(&self, deadline: Duration) -> CleanupReport {
        let deadline_at = Instant::now() + deadline;
        let (children, retained_relays) = {
            let mut state = self.lock();
            let newly_closed =
                !state.globally_closed || state.operations.values().any(|entry| !entry.closed);
            state.globally_closed = true;
            for entry in state.operations.values_mut() {
                entry.closed = true;
            }
            if newly_closed {
                signal_lifecycle_change(&self.inner);
            }
            let children = state
                .children
                .iter()
                .map(|(id, cell)| (id.clone(), Arc::clone(cell)))
                .collect::<Vec<_>>();
            for (_, cell) in &children {
                if cell.intent_tx.borrow().is_none() {
                    if let Some(activity) = cell
                        .activity_sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                    {
                        activity.close_admission();
                        activity.transition(ChildActivityState::Cancelling);
                    }
                    cell.intent_tx.send_replace(Some(FinalizationIntent {
                        claimed_at: Instant::now(),
                        cancelled: true,
                        forced_kill: false,
                    }));
                }
            }
            let retained_relays = state
                .retained_relays
                .iter()
                .map(|(id, relay)| (id.clone(), relay.clone()))
                .collect::<Vec<_>>();
            (children, retained_relays)
        };
        let reported = children
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<HashSet<_>>();
        let mut observations =
            FuturesUnordered::<Pin<Box<dyn Future<Output = ChildCleanup> + Send>>>::new();
        for (id, cell) in children {
            observations.push(Box::pin(async move {
                let mut outcome = observe_child_until(&cell, deadline_at).await;
                let view = cell.view_tx.borrow().clone();
                if view.completion.is_some()
                    && tokio::time::timeout_at(deadline_at, cell.events.drain())
                        .await
                        .is_err()
                {
                    outcome =
                        ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::EventRelayPending);
                }
                ChildCleanup { id, outcome }
            }));
        }
        for (id, retained) in retained_relays {
            if reported.contains(&id) {
                continue;
            }
            observations.push(Box::pin(async move {
                let outcome = if tokio::time::timeout_at(deadline_at, retained.relay.drain())
                    .await
                    .is_ok()
                {
                    retained
                        .finalization_failure
                        .map(ChildCleanupOutcome::FinalizationFailed)
                        .unwrap_or(ChildCleanupOutcome::Finalized)
                } else {
                    ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::EventRelayPending)
                };
                ChildCleanup { id, outcome }
            }));
        }
        let mut children = Vec::with_capacity(observations.len());
        while let Some(child) = observations.next().await {
            children.push(child);
        }
        children.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
        CleanupReport { children }
    }

    async fn retired_child_error(&self, id: &SubagentId) -> SubagentError {
        let session = match self.bound_session() {
            Ok(session) => session,
            Err(_) => return SubagentError::HostGone,
        };
        match self.inner.history.get_subagent(&session, id).await {
            Ok(Some(record)) => match record.status {
                SubagentRecordStatus::Terminal(_) => SubagentError::SubagentFinished(id.clone()),
                SubagentRecordStatus::FinalizationFailed => unconfirmed_finalization_error(id),
                SubagentRecordStatus::Running | SubagentRecordStatus::Cancelling => {
                    SubagentError::SubagentInProgress(id.clone())
                }
            },
            Ok(None) => SubagentError::UnknownSubagent(id.clone()),
            Err(error) => persistence_error(error),
        }
    }

    async fn retired_approval_outcome(
        &self,
        id: &SubagentId,
    ) -> Result<ApprovalRouteOutcome, SubagentError> {
        match self.retired_child_error(id).await {
            SubagentError::SubagentFinished(_) => Ok(ApprovalRouteOutcome::AlreadyResolved),
            SubagentError::SubagentInProgress(_) => Err(SubagentError::CleanupIncomplete {
                reason: CleanupIncompleteReason::FinalizationPending,
            }),
            error => Err(error),
        }
    }

    async fn drain_retained(&self, deadline: Duration) -> SupervisorDrainReport {
        let deadline_at = Instant::now() + deadline;
        let targets = {
            let state = self.lock();
            let ids = state
                .children
                .keys()
                .chain(state.retained_owners.keys())
                .chain(state.retained_relays.keys())
                .cloned()
                .collect::<HashSet<_>>();
            let mut targets = ids
                .into_iter()
                .map(|id| {
                    (
                        id.clone(),
                        state.children.get(&id).cloned(),
                        state.retained_relays.get(&id).cloned(),
                    )
                })
                .collect::<Vec<_>>();
            targets.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
            targets
        };
        let mut observations = FuturesUnordered::<
            Pin<Box<dyn Future<Output = (ChildCleanup, Option<MutationDrain>)> + Send>>,
        >::new();
        for (id, cell, relay) in targets {
            if let Some(cell) = cell {
                observations.push(Box::pin(async move {
                    let mut view_rx = cell.view_tx.subscribe();
                    let mut retry_response = None;
                    let mut retry_attempted = false;
                    loop {
                        let view = view_rx.borrow_and_update().clone();
                        if view.completion.is_some() || view.owner_retired {
                            break;
                        }
                        if !retry_attempted
                            && matches!(
                                view.cleanup,
                                Some(ChildCleanupOutcome::FinalizationFailed(_))
                            )
                        {
                            retry_attempted = true;
                            let (retry, response) = oneshot::channel();
                            match cell
                                .commands
                                .try_send(ChildCommand::RetryFinalization { reply: retry })
                            {
                                Ok(()) => retry_response = Some(response),
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    tracing::debug!(%id, "retained subagent command queue is full during retry")
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    tracing::debug!(%id, "retained subagent owner has closed its command queue")
                                }
                            }
                        }
                        if Instant::now() >= deadline_at {
                            break;
                        }
                        if let Some(response) = retry_response.as_mut() {
                            let result = tokio::select! {
                                changed = view_rx.changed() => {
                                    if changed.is_err() {
                                        break;
                                    }
                                    None
                                }
                                result = response => Some(result),
                                _ = tokio::time::sleep_until(deadline_at) => break,
                            };
                            if let Some(result) = result {
                                match result {
                                    Ok(Ok(())) => {}
                                    Ok(Err(error)) => {
                                        tracing::warn!(%id, error = %error, "retained subagent retry failed");
                                    }
                                    Err(_) => {
                                        tracing::debug!(%id, "retained subagent owner ended during retry");
                                    }
                                }
                                retry_response = None;
                            }
                        } else {
                            match tokio::time::timeout_at(deadline_at, view_rx.changed()).await {
                                Ok(Ok(())) => {}
                                Ok(Err(_)) | Err(_) => break,
                            }
                        }
                    }
                    let mutation_drain = cell
                        .mutations
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                        .map(|mutations| {
                            if mutations.is_settled() {
                                MutationDrain::Settled
                            } else {
                                MutationDrain::StillRunning
                            }
                        });
                    let view = view_rx.borrow().clone();
                    let mut outcome = if view.completion.is_some() {
                        view.cleanup.unwrap_or(ChildCleanupOutcome::Finalized)
                    } else if let Some(outcome) = view.cleanup {
                        outcome
                    } else {
                        ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::FinalizationPending)
                    };
                    if view.completion.is_some()
                        && tokio::time::timeout_at(deadline_at, cell.events.drain())
                            .await
                            .is_err()
                    {
                        outcome = ChildCleanupOutcome::Incomplete(
                            CleanupIncompleteReason::EventRelayPending,
                        );
                    }
                    (ChildCleanup { id, outcome }, mutation_drain)
                }));
            } else if let Some(retained) = relay {
                observations.push(Box::pin(async move {
                    let outcome = if tokio::time::timeout_at(deadline_at, retained.relay.drain())
                        .await
                        .is_ok()
                    {
                        retained
                            .finalization_failure
                            .map(ChildCleanupOutcome::FinalizationFailed)
                            .unwrap_or(ChildCleanupOutcome::Finalized)
                    } else {
                        ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::EventRelayPending)
                    };
                    (ChildCleanup { id, outcome }, None)
                }));
            } else {
                observations.push(Box::pin(async move {
                    (
                        ChildCleanup {
                            id,
                            outcome: ChildCleanupOutcome::Finalized,
                        },
                        None,
                    )
                }));
            }
        }
        let mut report = SupervisorDrainReport::default();
        while let Some((child, mutation)) = observations.next().await {
            if let Some(mutation) = mutation {
                report.mutations.push((child.id.clone(), mutation));
            }
            report.children.push(child);
        }
        report
            .children
            .sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
        report
            .mutations
            .sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
        report
    }

    fn snapshot_from_record(
        &self,
        record: &SubagentRecord,
    ) -> Result<SubagentSnapshot, SubagentError> {
        if let Some(cell) = self.child(&record.id) {
            return Ok(cell.view_tx.borrow().snapshot.clone());
        }
        let status = match record.status {
            SubagentRecordStatus::Running => SubagentStatus::Working,
            SubagentRecordStatus::Cancelling => SubagentStatus::Cancelling,
            SubagentRecordStatus::FinalizationFailed => SubagentStatus::RecoveryPending,
            SubagentRecordStatus::Terminal(status) => SubagentStatus::Finished(status),
        };
        Ok(SubagentSnapshot {
            id: record.id.clone(),
            ordinal: record.ordinal,
            agent: record.agent.clone(),
            title: record.title.clone(),
            mode: record.mode,
            status,
        })
    }
}

fn spawn_error(error: ChildRunnerError) -> SubagentError {
    match error {
        ChildRunnerError::UnknownAgent { name, available } => {
            SubagentError::UnknownAgent { name, available }
        }
        error => SubagentError::Spawn(Arc::new(crate::runtime::RuntimeError::ChildRunner(
            error.into(),
        ))),
    }
}

async fn observe_child_until(cell: &ChildCell, deadline: Instant) -> ChildCleanupOutcome {
    let mut view = cell.view_tx.subscribe();
    loop {
        let current = view.borrow().clone();
        if current.owner_retired {
            return current.cleanup.unwrap_or(ChildCleanupOutcome::Incomplete(
                CleanupIncompleteReason::FinalizationPending,
            ));
        }
        if current.completion.is_some() {
            return current.cleanup.unwrap_or(ChildCleanupOutcome::Finalized);
        }
        if let Some(cleanup) = current.cleanup {
            return cleanup;
        }
        if Instant::now() >= deadline {
            return ChildCleanupOutcome::Incomplete(CleanupIncompleteReason::ProducerStopPending);
        }
        match tokio::time::timeout_at(deadline, view.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return ChildCleanupOutcome::Incomplete(
                    CleanupIncompleteReason::ProducerStopPending,
                );
            }
            Err(_) => {
                return ChildCleanupOutcome::Incomplete(
                    CleanupIncompleteReason::ProducerStopPending,
                );
            }
        }
    }
}

fn persistence_error(error: crate::history::HistoryError) -> SubagentError {
    match error {
        crate::history::HistoryError::SubagentContinuationUnavailable { subagent_id } => {
            match SubagentId::try_from(subagent_id) {
                Ok(id) => SubagentError::ContinuationUnavailable(id),
                Err(_) => SubagentError::InvalidHostResponse,
            }
        }
        crate::history::HistoryError::SubagentContinuationNotFinished { subagent_id } => {
            match SubagentId::try_from(subagent_id) {
                Ok(id) => SubagentError::ContinuationNotFinished(id),
                Err(_) => SubagentError::InvalidHostResponse,
            }
        }
        crate::history::HistoryError::SubagentContinuationInProgress { subagent_id } => {
            match SubagentId::try_from(subagent_id) {
                Ok(id) => SubagentError::ContinuationInProgress(id),
                Err(_) => SubagentError::InvalidHostResponse,
            }
        }
        error => SubagentError::Persistence(Arc::new(error)),
    }
}

fn unconfirmed_finalization_error(id: &SubagentId) -> SubagentError {
    persistence_error(
        crate::history::HistoryError::SubagentTerminalCommitUnconfirmed {
            subagent_id: id.as_str().to_string(),
        },
    )
}

fn outcome_from_record(record: &SubagentRecord) -> Result<SubagentOutcome, SubagentError> {
    let Some(value) = record.outcome.clone() else {
        return Err(SubagentError::InvalidHostResponse);
    };
    let outcome: SubagentOutcome =
        serde_json::from_value(value).map_err(|_| SubagentError::InvalidHostResponse)?;
    outcome
        .bounded()
        .map_err(|_| SubagentError::InvalidHostResponse)
}

fn deduplicate_ids(ids: Vec<SubagentId>) -> Vec<SubagentId> {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

fn root_fingerprint(session: &str) -> String {
    short_hex(&Sha256::digest(session.as_bytes()))
}

fn short_hex(digest: &[u8]) -> String {
    digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn subscribe_result_waiter(
    activity: &OperationActivityHandle,
    occurrence: &ToolCallOccurrence,
    ids: &[SubagentId],
) -> Result<WaiterActivityGuard, SubagentError> {
    activity
        .subscribe_waiter(occurrence, ids)
        .map_err(|_| SubagentError::MissingOccurrence)
}

/// Binds a result cursor to its root, operation, and runtime so it cannot be
/// replayed against another scope. Each part is length-prefixed so adjacent
/// parts cannot be shifted into one another.
fn result_scope_fingerprint(
    session: &str,
    operation: OperationId,
    runtime_key: &RuntimeKey,
) -> String {
    let operation = operation.to_string();
    let mut hash = Sha256::new();
    for part in [session, operation.as_str(), runtime_key.as_str()] {
        hash.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        hash.update(part.as_bytes());
    }
    short_hex(&hash.finalize())
}

fn make_result_cursor(fingerprint: &str, after: i64, high_water: i64) -> String {
    format!("sr1_{fingerprint}_{after}_{high_water}")
}

/// Returns the signed `(after, high_water)` position of a cursor made for
/// `fingerprint`. Only the canonical rendering of each number is accepted.
fn parse_result_cursor(fingerprint: &str, cursor: &str) -> Result<(i64, i64), SubagentError> {
    let canonical = |field: &str| {
        field
            .parse::<i64>()
            .ok()
            .filter(|value| value.to_string() == field)
    };
    let mut fields = cursor
        .strip_prefix("sr1_")
        .filter(|_| cursor.len() <= MAX_RESULT_CURSOR_BYTES && cursor.is_ascii())
        .ok_or(SubagentError::InvalidResultCursor)?
        .split('_');
    let (Some(scope), Some(after), Some(high_water), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(SubagentError::InvalidResultCursor);
    };
    match (canonical(after), canonical(high_water)) {
        (Some(after), Some(high_water)) if scope == fingerprint && after <= high_water => {
            Ok((after, high_water))
        }
        _ => Err(SubagentError::InvalidResultCursor),
    }
}

// `_` rather than `:` because the tool layer validates this cursor on the way
// out as well as in, and its byte set excludes `:` — a `:`-separated cursor
// failed the whole call instead of paging. It cannot be `-` either: signed
// ordinals carry their own minus sign, which is why `sa1` could not keep it.
fn make_cursor(session: &str, after: i64, high_water: i64) -> String {
    format!("sa2_{}_{after}_{high_water}", root_fingerprint(session))
}

fn parse_cursor(session: &str, cursor: &str) -> Result<(Option<i64>, Option<i64>), SubagentError> {
    if cursor.len() > MAX_STATUS_CURSOR_BYTES || !cursor.is_ascii() {
        return Err(SubagentError::InvalidStatusCursor);
    }
    // No `sa2:` branch: the tool layer rejects `:` before this is reached, so
    // no such cursor was ever returned to a caller and none can arrive.
    let (version, separator, body) = if let Some(body) = cursor.strip_prefix("sa2_") {
        ("sa2", '_', body)
    } else if let Some(body) = cursor.strip_prefix("sa1-") {
        ("sa1", '-', body)
    } else {
        return Err(SubagentError::InvalidStatusCursor);
    };
    let mut fields = body.split(separator);
    let fingerprint = fields.next();
    let parse_ordinal = |value: &str| {
        if version == "sa1" {
            value.parse::<u16>().ok().map(i64::from)
        } else {
            value.parse::<i64>().ok()
        }
    };
    let after = fields.next().and_then(parse_ordinal);
    let high_water = fields.next().and_then(parse_ordinal);
    if fingerprint != Some(root_fingerprint(session).as_str())
        || after.is_none()
        || high_water.is_none()
        || fields.next().is_some()
        || after
            .zip(high_water)
            .is_some_and(|(after, high_water)| after > high_water)
    {
        return Err(SubagentError::InvalidStatusCursor);
    }
    Ok((after, high_water))
}

#[cfg(test)]
mod status_cursor_tests {
    use super::*;

    #[test]
    fn signed_cursors_round_trip_and_legacy_u16_cursors_remain_valid() {
        let cursor = make_cursor("status-root", -7, i64::MAX);
        assert!(cursor.starts_with("sa2_"));
        assert!(!cursor.contains(':'));
        assert!(matches!(
            parse_cursor("status-root", &cursor),
            Ok((Some(-7), Some(i64::MAX)))
        ));

        let legacy = format!("sa1-{}-7-12", root_fingerprint("status-root"));
        assert!(matches!(
            parse_cursor("status-root", &legacy),
            Ok((Some(7), Some(12)))
        ));
        assert!(matches!(
            parse_cursor("other-root", &legacy),
            Err(SubagentError::InvalidStatusCursor)
        ));
        assert!(matches!(
            parse_cursor("status-root", &make_cursor("status-root", 13, 12)),
            Err(SubagentError::InvalidStatusCursor)
        ));
    }
}

#[cfg(test)]
mod result_cursor_tests {
    use super::*;

    use super::result_scope_fingerprint as fingerprint;

    #[test]
    fn result_cursors_round_trip_signed_positions_and_bind_every_scope_part() {
        let operation = OperationId::generate().expect("operation id available");
        let other_operation = OperationId::generate().expect("operation id available");
        let key = RuntimeKey::generate().expect("runtime key available");
        let other_key = RuntimeKey::generate().expect("runtime key available");
        let scope = fingerprint("root", operation, &key);
        let cursor = make_result_cursor(&scope, -7, i64::MAX);

        assert!(cursor.starts_with("sr1_"));
        assert_eq!(
            parse_result_cursor(&scope, &cursor).expect("same scope accepts"),
            (-7, i64::MAX)
        );
        for foreign in [
            fingerprint("other-root", operation, &key),
            fingerprint("root", other_operation, &key),
            fingerprint("root", operation, &other_key),
        ] {
            assert_ne!(foreign, scope);
            assert!(matches!(
                parse_result_cursor(&foreign, &cursor),
                Err(SubagentError::InvalidResultCursor)
            ));
        }
    }

    #[test]
    fn malformed_result_cursors_are_rejected() {
        let operation = OperationId::generate().expect("operation id available");
        let key = RuntimeKey::generate().expect("runtime key available");
        let scope = fingerprint("root", operation, &key);
        let status_cursor = make_cursor("root", 1, 2);
        let oversized = format!("sr1_{scope}_1_{}", "9".repeat(MAX_RESULT_CURSOR_BYTES));
        for malformed in [
            String::new(),
            status_cursor,
            format!("sr1_{scope}"),
            format!("sr1_{scope}_1"),
            format!("sr1_{scope}_1_2_3"),
            format!("sr1_{scope}_+1_2"),
            format!("sr1_{scope}_01_2"),
            format!("sr1_{scope}_-0_2"),
            format!("sr1_{scope}_x_2"),
            format!("sr1_{scope}_3_2"),
            format!("sr1_{scope}_1_9223372036854775808"),
            format!("sr1_{scope}_é_2"),
            oversized,
        ] {
            assert!(
                matches!(
                    parse_result_cursor(&scope, &malformed),
                    Err(SubagentError::InvalidResultCursor)
                ),
                "accepted {malformed:?}"
            );
        }
        assert_eq!(
            parse_result_cursor(&scope, &make_result_cursor(&scope, 2, 2)).expect("after == H"),
            (2, 2)
        );
    }
}

#[cfg(test)]
mod event_relay_tests {
    use super::*;
    use crate::{
        agent::{ToolBatchCall, ToolStatus},
        history::{MessageId, SubagentMode},
    };

    fn relay_state() -> EventRelayState {
        EventRelayState {
            next_sequence: 0,
            critical: VecDeque::new(),
            critical_in_flight: false,
            critical_reservations: 0,
            message_reservations: 0,
            volatile: VecDeque::new(),
            volatile_bytes: 0,
            spawned: None,
            latest_state: None,
            cleanup: None,
            terminal: None,
            closing: false,
            closed: false,
        }
    }

    fn child_event(id: &SubagentId, event: AgentEvent) -> AgentEvent {
        wrap_event(id, 1, SubagentEvent::Inner(Box::new(event)))
    }

    fn volatile_item(
        state: &mut EventRelayState,
        child: &SubagentId,
        event: AgentEvent,
    ) -> RelayEvent {
        RelayEvent {
            sequence: next_sequence(state),
            event: child_event(child, event),
        }
    }

    fn critical_occupancy(state: &EventRelayState) -> usize {
        state.critical.len()
            + usize::from(state.critical_in_flight)
            + state.critical_reservations
            + state.message_reservations
    }

    #[tokio::test]
    async fn relay_bounds_critical_queue_and_preserves_source_order_through_terminal() {
        let child = SubagentId::generate().expect("test child id available");
        let (root_tx, mut root_rx) = mpsc::channel(1);
        root_tx
            .try_send(AgentEvent::TextChunk("hold receiver".to_string()))
            .expect("root channel starts full");
        let relay = EventRelay::new(root_tx);

        relay.publish(child_event(
            &child,
            AgentEvent::TextChunk("before".to_string()),
        ));
        tokio::task::yield_now().await;
        for event in [
            AgentEvent::ToolBatch {
                issuing_message_id: MessageId::from(7),
                calls: vec![ToolBatchCall {
                    id: "tool-1".to_string(),
                    name: "read".to_string(),
                }],
            },
            AgentEvent::ToolStarted {
                id: "tool-1".to_string(),
                name: "read".to_string(),
                args: "{}".to_string(),
            },
            AgentEvent::ToolResult {
                id: "tool-1".to_string(),
                name: "read".to_string(),
                output: "ok".to_string(),
                status: ToolStatus::Ok,
            },
        ] {
            relay.publish_critical(child_event(&child, event)).await;
        }
        for index in 0..(MAX_CHILD_EVENTS_BUFFERED - 3) {
            let reservation = relay
                .reserve_critical()
                .await
                .expect("bounded critical capacity remains available");
            reservation.publish(wrap_event(
                &child,
                1,
                SubagentEvent::ApprovalWithdrawn {
                    request_id: index.to_string(),
                },
            ));
        }
        {
            let state = relay
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                state.critical.len() + usize::from(state.critical_in_flight),
                MAX_CHILD_EVENTS_BUFFERED
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), relay.reserve_critical())
                .await
                .is_err()
        );

        relay.publish(child_event(
            &child,
            AgentEvent::TextChunk("after tools".to_string()),
        ));
        let snapshot = SubagentSnapshot {
            id: child.clone(),
            ordinal: 1,
            agent: "reviewer".to_string(),
            title: "review".to_string(),
            mode: SubagentMode::Spawn,
            status: SubagentStatus::Finished(TerminalStatus::Completed),
        };
        relay.publish(wrap_event(
            &child,
            1,
            SubagentEvent::Terminal {
                snapshot,
                outcome: SubagentOutcome {
                    status: TerminalStatus::Completed,
                    summary: "done".to_string(),
                    changed_files: ChangedFiles::default(),
                    verification: Vec::new(),
                    unresolved: Vec::new(),
                    truncation: Default::default(),
                },
                usage: BudgetUsage::default(),
            },
        ));
        relay.close();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), relay.drain())
                .await
                .is_err()
        );
        assert!(
            matches!(root_rx.recv().await, Some(AgentEvent::TextChunk(text)) if text == "hold receiver")
        );
        let events = tokio::time::timeout(Duration::from_secs(2), async {
            let mut events = Vec::new();
            while let Some(event) = root_rx.recv().await {
                events.push(event);
            }
            events
        })
        .await
        .expect("closed relay flushes every admitted event");
        assert_eq!(events.len(), MAX_CHILD_EVENTS_BUFFERED + 3);
        assert!(matches!(
            events.first(),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                    if matches!(inner.as_ref(), AgentEvent::TextChunk(text) if text == "before"))
        ));
        assert!(matches!(
            events.get(1),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                    if matches!(inner.as_ref(), AgentEvent::ToolBatch { .. }))
        ));
        assert!(matches!(
            events.get(2),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                    if matches!(inner.as_ref(), AgentEvent::ToolStarted { .. }))
        ));
        assert!(matches!(
            events.get(3),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                    if matches!(inner.as_ref(), AgentEvent::ToolResult { .. }))
        ));
        for (index, event) in events[4..4 + MAX_CHILD_EVENTS_BUFFERED - 3]
            .iter()
            .enumerate()
        {
            assert!(matches!(
                event,
                AgentEvent::Subagent { event, .. }
                    if matches!(event.as_ref(), SubagentEvent::ApprovalWithdrawn { request_id }
                        if request_id == &index.to_string())
            ));
        }
        assert!(matches!(
            events.get(MAX_CHILD_EVENTS_BUFFERED + 1),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                    if matches!(inner.as_ref(), AgentEvent::TextChunk(text) if text == "after tools"))
        ));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Terminal { .. })
        ));
        relay.drain().await;
    }

    #[tokio::test]
    async fn publishing_a_critical_reservation_releases_one_slot_exactly_once() {
        let child = SubagentId::generate().expect("test child id available");
        let (root_tx, mut root_rx) = mpsc::channel(1);
        root_tx
            .try_send(AgentEvent::TextChunk("hold receiver".to_string()))
            .expect("root channel starts full");
        let relay = EventRelay::new(root_tx);
        let mut reservations = Vec::new();
        for _ in 0..4 {
            reservations.push(
                relay
                    .reserve_critical()
                    .await
                    .expect("initial slots are available"),
            );
        }
        reservations
            .pop()
            .expect("one reservation exists")
            .publish(wrap_event(
                &child,
                1,
                SubagentEvent::ApprovalWithdrawn {
                    request_id: "approval-1".to_string(),
                },
            ));
        {
            let state = relay
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(critical_occupancy(&state), 4);
        }
        for _ in 0..(MAX_CHILD_EVENTS_BUFFERED - 4) {
            reservations.push(
                relay
                    .reserve_critical()
                    .await
                    .expect("remaining slots are admitted up to the bound"),
            );
        }
        {
            let state = relay
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(critical_occupancy(&state), MAX_CHILD_EVENTS_BUFFERED);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), relay.reserve_critical())
                .await
                .is_err()
        );

        drop(reservations.pop());
        reservations.push(
            relay
                .reserve_critical()
                .await
                .expect("dropping one reservation releases one slot"),
        );
        {
            let state = relay
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(critical_occupancy(&state), MAX_CHILD_EVENTS_BUFFERED);
        }

        drop(reservations);
        relay.close();
        assert!(
            matches!(root_rx.recv().await, Some(AgentEvent::TextChunk(text)) if text == "hold receiver")
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), root_rx.recv())
                .await
                .expect("critical event is forwarded"),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::ApprovalWithdrawn { request_id }
                    if request_id == "approval-1")
        ));
        relay.drain().await;
    }

    #[test]
    fn volatile_ring_marks_only_real_loss_and_keeps_the_recent_suffix() {
        let child = SubagentId::generate().expect("test child id available");
        let mut state = relay_state();
        let item = volatile_item(
            &mut state,
            &child,
            AgentEvent::TextChunk("visible".to_string()),
        );
        push_volatile(&mut state, item);
        assert_eq!(volatile_text(&state.volatile[0].event), Some("visible"));

        state = relay_state();
        let first = volatile_item(
            &mut state,
            &child,
            AgentEvent::TextChunk("a".repeat(7 * 1024)),
        );
        push_volatile(&mut state, first);
        let second = volatile_item(
            &mut state,
            &child,
            AgentEvent::TextChunk(format!("{}recent tail", "b".repeat(7 * 1024))),
        );
        push_volatile(&mut state, second);
        assert!(state.volatile_bytes <= MAX_COALESCED_TEXT_BYTES);
        assert_eq!(state.volatile.len(), 1);
        let retained = volatile_text(&state.volatile[0].event).expect("text event retained");
        assert!(retained.starts_with("…[earlier output truncated]"));
        assert!(retained.ends_with("recent tail"));
    }

    #[test]
    fn volatile_ring_counts_the_loss_marker_against_its_byte_limit() {
        let child = SubagentId::generate().expect("test child id available");
        let mut state = relay_state();
        let first = volatile_item(&mut state, &child, AgentEvent::TextChunk("x".to_string()));
        push_volatile(&mut state, first);
        for _ in 0..(MAX_CHILD_EVENTS_BUFFERED - 1) {
            let item = volatile_item(&mut state, &child, AgentEvent::TextChunk("a".repeat(130)));
            push_volatile(&mut state, item);
        }
        assert_eq!(state.volatile.len(), MAX_CHILD_EVENTS_BUFFERED);
        assert_eq!(state.volatile_bytes, MAX_COALESCED_TEXT_BYTES - 1);

        let item = volatile_item(&mut state, &child, AgentEvent::TextChunk("z".to_string()));
        push_volatile(&mut state, item);

        assert!(state.volatile_bytes <= MAX_COALESCED_TEXT_BYTES);
        let retained = volatile_text(&state.volatile.back().expect("newest chunk remains").event)
            .expect("newest event is text");
        assert!(retained.starts_with("…[earlier output truncated]"));
        assert!(retained.ends_with('z'));
    }
}

#[cfg(test)]
mod occurrence_replay_tests {
    use super::*;
    use crate::{
        agent::{
            AgentInput,
            child::{
                ChildRunRequest, ChildRunnerFactory, ResolvedChildAgent, SubagentRuntimeBridge,
            },
        },
        history::{Message, MessageId, Role, SubagentMode, ToolCallOccurrence},
        providers::ToolCall,
        store::{HistoryStore as _, SubagentTerminalStatus, SubagentTerminalUpdate, WorkspaceKey},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ROOT: &str = "replay-root";

    #[tokio::test]
    async fn partial_report_fallback_only_reads_messages_after_the_run_boundary() {
        let history = History::in_memory().await.unwrap();
        let boundary = history
            .append_message_identified(
                "child-session",
                Message {
                    role: Role::Assistant,
                    content: "previous run report".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            partial_assistant_text(&history, "child-session", boundary)
                .await
                .unwrap(),
            ""
        );

        history
            .append_message_identified(
                "child-session",
                Message {
                    role: Role::Assistant,
                    content: "current partial report".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            partial_assistant_text(&history, "child-session", boundary)
                .await
                .unwrap(),
            "current partial report"
        );
    }

    #[derive(Debug, Default)]
    struct CountingFactory {
        resolutions: AtomicUsize,
        starts: AtomicUsize,
    }

    #[async_trait]
    impl ChildRunnerFactory for CountingFactory {
        fn choices(&self) -> Vec<SubagentChoice> {
            Vec::new()
        }

        fn resolve(&self, _name: &str) -> Result<ResolvedChildAgent, ChildRunnerError> {
            self.resolutions.fetch_add(1, Ordering::Relaxed);
            Err(ChildRunnerError::RuntimeFailure(
                "replay must not resolve a new actor".to_string(),
            ))
        }

        async fn start_one_run(
            &self,
            _request: ChildRunRequest,
            _host: Arc<dyn SubagentHost>,
            _activity: ChildActivitySink,
        ) -> Result<OneRunActor, ChildRunnerError> {
            self.starts.fetch_add(1, Ordering::Relaxed);
            Err(ChildRunnerError::RuntimeFailure(
                "replay must not start a new actor".to_string(),
            ))
        }
    }

    fn busy_cell(
        id: SubagentId,
        operation: OperationId,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Arc<ChildCell> {
        let accepted = SpawnAccepted {
            id: id.clone(),
            ordinal: 1,
            completion: None,
        };
        let snapshot = SubagentSnapshot {
            id: id.clone(),
            ordinal: accepted.ordinal,
            agent: "worker".to_string(),
            title: "worker".to_string(),
            mode: SubagentMode::Spawn,
            status: SubagentStatus::Working,
        };
        let (view_tx, _) = watch::channel(ChildView {
            snapshot,
            completion: None,
            started_at: None,
            owner_retired: false,
            cleanup: None,
        });
        let (registration_tx, _) = watch::channel(RegistrationState::Registered(accepted));
        let (intent_tx, _) = watch::channel(None);
        let (commands, _command_rx) = mpsc::channel(1);
        Arc::new(ChildCell {
            id,
            occurrence: ToolCallOccurrence {
                parent_session_id: ROOT.to_string(),
                issuing_message_id: MessageId::from(1),
                call_id: ToolCallId::from("unrelated-call"),
            },
            child_session_id: "busy-child".to_string(),
            continuation_of: None,
            owner_operation: Some(operation),
            actor_operation: operation,
            title: "worker".to_string(),
            view_tx,
            commands,
            registration_tx,
            intent_tx,
            cancel_replies: Mutex::new(Vec::new()),
            mutations: Mutex::new(None),
            control: Mutex::new(None),
            pending_approvals: Mutex::new(HashMap::new()),
            activity_sink: Mutex::new(None),
            events: EventRelay::new(event_tx),
        })
    }

    async fn mixed_drain_fixture() -> (
        SubagentSupervisor,
        Vec<SubagentId>,
        SubagentId,
        SubagentId,
        mpsc::Receiver<AgentEvent>,
    ) {
        let history = Arc::new(History::in_memory().await.expect("history opens"));
        let supervisor = SubagentSupervisor::new(history, Arc::new(CountingFactory::default()))
            .expect("runtime key generates");
        let operation = OperationId::generate().expect("operation id generates");
        let (fast_events, _fast_rx) = mpsc::channel(8);
        let slow_owner_id = SubagentId::generate().expect("slow owner id generates");
        let slow_owner = busy_cell(slow_owner_id.clone(), operation, fast_events.clone());
        slow_owner.events.close();
        let mut fast_ids = Vec::new();
        let mut children = vec![(slow_owner_id.clone(), slow_owner)];
        for _ in 0..3 {
            let id = SubagentId::generate().expect("fast child id generates");
            let cell = busy_cell(id.clone(), operation, fast_events.clone());
            cell.view_tx.send_modify(|view| {
                view.snapshot.status = SubagentStatus::Finished(TerminalStatus::Completed);
                view.completion = Some(SubagentCompletion {
                    outcome: SubagentOutcome {
                        status: TerminalStatus::Completed,
                        summary: String::new(),
                        changed_files: ChangedFiles::default(),
                        verification: Vec::new(),
                        unresolved: Vec::new(),
                        truncation: Default::default(),
                    },
                    metrics: None,
                });
                view.cleanup = Some(ChildCleanupOutcome::Finalized);
            });
            cell.events.close();
            fast_ids.push(id.clone());
            children.push((id, cell));
        }
        let (blocked_tx, blocked_rx) = mpsc::channel(1);
        blocked_tx
            .try_send(AgentEvent::TextChunk("hold relay".to_string()))
            .expect("relay receiver starts full");
        let slow_relay_id = SubagentId::generate().expect("slow relay id generates");
        let slow_relay = busy_cell(slow_relay_id.clone(), operation, blocked_tx);
        publish_event(
            &slow_relay.events,
            &slow_relay.id,
            1,
            SubagentEvent::Cleanup(Vec::new()),
        );
        slow_relay.events.close();
        {
            let mut state = supervisor.lock();
            state.children.extend(
                children
                    .iter()
                    .map(|(id, cell)| (id.clone(), Arc::clone(cell))),
            );
            state.retained_relays.insert(
                slow_relay_id.clone(),
                RetainedRelay {
                    relay: slow_relay.events.clone(),
                    finalization_failure: None,
                },
            );
        }
        tokio::task::yield_now().await;
        (
            supervisor,
            fast_ids,
            slow_owner_id,
            slow_relay_id,
            blocked_rx,
        )
    }

    fn assert_unique_cleanup_ids(report: &[ChildCleanup], expected_count: usize) {
        let ids = report
            .iter()
            .map(|child| child.id.clone())
            .collect::<HashSet<_>>();
        assert_eq!(report.len(), expected_count);
        assert_eq!(ids.len(), expected_count);
        let ordered_ids = report
            .iter()
            .map(|child| child.id.as_str())
            .collect::<Vec<_>>();
        assert!(ordered_ids.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_and_retained_drains_share_one_deadline_across_fast_and_slow_children() {
        let deadline = Duration::from_millis(100);
        let (supervisor, fast_ids, slow_owner_id, slow_relay_id, _held_relay) =
            mixed_drain_fixture().await;
        let started = Instant::now();
        let report = supervisor.shutdown_all(deadline).await;
        assert!(started.elapsed() < Duration::from_millis(180));
        assert_unique_cleanup_ids(&report.children, 5);
        for id in fast_ids {
            assert!(matches!(
                report
                    .children
                    .iter()
                    .find(|child| child.id == id)
                    .map(|child| &child.outcome),
                Some(ChildCleanupOutcome::Finalized)
            ));
        }
        assert!(matches!(
            report
                .children
                .iter()
                .find(|child| child.id == slow_owner_id)
                .map(|child| &child.outcome),
            Some(ChildCleanupOutcome::Incomplete(
                CleanupIncompleteReason::ProducerStopPending
            ))
        ));
        assert!(matches!(
            report
                .children
                .iter()
                .find(|child| child.id == slow_relay_id)
                .map(|child| &child.outcome),
            Some(ChildCleanupOutcome::Incomplete(
                CleanupIncompleteReason::EventRelayPending
            ))
        ));

        let (supervisor, fast_ids, slow_owner_id, slow_relay_id, _held_relay) =
            mixed_drain_fixture().await;
        let started = Instant::now();
        let report = supervisor.drain_retained(deadline).await;
        assert!(started.elapsed() < Duration::from_millis(180));
        assert_unique_cleanup_ids(&report.children, 5);
        for id in fast_ids {
            assert!(matches!(
                report
                    .children
                    .iter()
                    .find(|child| child.id == id)
                    .map(|child| &child.outcome),
                Some(ChildCleanupOutcome::Finalized)
            ));
        }
        assert!(matches!(
            report
                .children
                .iter()
                .find(|child| child.id == slow_owner_id)
                .map(|child| &child.outcome),
            Some(ChildCleanupOutcome::Incomplete(
                CleanupIncompleteReason::FinalizationPending
            ))
        ));
        assert!(matches!(
            report
                .children
                .iter()
                .find(|child| child.id == slow_relay_id)
                .map(|child| &child.outcome),
            Some(ChildCleanupOutcome::Incomplete(
                CleanupIncompleteReason::EventRelayPending
            ))
        ));
    }

    #[tokio::test]
    async fn selected_cancel_joins_completed_failed_and_budget_exhausted_intents() {
        let supervisor = SubagentSupervisor::new(
            Arc::new(History::in_memory().await.expect("history opens")),
            Arc::new(CountingFactory::default()),
        )
        .expect("runtime key generates");
        for status in [
            TerminalStatus::Completed,
            TerminalStatus::Failed,
            TerminalStatus::BudgetExhausted,
        ] {
            let id = SubagentId::generate().expect("subagent id generates");
            let operation = OperationId::generate().expect("operation id generates");
            let (event_tx, _event_rx) = mpsc::channel(1);
            let cell = busy_cell(id.clone(), operation, event_tx);
            let intent = FinalizationIntent {
                claimed_at: Instant::now(),
                cancelled: false,
                forced_kill: false,
            };
            cell.intent_tx.send_replace(Some(intent));
            cell.events.close();
            supervisor
                .lock()
                .children
                .insert(id.clone(), Arc::clone(&cell));
            let cancel_supervisor = supervisor.clone();
            let cancel_id = id.clone();
            let cancel =
                tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
            tokio::time::timeout(Duration::from_secs(1), async {
                while cell
                    .cancel_replies
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("selected cancel joins the already claimed completion");

            complete_child_owner(&Arc::downgrade(&supervisor.inner), &cell, status, intent);
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), cancel)
                    .await
                    .expect("selected cancel receives the terminal result")
                    .expect("cancel task joins")
                    .expect("natural terminal status is not reported as stopping"),
                CancelOutcome::AlreadyFinished
            );
        }
    }

    #[tokio::test]
    async fn forwarding_child_error_bounds_its_text_before_relay() {
        let id = SubagentId::generate().expect("subagent id available");
        let operation = OperationId::generate().expect("operation id available");
        let (event_tx, mut event_rx) = mpsc::channel(1);
        let cell = busy_cell(id.clone(), operation, event_tx);
        let detail = "🧯".repeat(MAX_COALESCED_TEXT_BYTES);

        forward_child_event(Arc::clone(&cell), AgentEvent::Error(detail)).await;

        let forwarded = tokio::time::timeout(std::time::Duration::from_secs(5), event_rx.recv())
            .await
            .expect("scoped child error is forwarded within the timeout")
            .expect("scoped child error reaches the relay");
        let AgentEvent::Subagent {
            id: forwarded_id,
            ordinal,
            event,
        } = forwarded
        else {
            panic!("child error was not wrapped with its scope");
        };
        assert_eq!(forwarded_id, id);
        assert_eq!(ordinal, 1);
        let SubagentEvent::Inner(inner) = *event else {
            panic!("child error was not relayed as an inner event");
        };
        let AgentEvent::Error(detail) = *inner else {
            panic!("relayed child event is not an error");
        };
        assert!(detail.len() <= MAX_COALESCED_TEXT_BYTES);
        assert!(detail.ends_with("…[truncated]"));
    }

    #[tokio::test]
    async fn retired_occurrence_replays_at_capacity_without_constructing_an_actor() {
        let history = Arc::new(History::in_memory().await.expect("history opens"));
        history
            .register_session(
                ROOT,
                &WorkspaceKey::from("/tmp/subagent-replay".to_string()),
            )
            .await
            .expect("root session registers");
        history
            .save_message(
                ROOT,
                Message {
                    role: Role::User,
                    content: "delegate work".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("root prompt persists");
        let call_id = ToolCallId::from("delegate-replay");
        let message_id = history
            .append_message_identified(
                ROOT,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("issued tool call persists");
        let occurrence = ToolCallOccurrence {
            parent_session_id: ROOT.to_string(),
            issuing_message_id: message_id,
            call_id,
        };
        let id = SubagentId::generate().expect("subagent id available");
        let now = SystemTime::now();
        let started_at = now
            .checked_sub(Duration::from_secs(11))
            .expect("registration time precedes terminal time");
        let registration = history
            .register_subagent(SubagentRegistration {
                id: id.clone(),
                child_session_id: format!("subagent-{id}"),
                continuation_of: None,
                occurrence: occurrence.clone(),
                operation_id: Some("op-prior".to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "do the work".to_string(),
                title: "worker".to_string(),
                started_at,
            })
            .await
            .expect("historical occurrence registers");
        assert!(registration.created);
        let outcome = SubagentOutcome {
            status: TerminalStatus::Completed,
            summary: "finished".to_string(),
            changed_files: ChangedFiles::default(),
            verification: Vec::new(),
            unresolved: Vec::new(),
            truncation: Default::default(),
        };
        history
            .finish_subagent(
                ROOT,
                &id,
                SubagentTerminalUpdate {
                    status: SubagentTerminalStatus::Completed,
                    outcome: serde_json::to_value(&outcome).expect("outcome serializes"),
                    input_tokens: Some(11),
                    output_tokens: Some(4),
                    ended_at: now,
                    retired_at: now,
                },
            )
            .await
            .expect("historical occurrence becomes terminal");

        let factory = Arc::new(CountingFactory::default());
        let supervisor = SubagentSupervisor::new(Arc::clone(&history), factory.clone())
            .expect("runtime key generates");
        supervisor
            .bind_root_session(ROOT)
            .expect("root scope binds once");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel::<AgentInput>(1);
        let (event_tx, _event_rx) = mpsc::channel::<AgentEvent>(1);
        supervisor
            .open_operation(operation, None, wake_tx, event_tx.clone())
            .expect("root operation opens");
        {
            let mut state = supervisor.lock();
            for _ in 0..MAX_CONCURRENT_CHILDREN {
                let active_id = SubagentId::generate().expect("active child id available");
                state
                    .operations
                    .get_mut(&operation)
                    .expect("test operation remains open")
                    .children
                    .insert(active_id.clone());
                state.children.insert(
                    active_id.clone(),
                    busy_cell(active_id, operation, event_tx.clone()),
                );
            }
        }

        let accepted = supervisor
            .spawn_child(SpawnRequest {
                occurrence: occurrence.clone(),
                operation_id: Some(operation),
                target: SpawnTarget::Agent("worker".to_string()),
                prompt: "a replay must not replace the original prompt".to_string(),
                title: Some("changed title".to_string()),
            })
            .await
            .expect("retired occurrence replays even when all live slots are occupied");

        assert_eq!(accepted.id, id);
        assert_eq!(accepted.ordinal, registration.record.ordinal);
        let completion = accepted
            .completion
            .expect("historical occurrence returns a terminal completion");
        assert_eq!(completion.outcome, outcome);
        assert_eq!(
            completion.metrics,
            Some(SubagentCompletionMetrics {
                reported_input_tokens: 11,
                reported_output_tokens: 4,
                elapsed_ms: 11_000,
            })
        );
        assert_eq!(factory.resolutions.load(Ordering::Relaxed), 0);
        assert_eq!(factory.starts.load(Ordering::Relaxed), 0);
        assert!(matches!(
            supervisor
                .route_approval(&id, &ToolCallId::from("late-approval"), Vec::new())
                .await,
            Ok(ApprovalRouteOutcome::AlreadyResolved)
        ));
        assert!(matches!(
            supervisor
                .withdraw_approval(&id, &ToolCallId::from("late-approval"))
                .await,
            Ok(ApprovalRouteOutcome::AlreadyResolved)
        ));
        let replayed = history
            .get_subagent_by_occurrence(&occurrence)
            .await
            .expect("occurrence lookup succeeds")
            .expect("historical row remains unique");
        assert_eq!(replayed.id, accepted.id);
        assert_eq!(replayed.ordinal, accepted.ordinal);
        assert_eq!(replayed.title, "worker");
        let mut legacy = replayed.clone();
        legacy.output_tokens = None;
        assert_eq!(
            completion_from_record(&legacy)
                .expect("legacy outcome remains readable")
                .metrics,
            None
        );
        legacy.output_tokens = Some(4);
        legacy.ended_at = None;
        assert_eq!(
            completion_from_record(&legacy)
                .expect("legacy outcome remains readable without an end time")
                .metrics,
            None
        );
        let replay_usage = usage_from_record(&replayed);
        assert_eq!(replay_usage.reported_input_tokens, 11);
        assert_eq!(replay_usage.reported_output_tokens, 4);
        assert_eq!(replay_usage.model_requests, 0);
    }

    #[tokio::test]
    async fn already_terminal_retry_keeps_the_committed_usage_and_timestamp() {
        let history = History::in_memory().await.expect("history opens");
        history
            .register_session(ROOT, &WorkspaceKey::from("/tmp/subagent-retry".to_string()))
            .await
            .expect("root session registers");
        let call_id = ToolCallId::from("retry-call");
        let message_id = history
            .append_message_identified(
                ROOT,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("issued call persists");
        let occurrence = ToolCallOccurrence {
            parent_session_id: ROOT.to_string(),
            issuing_message_id: message_id,
            call_id,
        };
        let id = SubagentId::generate().expect("subagent id available");
        let operation = OperationId::generate().expect("operation id available");
        let (event_tx, _event_rx) = mpsc::channel(8);
        let mut cell = busy_cell(id.clone(), operation, event_tx);
        Arc::get_mut(&mut cell)
            .expect("test cell has one owner")
            .occurrence = occurrence.clone();
        let started_at = SystemTime::now()
            .checked_sub(Duration::from_secs(12))
            .expect("registration time precedes terminal time");
        let registration = history
            .register_subagent(SubagentRegistration {
                id: id.clone(),
                child_session_id: "busy-child".to_string(),
                continuation_of: None,
                occurrence,
                operation_id: Some(operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Await,
                prompt: "retry safely".to_string(),
                title: "worker".to_string(),
                started_at,
            })
            .await
            .expect("child row registers");
        cell.view_tx.send_modify(|view| {
            view.started_at = Some(registration.record.started_at);
        });
        let proposal = ChildTerminalProposal {
            cause: crate::agent::child::ChildTerminalCause::Completed,
            assistant_text: "committed result".to_string(),
            usage: BudgetUsage {
                reported_input_tokens: 11,
                reported_output_tokens: 4,
                ..BudgetUsage::default()
            },
        };
        let intent = FinalizationIntent {
            claimed_at: Instant::now(),
            cancelled: false,
            forced_kill: false,
        };
        let first = finalize_record(FinalizationRecordContext {
            history: &history,
            cell: &cell,
            ledger: None,
            write_capability: WriteCapability::ReadOnly,
            proposal: Some(&proposal),
            usage: proposal.usage,
            intent,
            cleanup: None,
        })
        .await
        .expect("first attempt commits its terminal row")
        .1;
        let first_metrics = first
            .metrics
            .expect("committed terminal row has complete metrics");

        tokio::time::sleep(Duration::from_millis(10)).await;
        let retried = finalize_record(FinalizationRecordContext {
            history: &history,
            cell: &cell,
            ledger: None,
            write_capability: WriteCapability::ReadOnly,
            proposal: Some(&proposal),
            usage: BudgetUsage {
                reported_input_tokens: 99,
                reported_output_tokens: 88,
                ..BudgetUsage::default()
            },
            intent: FinalizationIntent {
                claimed_at: Instant::now(),
                cancelled: false,
                forced_kill: false,
            },
            cleanup: None,
        })
        .await
        .expect("retry reads the already-terminal record")
        .1;

        assert_eq!(retried.outcome, first.outcome);
        assert_eq!(retried.metrics, Some(first_metrics));
        assert_eq!(first_metrics.reported_input_tokens, 11);
        assert_eq!(first_metrics.reported_output_tokens, 4);
        let row = history
            .get_subagent(ROOT, &id)
            .await
            .expect("terminal row reads")
            .expect("terminal row remains");
        assert_eq!(row.input_tokens, Some(11));
        assert_eq!(row.output_tokens, Some(4));
        assert_eq!(
            retried.metrics,
            completion_from_record(&row)
                .expect("durable terminal outcome decodes")
                .metrics
        );
    }

    #[tokio::test]
    async fn selected_cancellation_claims_intent_while_the_child_relay_is_full() {
        let history = Arc::new(History::in_memory().await.expect("history opens"));
        let supervisor = SubagentSupervisor::new(history, Arc::new(CountingFactory::default()))
            .expect("runtime key generates");
        let id = SubagentId::generate().expect("subagent id available");
        let operation = OperationId::generate().expect("operation id available");
        let (root_tx, mut root_rx) = mpsc::channel(1);
        root_tx
            .try_send(AgentEvent::TextChunk("hold receiver".to_string()))
            .expect("root channel starts full");
        let cell = busy_cell(id.clone(), operation, root_tx);
        let mut intent_rx = cell.intent_tx.subscribe();
        {
            supervisor
                .lock()
                .children
                .insert(id.clone(), Arc::clone(&cell));
        }
        let mut reservations = Vec::new();
        for _ in 0..MAX_CHILD_EVENTS_BUFFERED {
            reservations.push(
                cell.events
                    .reserve_critical()
                    .await
                    .expect("relay can reserve to its bound"),
            );
        }
        let cancel_supervisor = supervisor.clone();
        let cancel_id = id.clone();
        let cancel = tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
        tokio::time::timeout(Duration::from_secs(1), intent_rx.changed())
            .await
            .expect("cancellation intent is independent of render backpressure")
            .expect("intent sender remains alive");
        assert!(
            intent_rx
                .borrow_and_update()
                .is_some_and(|intent| intent.cancelled)
        );

        cancel.abort();
        assert!(
            cancel
                .await
                .expect_err("test stops the bounded cancellation wait")
                .is_cancelled()
        );
        drop(reservations);
        cell.events.close();
        assert!(matches!(
            root_rx.recv().await,
            Some(AgentEvent::TextChunk(text)) if text == "hold receiver"
        ));
        cell.events.drain().await;
    }

    #[tokio::test]
    async fn terminal_publication_withdraws_queued_approvals_after_inner_events() {
        let id = SubagentId::generate().expect("subagent id available");
        let operation = OperationId::generate().expect("operation id available");
        let (root_tx, mut root_rx) = mpsc::channel(8);
        let cell = busy_cell(id.clone(), operation, root_tx);
        let (child_tx, child_rx) = mpsc::channel(2);
        let forwarder = tokio::spawn(forward_child_events(Arc::clone(&cell), child_rx));
        child_tx
            .send(AgentEvent::ApprovalRequested {
                request_id: "approval-queued".to_string(),
                issuing_message_id: crate::history::MessageId::from(1),
                calls: vec![ApprovalCall {
                    id: "tool-1".to_string(),
                    name: "bash".to_string(),
                    args: "{}".to_string(),
                    reason: crate::tools::ApprovalReason::ExplicitHostRequest,
                }],
            })
            .await
            .expect("child event receiver remains open");
        drop(child_tx);
        let snapshot = cell.view_tx.borrow().snapshot.clone();
        publish_child_terminal(
            Arc::clone(&cell),
            Some(forwarder),
            snapshot,
            SubagentOutcome {
                status: TerminalStatus::Cancelled,
                summary: "cancelled".to_string(),
                changed_files: ChangedFiles::default(),
                verification: Vec::new(),
                unresolved: Vec::new(),
                truncation: Default::default(),
            },
            BudgetUsage {
                reported_input_tokens: 9,
                reported_output_tokens: 4,
                ..BudgetUsage::default()
            },
        )
        .await;

        let mut events = Vec::new();
        while let Some(event) = root_rx.recv().await {
            events.push(event);
        }
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            AgentEvent::Subagent { event, .. }
                if matches!(event.as_ref(), SubagentEvent::Inner(inner)
                    if matches!(inner.as_ref(), AgentEvent::ApprovalRequested { request_id, .. }
                        if request_id == "approval-queued"))
        ));
        assert!(matches!(
            &events[1],
            AgentEvent::Subagent { event, .. }
                if matches!(event.as_ref(), SubagentEvent::ApprovalWithdrawn { request_id }
                    if request_id == "approval-queued")
        ));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Subagent { event, .. })
                if matches!(event.as_ref(), SubagentEvent::Terminal { usage, .. }
                    if usage.reported_input_tokens == 9 && usage.reported_output_tokens == 4)
        ));
        assert!(
            cell.pending_approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_kill_updates_the_claimed_intent_without_holding_a_watch_read_lock() {
        let history = Arc::new(History::in_memory().await.expect("history opens"));
        history
            .register_session(
                ROOT,
                &WorkspaceKey::from("/tmp/subagent-forced-kill".to_string()),
            )
            .await
            .expect("root session registers");
        let call_id = ToolCallId::from("unrelated-call");
        let message_id = history
            .append_message_identified(
                ROOT,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id,
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("issued tool call persists");
        let supervisor =
            SubagentSupervisor::new(Arc::clone(&history), Arc::new(CountingFactory::default()))
                .expect("runtime key generates");
        let id = SubagentId::generate().expect("subagent id available");
        let operation = OperationId::generate().expect("operation id available");
        let (event_tx, _event_rx) = mpsc::channel(1);
        let cell = busy_cell(id, operation, event_tx);
        let registration = history
            .register_subagent(SubagentRegistration {
                id: cell.id.clone(),
                child_session_id: cell.child_session_id.clone(),
                continuation_of: None,
                occurrence: cell.occurrence.clone(),
                operation_id: Some(operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "run child".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("child row registers");
        cell.view_tx.send_modify(|view| {
            view.started_at = Some(registration.record.started_at);
        });
        assert_eq!(cell.occurrence.issuing_message_id, message_id);
        let intent = FinalizationIntent {
            claimed_at: Instant::now(),
            cancelled: true,
            forced_kill: false,
        };
        cell.intent_tx.send_replace(Some(intent));
        let mut intent_rx = cell.intent_tx.subscribe();
        let weak = Arc::downgrade(&supervisor.inner);
        let update_cell = Arc::clone(&cell);
        let (updated_tx, updated_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            update_forced_kill(&weak, &update_cell);
            updated_tx
                .send(())
                .expect("forced-kill test receiver remains open");
        });
        updated_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("forced-kill source transition completes");
        let updated_intent = intent_rx
            .borrow_and_update()
            .expect("intent remains claimed");
        assert!(updated_intent.forced_kill);
        let cleanup = ChildCleanupOutcome::Aborted;
        let (status, completion) = finalize_record(FinalizationRecordContext {
            history: &history,
            cell: &cell,
            ledger: None,
            write_capability: WriteCapability::ReadOnly,
            proposal: None,
            usage: BudgetUsage::default(),
            intent: updated_intent,
            cleanup: Some(&cleanup),
        })
        .await
        .expect("forced abort reaches terminal persistence");
        assert_eq!(status, TerminalStatus::Killed);
        assert_eq!(completion.outcome.status, TerminalStatus::Killed);
        assert!(completion.metrics.is_some());
        let persisted = history
            .get_subagent(ROOT, &cell.id)
            .await
            .expect("terminal row reads")
            .expect("terminal row remains");
        assert_eq!(
            persisted.status,
            SubagentRecordStatus::Terminal(SubagentTerminalStatus::Killed)
        );
    }
}

#[cfg(test)]
mod retained_lifecycle_tests {
    use super::*;
    use crate::{
        agent::{
            AgentRunner, AgentSelection, AgentSpec, ChildActivitySink, ChildRunRequest,
            ChildRunnerFactory, OneRunActor, PromptTurnBudget, ToolFilter,
            child::{ResolvedChildAgent, SubagentRuntimeBridge},
            runner::ChildRuntimeSnapshot,
        },
        config::CompactionMode,
        history::{Message, Role, SessionSelector, SubagentMode, ToolCallOccurrence},
        providers::{
            LlmProvider, LlmProviderRegistry, ProviderError, StopReason, StreamEvent, TokenStream,
            TokenUsage, ToolCall,
        },
        registry::{Named, Registry},
        store::{WorkspaceKey, assert_extends},
        tools::{ExecutionContext, ExecutionGrant, Tool, ToolOutput, ToolRegistry},
    };
    use async_stream::stream;
    use sqlx::{sqlite::SqliteConnectOptions, sqlite::SqlitePoolOptions};
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc as std_mpsc,
        },
    };
    use tempfile::TempDir;
    use tokio::sync::Notify;

    const PROVIDER: &str = "subagent-lifecycle-provider";

    #[derive(Clone, Copy, Debug)]
    enum ProviderMode {
        Wait,
        Complete,
        CompleteWithUsage,
        MutationThenComplete,
        UnrepresentableUsage,
    }

    #[derive(Debug)]
    struct LifecycleProvider {
        mode: ProviderMode,
        calls: AtomicUsize,
        started: Arc<Notify>,
        request_histories: std::sync::Mutex<Vec<Vec<Message>>>,
    }

    impl LifecycleProvider {
        fn new(mode: ProviderMode) -> Self {
            Self {
                mode,
                calls: AtomicUsize::new(0),
                started: Arc::new(Notify::new()),
                request_histories: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Named for LifecycleProvider {
        fn name(&self) -> &'static str {
            PROVIDER
        }
    }

    #[async_trait]
    impl LlmProvider for LifecycleProvider {
        async fn stream(
            &self,
            history: &[Message],
            _tools: &[serde_json::Value],
            _options: crate::providers::LlmRequestOptions,
        ) -> Result<TokenStream, ProviderError> {
            self.request_histories
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(history.to_vec());
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let started = Arc::clone(&self.started);
            match self.mode {
                ProviderMode::Wait => Ok(Box::pin(stream! {
                    started.notify_one();
                    std::future::pending::<()>().await;
                    if false {
                        yield Ok(StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: None,
                        });
                    }
                })),
                ProviderMode::Complete => Ok(Box::pin(stream! {
                    started.notify_one();
                    yield Ok(StreamEvent::TextChunk("child finished".to_string()));
                    yield Ok(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: None,
                    });
                })),
                ProviderMode::CompleteWithUsage => Ok(Box::pin(stream! {
                    started.notify_one();
                    yield Ok(StreamEvent::TextChunk("child finished".to_string()));
                    yield Ok(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Some(TokenUsage {
                            input_tokens: 37,
                            output_tokens: 11,
                            ..TokenUsage::default()
                        }),
                    });
                })),
                ProviderMode::MutationThenComplete if call == 0 => Ok(Box::pin(stream! {
                    started.notify_one();
                    yield Ok(StreamEvent::ToolCalls(vec![ToolCall {
                        id: ToolCallId::from("tracked-mutation"),
                        name: "tracked_mutation_probe".to_string(),
                        args: "{}".to_string().into(),
                    }]));
                    yield Ok(StreamEvent::Done {
                        stop_reason: StopReason::ToolCalls,
                        usage: None,
                    });
                })),
                ProviderMode::MutationThenComplete => Ok(Box::pin(stream! {
                    started.notify_one();
                    yield Ok(StreamEvent::TextChunk("child finished".to_string()));
                    yield Ok(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: None,
                    });
                })),
                ProviderMode::UnrepresentableUsage => Ok(Box::pin(stream! {
                    started.notify_one();
                    yield Ok(StreamEvent::TextChunk("child finished".to_string()));
                    yield Ok(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Some(TokenUsage {
                            input_tokens: u64::MAX,
                            ..TokenUsage::default()
                        }),
                    });
                })),
            }
        }
    }

    #[derive(Debug)]
    struct StartGate {
        entered: Notify,
        release: Notify,
    }

    impl StartGate {
        fn new() -> Self {
            Self {
                entered: Notify::new(),
                release: Notify::new(),
            }
        }
    }

    #[derive(Debug)]
    struct LifecycleFactory {
        history: Arc<History>,
        workspace: PathBuf,
        provider: Arc<LifecycleProvider>,
        providers: LlmProviderRegistry,
        tools: ToolRegistry,
        spec: Arc<AgentSpec>,
        start_gate: Option<Arc<StartGate>>,
        starts: AtomicUsize,
    }

    impl LifecycleFactory {
        fn new(
            history: Arc<History>,
            workspace: PathBuf,
            mode: ProviderMode,
            tools: ToolRegistry,
            start_gate: Option<Arc<StartGate>>,
        ) -> Arc<Self> {
            let provider = Arc::new(LifecycleProvider::new(mode));
            let mut providers: LlmProviderRegistry = Registry::new();
            providers.add(provider.clone());
            Arc::new(Self {
                history,
                workspace,
                provider,
                providers,
                tools,
                spec: Arc::new(AgentSpec {
                    name: "worker".to_string(),
                    provider: PROVIDER.to_string(),
                    system_prompt: "test child".to_string(),
                    tools: ToolFilter::All,
                    budget: PromptTurnBudget::default(),
                    max_history_bytes: None,
                }),
                start_gate,
                starts: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl ChildRunnerFactory for LifecycleFactory {
        fn choices(&self) -> Vec<SubagentChoice> {
            vec![SubagentChoice {
                name: "worker".to_string(),
                description: Some("lifecycle test worker".to_string()),
            }]
        }

        fn resolve(&self, name: &str) -> Result<ResolvedChildAgent, ChildRunnerError> {
            if name != "worker" {
                return Err(ChildRunnerError::UnknownAgent {
                    name: name.to_string(),
                    available: vec!["worker".to_string()],
                });
            }
            Ok(ResolvedChildAgent::new(
                ChildRuntimeSnapshot {
                    spec: self.spec.clone(),
                    selection: AgentSelection::new("worker", PROVIDER),
                    providers: self.providers.clone(),
                    reasoning_effort: None,
                    compaction_mode: CompactionMode::Off,
                    tools: self.tools.clone(),
                    grants: crate::agent::runner::SharedApprovalGrants::default(),
                    retry: crate::config::RetryConfig::default(),
                },
                WriteCapability::Tracked,
            ))
        }

        async fn start_one_run(
            &self,
            request: ChildRunRequest,
            _host: Arc<dyn SubagentHost>,
            activity: ChildActivitySink,
        ) -> Result<OneRunActor, ChildRunnerError> {
            self.starts.fetch_add(1, Ordering::Relaxed);
            if let Some(gate) = &self.start_gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            let ChildRunRequest {
                session_id,
                id,
                actor_operation,
                prompt,
                token_ceiling,
                agent,
                ..
            } = request;
            let runtime = agent.into_runtime();
            let context =
                ExecutionContext::with_test_policy(self.workspace.clone()).child(id.clone());
            let (event_tx, event_rx) = mpsc::channel(256);
            let (input_tx, input_rx) = mpsc::channel(64);
            let proposal = Arc::new(Mutex::new(None));
            let mut runner = AgentRunner::new(
                Arc::clone(&self.history),
                runtime.providers,
                runtime.tools,
                context,
                event_tx,
                input_tx,
                runtime.spec,
            )
            .with_shared_approval_grants(runtime.grants);
            runner.set_reasoning_effort(runtime.reasoning_effort);
            runner.set_compaction_mode(runtime.compaction_mode);
            runner
                .configure_one_run(
                    actor_operation,
                    prompt,
                    activity,
                    token_ceiling,
                    Arc::clone(&proposal),
                )
                .map_err(ChildRunnerError::Agent)?;
            Ok(OneRunActor::start(
                id,
                actor_operation,
                Arc::new(runner),
                event_rx,
                input_rx,
                proposal,
                session_id,
            ))
        }
    }

    #[derive(Debug)]
    struct TrackedMutationTool {
        started: Arc<Notify>,
        release: Arc<Mutex<std_mpsc::Receiver<()>>>,
        relative_path: String,
    }

    impl Named for TrackedMutationTool {
        fn name(&self) -> &'static str {
            "tracked_mutation_probe"
        }
    }

    #[async_trait]
    impl Tool for TrackedMutationTool {
        fn description(&self) -> &'static str {
            "Test-only tracked mutation that blocks before its durable side effect."
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false})
        }

        fn write_capability(&self) -> WriteCapability {
            WriteCapability::Tracked
        }

        async fn execute(
            &self,
            _raw_args: &str,
            context: &ExecutionContext,
            _grant: ExecutionGrant,
        ) -> crate::tools::Result<ToolOutput> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let output =
                crate::tools::TargetPath::from(context.resolve_write_target(&self.relative_path)?);
            let workspace = context.workspace_root().to_path_buf();
            let ledger = context.change_handle();
            let writer = context.writer_id().clone();
            let _worker = context
                .mutations()
                .spawn(move || {
                    started.notify_one();
                    release
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv()
                        .expect("test releases tracked mutation");
                    std::fs::write(output.as_path(), b"mutation committed")
                        .expect("test mutation writes its marker");
                    crate::tools::session_changes::record_change(
                        ledger,
                        &writer,
                        &output,
                        &workspace,
                        "",
                        crate::tools::ChangeKind::Created,
                        "mutation committed",
                    );
                })
                .map_err(anyhow::Error::from)?;
            Ok(ToolOutput::from("mutation admitted".to_string()))
        }
    }

    struct MutationReleaseGuard(Option<std_mpsc::Sender<()>>);

    impl MutationReleaseGuard {
        fn release(&mut self) -> Result<(), std_mpsc::SendError<()>> {
            self.0.take().map_or(Ok(()), |sender| sender.send(()))
        }
    }

    impl Drop for MutationReleaseGuard {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take()
                && sender.send(()).is_err()
            {
                tracing::debug!("tracked mutation worker ended before its test release");
            }
        }
    }

    struct Harness {
        _workspace: TempDir,
        history: Arc<History>,
        supervisor: SubagentSupervisor,
        factory: Arc<LifecycleFactory>,
        operation: OperationId,
        occurrence: ToolCallOccurrence,
        events: mpsc::Receiver<AgentEvent>,
    }

    async fn harness(
        root_session: &str,
        mode: ProviderMode,
        tools: ToolRegistry,
        start_gate: Option<Arc<StartGate>>,
    ) -> Harness {
        let workspace = tempfile::tempdir().expect("test workspace creates");
        let db = workspace.path().join("history.sqlite");
        let history = Arc::new(History::connect(&db).await.expect("file history opens"));
        history
            .register_session(
                root_session,
                &WorkspaceKey::from(workspace.path().to_string_lossy().into_owned()),
            )
            .await
            .expect("root session registers");
        let call_id = ToolCallId::from("delegate-lifecycle-call");
        let message_id = history
            .append_message_identified(
                root_session,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("root delegation call persists");
        let occurrence = ToolCallOccurrence {
            parent_session_id: root_session.to_string(),
            issuing_message_id: message_id,
            call_id,
        };
        let factory = LifecycleFactory::new(
            Arc::clone(&history),
            workspace.path().to_path_buf(),
            mode,
            tools,
            start_gate,
        );
        let supervisor = SubagentSupervisor::new(Arc::clone(&history), factory.clone())
            .expect("runtime key generates");
        supervisor
            .bind_root_session(root_session)
            .expect("root session binds");
        let operation = OperationId::generate().expect("root operation id generates");
        let (wake_tx, _wake_rx) = mpsc::channel(32);
        let (event_tx, events) = mpsc::channel(256);
        supervisor
            .open_operation(operation, None, wake_tx, event_tx)
            .expect("root operation opens");
        Harness {
            _workspace: workspace,
            history,
            supervisor,
            factory,
            operation,
            occurrence,
            events,
        }
    }

    async fn wait_for_live_child_count(supervisor: &SubagentSupervisor, expected: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while supervisor.live_child_count() != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("supervisor child count settles at expected value");
    }

    fn spawn_request(occurrence: ToolCallOccurrence, operation: OperationId) -> SpawnRequest {
        SpawnRequest {
            occurrence,
            operation_id: Some(operation),
            target: SpawnTarget::Agent("worker".to_string()),
            prompt: "complete the test task".to_string(),
            title: Some("worker".to_string()),
        }
    }

    async fn append_delegate_occurrences(
        history: &History,
        parent_session_id: &str,
        count: usize,
    ) -> Vec<ToolCallOccurrence> {
        let call_ids: Vec<_> = (0..count)
            .map(|index| ToolCallId::from(format!("occupancy-call-{index}")))
            .collect();
        let issuing_message_id = history
            .append_message_identified(
                parent_session_id,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: call_ids
                        .iter()
                        .cloned()
                        .map(|id| ToolCall {
                            id,
                            name: "delegate".to_string(),
                            args: "{}".to_string().into(),
                        })
                        .collect(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("occupancy tool call persists");
        call_ids
            .into_iter()
            .map(|call_id| ToolCallOccurrence {
                parent_session_id: parent_session_id.to_string(),
                issuing_message_id,
                call_id,
            })
            .collect()
    }

    async fn wait_for_factory_starts(factory: &LifecycleFactory, expected: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while factory.starts.load(Ordering::Relaxed) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("each admitted child reaches its runner factory");
    }

    fn lifecycle_cell(
        id: SubagentId,
        occurrence: ToolCallOccurrence,
        operation: OperationId,
        root_events: mpsc::Sender<AgentEvent>,
    ) -> (Arc<ChildCell>, mpsc::Receiver<ChildCommand>) {
        let accepted = SpawnAccepted {
            id: id.clone(),
            ordinal: 1,
            completion: None,
        };
        let (view_tx, _) = watch::channel(ChildView {
            snapshot: SubagentSnapshot {
                id: id.clone(),
                ordinal: accepted.ordinal,
                agent: "worker".to_string(),
                title: "worker".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Working,
            },
            completion: None,
            started_at: None,
            owner_retired: false,
            cleanup: None,
        });
        let (registration_tx, _) = watch::channel(RegistrationState::Registered(accepted));
        let (intent_tx, _) = watch::channel(None);
        let (commands, command_rx) = mpsc::channel(16);
        (
            Arc::new(ChildCell {
                id: id.clone(),
                occurrence,
                child_session_id: format!("subagent-{id}"),
                continuation_of: None,
                owner_operation: Some(operation),
                actor_operation: operation,
                title: "worker".to_string(),
                view_tx,
                commands,
                registration_tx,
                intent_tx,
                cancel_replies: Mutex::new(Vec::new()),
                mutations: Mutex::new(None),
                control: Mutex::new(None),
                pending_approvals: Mutex::new(HashMap::new()),
                activity_sink: Mutex::new(None),
                events: EventRelay::new(root_events),
            }),
            command_rx,
        )
    }

    async fn wait_for_terminal(
        events: &mut mpsc::Receiver<AgentEvent>,
        id: &SubagentId,
    ) -> Box<SubagentEvent> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match events.recv().await.expect("root event stream remains open") {
                    AgentEvent::Subagent {
                        id: found, event, ..
                    } if found == *id
                        && matches!(event.as_ref(), SubagentEvent::Terminal { .. }) =>
                    {
                        return event;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("child terminal event is published")
    }

    async fn wait_for_finalization_failures(cell: &ChildCell, target: usize) {
        let mut view = cell.view_tx.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut observed = 0;
            let mut previous = None;
            loop {
                let current = view.borrow_and_update().clone();
                if let Some(ChildCleanupOutcome::FinalizationFailed(source)) = current.cleanup {
                    let is_new = previous.as_ref().is_none_or(
                        |previous: &Arc<crate::history::HistoryError>| {
                            !Arc::ptr_eq(previous, &source)
                        },
                    );
                    if is_new {
                        observed += 1;
                        previous = Some(source);
                        if observed == target {
                            return;
                        }
                    }
                }
                view.changed()
                    .await
                    .expect("retained child view remains available");
            }
        })
        .await
        .expect("each bounded terminal attempt publishes its typed failure");
    }

    mod result_collection;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn finished_child_follow_up_starts_a_new_run_on_the_same_session() {
        let mut harness = harness(
            "child-follow-up-root",
            ProviderMode::Complete,
            ToolRegistry::new(),
            None,
        )
        .await;
        let first = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("first child registers");
        wait_for_factory_starts(&harness.factory, 1).await;
        wait_for_terminal(&mut harness.events, &first.id).await;
        let first_record = harness
            .history
            .get_subagent("child-follow-up-root", &first.id)
            .await
            .unwrap()
            .unwrap();
        let prior_history = harness
            .history
            .load_identified_entries(&first_record.child_session_id)
            .await
            .unwrap();
        let prior_high_water = prior_history
            .last()
            .expect("first run wrote child history")
            .id;

        let occurrence = append_delegate_occurrences(&harness.history, "child-follow-up-root", 1)
            .await
            .remove(0);
        let second = harness
            .supervisor
            .spawn_child(SpawnRequest {
                occurrence,
                operation_id: Some(harness.operation),
                target: SpawnTarget::Continue(first.id.clone()),
                prompt: "verify the first answer".to_string(),
                title: None,
            })
            .await
            .expect("finished child conversation continues");
        wait_for_factory_starts(&harness.factory, 2).await;
        wait_for_terminal(&mut harness.events, &second.id).await;

        let second_record = harness
            .history
            .get_subagent("child-follow-up-root", &second.id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(second_record.id, first_record.id);
        assert_eq!(
            second_record.child_session_id,
            first_record.child_session_id
        );
        assert_eq!(second_record.continuation_of, Some(first_record.id));
        assert_eq!(second_record.history_start_message_id, prior_high_water);
        let child_history = harness
            .history
            .load_entries(&second_record.child_session_id)
            .await
            .unwrap();
        assert!(
            child_history
                .iter()
                .any(|entry| { entry.clone().into_message().content == "child finished" })
        );
        assert!(
            child_history
                .iter()
                .any(|entry| { entry.clone().into_message().content == "verify the first answer" })
        );
        let requests = harness
            .factory
            .provider
            .request_histories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].iter().any(|message| {
            message.role == Role::Assistant && message.content == "child finished"
        }));
        assert!(requests[1].iter().any(|message| {
            message.role == Role::User && message.content == "verify the first answer"
        }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_childs_requests_append_across_its_tool_round_and_a_follow_up() {
        let (release, released) = std_mpsc::channel();
        release.send(()).unwrap();
        let mut tools = ToolRegistry::new();
        tools.add(Arc::new(TrackedMutationTool {
            started: Arc::new(Notify::new()),
            release: Arc::new(Mutex::new(released)),
            relative_path: "out.txt".to_string(),
        }));
        let mut harness = harness(
            "child-prefix-root",
            ProviderMode::MutationThenComplete,
            tools,
            None,
        )
        .await;
        let first = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("first child registers");
        wait_for_terminal(&mut harness.events, &first.id).await;
        let occurrence = append_delegate_occurrences(&harness.history, "child-prefix-root", 1)
            .await
            .remove(0);
        let second = harness
            .supervisor
            .spawn_child(SpawnRequest {
                occurrence,
                operation_id: Some(harness.operation),
                target: SpawnTarget::Continue(first.id.clone()),
                prompt: "verify the first answer".to_string(),
                title: None,
            })
            .await
            .expect("finished child conversation continues");
        wait_for_terminal(&mut harness.events, &second.id).await;

        let requests = harness
            .factory
            .provider
            .request_histories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0][0].role, Role::System);
        assert!(requests[1].iter().any(|message| message.role == Role::Tool));
        for (index, pair) in requests.windows(2).enumerate() {
            assert_extends(&pair[0], &pair[1], &format!("child request {}", index + 1));
            assert!(pair[1].len() > pair[0].len());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_and_result_collect_durable_completion_while_root_event_relay_is_full() {
        let harness = harness(
            "await-metrics-root",
            ProviderMode::CompleteWithUsage,
            ToolRegistry::new(),
            None,
        )
        .await;
        let root_events = harness
            .supervisor
            .lock()
            .operations
            .get(&harness.operation)
            .expect("root operation remains open")
            .events
            .clone();
        let mut queued = 0;
        while root_events
            .try_send(AgentEvent::TextChunk("hold event relay".to_string()))
            .is_ok()
        {
            queued += 1;
        }
        assert!(queued > 0);
        assert_eq!(harness.events.len(), queued);

        let mut registry = ToolRegistry::new();
        crate::tools::subagent::register_tools(
            &mut registry,
            harness.supervisor.host(),
            crate::tools::subagent::DelegationCapability::full(),
        );
        let tool_workspace = tempfile::tempdir().expect("tool workspace creates");
        let context = ExecutionContext::with_test_policy(tool_workspace.path().to_path_buf());
        let call = ToolCall {
            id: ToolCallId::from("spawn-metrics-call"),
            name: "delegate".to_string(),
            args: serde_json::json!({"agent":"worker","prompt":"report final usage"})
                .to_string()
                .into(),
        };
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            registry.execute_call_at(
                &call,
                harness.occurrence.clone(),
                Some(harness.operation),
                &context,
                ExecutionGrant::sandboxed(),
            ),
        )
        .await
        .expect("spawn does not wait for the blocked event relay")
        .expect("registered delegate tool returns the child identity");
        let output: serde_json::Value =
            serde_json::from_str(&output.content).expect("delegate output remains JSON");
        assert!(output["outcome"].is_null());
        assert!(output.get("reported_input_tokens").is_none());
        assert!(output.get("reported_output_tokens").is_none());
        assert!(output.get("elapsed_ms").is_none());
        assert_eq!(harness.events.len(), queued);

        let id = SubagentId::try_from(
            output["id"]
                .as_str()
                .expect("delegate output carries the child id")
                .to_string(),
        )
        .expect("delegate output id is canonical");
        let result_call = ToolCall {
            id: ToolCallId::from("result-metrics-call"),
            name: crate::tools::subagent::SUBAGENT_RESULT.to_string(),
            args: serde_json::json!({
                "ids": [id.as_str()],
                "mode": "all",
                "timeout_secs": 30
            })
            .to_string()
            .into(),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            registry.execute_call_at(
                &result_call,
                harness.occurrence.clone(),
                Some(harness.operation),
                &context,
                ExecutionGrant::sandboxed(),
            ),
        )
        .await
        .expect("subagent_result waits for durable child completion")
        .expect("registered result tool returns the child report");
        let result: serde_json::Value =
            serde_json::from_str(&result.content).expect("result output remains JSON");
        assert_eq!(result["finished"][0][1]["summary"], "child finished");
        assert_eq!(harness.events.len(), queued);

        let record = harness
            .history
            .get_subagent("await-metrics-root", &id)
            .await
            .expect("durable child record reads")
            .expect("durable child record exists");
        assert_eq!(record.input_tokens, Some(37));
        assert_eq!(record.output_tokens, Some(11));
        let completed =
            completion_from_record(&record).expect("stored completion remains readable");
        assert_eq!(
            completed.metrics,
            Some(SubagentCompletionMetrics {
                reported_input_tokens: 37,
                reported_output_tokens: 11,
                elapsed_ms: record
                    .ended_at
                    .expect("terminal record has an end time")
                    .duration_since(record.started_at)
                    .expect("end time follows start time")
                    .as_millis() as u64,
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn occupancy_counts_pending_registrations_and_matches_admission_capacity() {
        let harness = harness(
            "occupancy-pending-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let runtime = harness.supervisor.runtime_handle();
        let empty = runtime.occupancy();
        assert_eq!(empty, SubagentOccupancySnapshot::default());
        assert_eq!(empty.capacity, MAX_CONCURRENT_CHILDREN);
        let mut lifecycle = SubagentRuntimeBridge::subscribe_operation_children(
            &harness.supervisor,
            harness.operation,
        )
        .expect("active operation subscribes to child lifecycle");
        assert_eq!(
            lifecycle.snapshot.runtime_key,
            harness.supervisor.inner.runtime_key
        );
        assert!(lifecycle.snapshot.waiting.is_empty());
        assert!(lifecycle.snapshot.persistence_failures.is_empty());
        let capacity = empty.capacity;
        let occurrences =
            append_delegate_occurrences(&harness.history, "occupancy-pending-root", capacity + 1)
                .await;
        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite registration lock connection opens");
        let mut registration_lock = controls
            .acquire()
            .await
            .expect("SQLite registration lock connection is acquired");
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *registration_lock)
            .await
            .expect("registration writes remain blocked until the test releases the lock");

        let pending: Vec<_> = occurrences
            .iter()
            .take(capacity)
            .cloned()
            .map(|occurrence| {
                let supervisor = harness.supervisor.clone();
                let operation = harness.operation;
                tokio::spawn(async move {
                    supervisor
                        .spawn_child(spawn_request(occurrence, operation))
                        .await
                })
            })
            .collect();
        let occupied = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = runtime.occupancy();
                if snapshot.total() == capacity {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending registrations reserve every admission slot");
        assert_eq!(
            occupied,
            SubagentOccupancySnapshot {
                capacity,
                operation_owned: capacity,
            }
        );
        tokio::time::timeout(Duration::from_secs(3), lifecycle.changed.changed())
            .await
            .expect("admission wakes the operation lifecycle subscriber")
            .expect("lifecycle subscription remains open");
        let pending_snapshot =
            SubagentRuntimeBridge::operation_children(&harness.supervisor, harness.operation)
                .expect("pending registrations belong to the active operation");
        assert_eq!(pending_snapshot.waiting.len(), capacity);
        assert!(pending_snapshot.persistence_failures.is_empty());

        let error = harness
            .supervisor
            .spawn_child(spawn_request(
                occurrences[capacity].clone(),
                harness.operation,
            ))
            .await
            .expect_err("an extra registration exceeds the same capacity");
        assert!(matches!(
            error,
            SubagentError::ConcurrencyLimit { live, max }
                if live == capacity && max == occupied.capacity
        ));

        sqlx::query("ROLLBACK")
            .execute(&mut *registration_lock)
            .await
            .expect("pending registrations can commit after the lock is released");
        drop(registration_lock);
        drop(controls);
        for task in pending {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("pending registration task completes after unlock")
                .expect("pending registration task joins")
                .expect("pending child registers successfully");
        }
        wait_for_factory_starts(&harness.factory, capacity).await;
        assert_eq!(runtime.occupancy(), occupied);

        tokio::time::timeout(
            Duration::from_secs(10),
            harness.supervisor.shutdown_all(Duration::from_secs(5)),
        )
        .await
        .expect("all admitted children retire during shutdown");
        assert_eq!(runtime.occupancy(), empty);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn operation_owned_occupancy_tracks_retirement() {
        let harness = harness(
            "occupancy-classification-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let runtime = harness.supervisor.runtime_handle();
        let occurrences =
            append_delegate_occurrences(&harness.history, "occupancy-classification-root", 2).await;

        let owned = harness
            .supervisor
            .spawn_child(spawn_request(occurrences[0].clone(), harness.operation))
            .await
            .expect("operation-owned child registers");
        wait_for_factory_starts(&harness.factory, 1).await;
        assert_eq!(
            runtime.occupancy(),
            SubagentOccupancySnapshot {
                capacity: MAX_CONCURRENT_CHILDREN,
                operation_owned: 1,
            }
        );

        let second_owned = harness
            .supervisor
            .spawn_child(spawn_request(occurrences[1].clone(), harness.operation))
            .await
            .expect("second operation-owned child registers");
        wait_for_factory_starts(&harness.factory, 2).await;
        assert_eq!(
            runtime.occupancy(),
            SubagentOccupancySnapshot {
                capacity: MAX_CONCURRENT_CHILDREN,
                operation_owned: 2,
            }
        );

        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(10),
                harness.supervisor.cancel_one(&owned.id),
            )
            .await
            .expect("owned child cancellation completes")
            .expect("owned child cancellation succeeds"),
            CancelOutcome::Cancelled
        );
        assert_eq!(
            runtime.occupancy(),
            SubagentOccupancySnapshot {
                capacity: MAX_CONCURRENT_CHILDREN,
                operation_owned: 1,
            }
        );

        tokio::time::timeout(
            Duration::from_secs(10),
            harness.supervisor.shutdown_all(Duration::from_secs(5)),
        )
        .await
        .expect("remaining operation-owned child retires during runtime shutdown");
        assert_eq!(runtime.occupancy(), SubagentOccupancySnapshot::default());
        assert_ne!(second_owned.id, owned.id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn operation_child_snapshots_filter_scope_and_wake_on_retirement() {
        let harness = harness(
            "operation-children-scope-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let prior_operation = OperationId::generate().expect("prior operation id available");
        let (prior_wake_tx, _prior_wake_rx) = mpsc::channel(8);
        let (prior_event_tx, _prior_events) = mpsc::channel(64);
        SubagentRuntimeBridge::open_operation(
            &harness.supervisor,
            prior_operation,
            None,
            prior_wake_tx,
            prior_event_tx,
        )
        .expect("prior operation opens in the same runtime");
        let occurrences =
            append_delegate_occurrences(&harness.history, "operation-children-scope-root", 3).await;

        let owned = harness
            .supervisor
            .spawn_child(spawn_request(occurrences[0].clone(), harness.operation))
            .await
            .expect("current operation spawn child registers");
        let prior = harness
            .supervisor
            .spawn_child(spawn_request(occurrences[1].clone(), prior_operation))
            .await
            .expect("prior operation spawn child registers");
        let second_owned = harness
            .supervisor
            .spawn_child(spawn_request(occurrences[2].clone(), harness.operation))
            .await
            .expect("second current operation spawn child registers");
        wait_for_factory_starts(&harness.factory, 3).await;
        assert_eq!(harness.supervisor.live_child_count(), 3);

        let current_snapshot =
            SubagentRuntimeBridge::operation_children(&harness.supervisor, harness.operation)
                .expect("current operation has a live lifecycle");
        assert_eq!(
            current_snapshot.runtime_key,
            harness.supervisor.inner.runtime_key
        );
        assert_eq!(current_snapshot.waiting.len(), 2);
        assert!(current_snapshot.waiting.contains(&owned.id));
        assert!(current_snapshot.waiting.contains(&second_owned.id));
        assert!(current_snapshot.persistence_failures.is_empty());
        assert!(!current_snapshot.waiting.contains(&prior.id));

        let prior_snapshot =
            SubagentRuntimeBridge::operation_children(&harness.supervisor, prior_operation)
                .expect("prior operation retains its own live lifecycle");
        assert_eq!(prior_snapshot.waiting, vec![prior.id.clone()]);
        assert!(!prior_snapshot.waiting.contains(&owned.id));

        let mut lifecycle = SubagentRuntimeBridge::subscribe_operation_children(
            &harness.supervisor,
            harness.operation,
        )
        .expect("current operation lifecycle subscribes");
        assert_eq!(lifecycle.snapshot, current_snapshot);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(10),
                harness.supervisor.cancel_one(&owned.id),
            )
            .await
            .expect("owned child cancellation completes")
            .expect("owned child cancellation succeeds"),
            CancelOutcome::Cancelled
        );
        tokio::time::timeout(Duration::from_secs(3), lifecycle.changed.changed())
            .await
            .expect("terminal retirement wakes the operation subscriber")
            .expect("lifecycle subscription remains open");
        let after_retirement =
            SubagentRuntimeBridge::operation_children(&harness.supervisor, harness.operation)
                .expect("current operation remains open after child retirement");
        assert_eq!(after_retirement.waiting, vec![second_owned.id.clone()]);
        assert!(after_retirement.persistence_failures.is_empty());

        tokio::time::timeout(
            Duration::from_secs(10),
            harness.supervisor.shutdown_all(Duration::from_secs(5)),
        )
        .await
        .expect("all remaining lifecycle fixtures retire during shutdown");
        assert!(matches!(
            SubagentRuntimeBridge::operation_children(&harness.supervisor, harness.operation),
            Err(ChildRunnerError::OperationFinished { operation })
                if operation == harness.operation
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_finalization_failure_retires_only_after_checkpoint_confirmation() {
        let mut harness = harness(
            "permanent-finalization-failure-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let runtime = harness.supervisor.runtime_handle();
        let accepted = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("child registers");
        tokio::time::timeout(
            Duration::from_secs(3),
            harness.factory.provider.started.notified(),
        )
        .await
        .expect("child provider begins");
        let cell = harness
            .supervisor
            .child(&accepted.id)
            .expect("child remains registered before cancellation");
        let mut lifecycle = SubagentRuntimeBridge::subscribe_operation_children(
            &harness.supervisor,
            harness.operation,
        )
        .expect("operation subscribes while its spawn child is live");
        assert_eq!(lifecycle.snapshot.waiting, vec![accepted.id.clone()]);
        let retry_permit = cell
            .commands
            .clone()
            .reserve_owned()
            .await
            .expect("retry command capacity is reserved before retirement");
        let (retry_reply, retry_response) = oneshot::channel();
        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_subagent_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test terminal persistence unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("terminal writes become unavailable");
        sqlx::query(
            "CREATE TRIGGER block_subagent_finalization_marker
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status = 'finalization_failed'
             BEGIN
                 SELECT RAISE(ABORT, 'test recovery marker unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("recovery marker becomes unavailable");

        let cancel_supervisor = harness.supervisor.clone();
        let cancel_id = accepted.id.clone();
        let cancel = tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
        wait_for_finalization_failures(&cell, MAX_FINALIZATION_ATTEMPTS).await;
        tokio::time::timeout(Duration::from_secs(3), lifecycle.changed.changed())
            .await
            .expect("entry into finalization failure wakes the operation subscriber")
            .expect("lifecycle subscription remains open");
        let failed_snapshot =
            SubagentRuntimeBridge::operation_children(&harness.supervisor, harness.operation)
                .expect("operation stays observable while its failed finalizer is retained");
        assert!(failed_snapshot.waiting.is_empty());
        assert_eq!(failed_snapshot.persistence_failures.len(), 1);
        assert_eq!(failed_snapshot.persistence_failures[0].0, accepted.id);
        assert!(!failed_snapshot.persistence_failures[0].1.is_empty());
        assert!(
            !cell.view_tx.borrow().owner_retired,
            "unconfirmed marker must retain the owner"
        );
        assert!(cell.view_tx.borrow().completion.is_none());
        assert_eq!(harness.supervisor.live_child_count(), 1);
        assert_eq!(
            runtime.occupancy(),
            SubagentOccupancySnapshot {
                capacity: MAX_CONCURRENT_CHILDREN,
                operation_owned: 1,
            }
        );
        assert!(!cancel.is_finished());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(harness.supervisor.live_child_count(), 1);
        assert_eq!(runtime.occupancy().total(), 1);

        sqlx::query("DROP TRIGGER block_subagent_finalization_marker")
            .execute(&controls)
            .await
            .expect("recovery marker becomes writable");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), cancel)
                .await
                .expect("cancel observes checkpoint retirement")
                .expect("cancel observer task joins"),
            Err(SubagentError::Persistence(_))
        ));
        tokio::time::timeout(Duration::from_secs(3), lifecycle.changed.changed())
            .await
            .expect("confirmed failed retirement wakes the operation subscriber")
            .expect("lifecycle subscription remains open");
        let retired_snapshot =
            SubagentRuntimeBridge::operation_children(&harness.supervisor, harness.operation)
                .expect("operation remains open after failed child retirement");
        assert!(retired_snapshot.waiting.is_empty());
        assert!(retired_snapshot.persistence_failures.is_empty());
        assert!(cell.view_tx.borrow().owner_retired);
        drop(retry_permit.send(ChildCommand::RetryFinalization { reply: retry_reply }));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), retry_response)
                .await
                .expect("retry observer is notified on retirement")
                .expect("owner replies to queued retry"),
            Err(SubagentError::Persistence(_))
        ));
        assert!(cell.view_tx.borrow().owner_retired);
        assert!(cell.view_tx.borrow().completion.is_none());
        assert!(harness.supervisor.child(&accepted.id).is_none());
        assert_eq!(harness.supervisor.live_child_count(), 0);
        assert_eq!(runtime.occupancy(), SubagentOccupancySnapshot::default());
        let failed_row = harness
            .history
            .get_subagent("permanent-finalization-failure-root", &accepted.id)
            .await
            .expect("checkpointed row reads")
            .expect("checkpointed row remains present");
        assert_eq!(failed_row.status, SubagentRecordStatus::FinalizationFailed);
        tokio::time::timeout(Duration::from_secs(2), cell.events.drain())
            .await
            .expect("failed-retirement relay closes and drains");
        while let Ok(event) = harness.events.try_recv() {
            assert!(!matches!(
                event,
                AgentEvent::Subagent { id, event, .. }
                    if id == accepted.id
                        && matches!(event.as_ref(), SubagentEvent::Terminal { .. })
            ));
        }

        let next_call_id = ToolCallId::from("after-permanent-failure-call");
        let next_message_id = harness
            .history
            .append_message_identified(
                "permanent-finalization-failure-root",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: next_call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("next delegation call persists");
        let next = harness
            .supervisor
            .spawn_child(spawn_request(
                ToolCallOccurrence {
                    parent_session_id: "permanent-finalization-failure-root".to_string(),
                    issuing_message_id: next_message_id,
                    call_id: next_call_id,
                },
                harness.operation,
            ))
            .await
            .expect("confirmed retirement releases capacity for new work");
        assert_ne!(next.id, accepted.id);
        assert_eq!(harness.supervisor.live_child_count(), 1);
        assert_eq!(runtime.occupancy().operation_owned, 1);
        tokio::time::timeout(
            Duration::from_secs(3),
            harness.factory.provider.started.notified(),
        )
        .await
        .expect("new child starts after capacity is released");

        sqlx::query("DROP TRIGGER block_subagent_terminal")
            .execute(&controls)
            .await
            .expect("terminal writes become available");
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                harness.supervisor.cancel_one(&next.id),
            )
            .await
            .expect("new child remains cancellable")
            .expect("new child terminal state persists"),
            CancelOutcome::Cancelled
        );
        assert_eq!(runtime.occupancy(), SubagentOccupancySnapshot::default());

        for _ in 0..2 {
            harness
                .history
                .resume(SessionSelector::Id(
                    "permanent-finalization-failure-root".to_string(),
                ))
                .await
                .expect("boot recovery resumes the root");
        }
        let recovered = harness
            .history
            .get_subagent("permanent-finalization-failure-root", &accepted.id)
            .await
            .expect("reconciled row reads")
            .expect("reconciled row remains durable");
        assert_eq!(
            recovered.status,
            SubagentRecordStatus::Terminal(TerminalStatus::Failed)
        );
        assert_eq!(
            harness
                .history
                .load_entries(&recovered.child_session_id)
                .await
                .expect("recovered child history reads")
                .iter()
                .filter(|entry| matches!(entry, HistoryEntry::TurnInterrupted { .. }))
                .count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn persistent_checkpoint_failure_pins_all_runtime_admission_slots() {
        let harness = harness(
            "persistent-checkpoint-capacity-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let runtime = harness.supervisor.runtime_handle();
        let capacity = runtime.occupancy().capacity;
        assert_eq!(capacity, 4);
        let occurrences = append_delegate_occurrences(
            &harness.history,
            "persistent-checkpoint-capacity-root",
            capacity + 1,
        )
        .await;
        let mut accepted = Vec::with_capacity(capacity);
        for occurrence in occurrences.iter().take(capacity) {
            accepted.push(
                harness
                    .supervisor
                    .spawn_child(spawn_request(occurrence.clone(), harness.operation))
                    .await
                    .expect("child registers while capacity is available"),
            );
        }
        wait_for_factory_starts(&harness.factory, capacity).await;

        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_subagent_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test terminal persistence unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("terminal writes become unavailable");
        sqlx::query(
            "CREATE TRIGGER block_subagent_finalization_marker
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status = 'finalization_failed'
             BEGIN
                 SELECT RAISE(ABORT, 'test recovery marker unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("recovery marker becomes unavailable");

        let cancellations = accepted
            .iter()
            .map(|child| {
                let supervisor = harness.supervisor.clone();
                let id = child.id.clone();
                tokio::spawn(async move { supervisor.cancel_one(&id).await })
            })
            .collect::<Vec<_>>();
        let failure_waiters = accepted
            .iter()
            .map(|child| {
                let cell = harness
                    .supervisor
                    .child(&child.id)
                    .expect("retained child stays registered");
                tokio::spawn(async move {
                    wait_for_finalization_failures(&cell, MAX_FINALIZATION_ATTEMPTS).await;
                })
            })
            .collect::<Vec<_>>();
        for waiter in failure_waiters {
            tokio::time::timeout(Duration::from_secs(6), waiter)
                .await
                .expect("all terminal attempts fail before checkpoint retry")
                .expect("finalization failure observer joins");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            runtime.occupancy(),
            SubagentOccupancySnapshot {
                capacity,
                operation_owned: capacity,
            }
        );
        for cancellation in &cancellations {
            assert!(!cancellation.is_finished());
        }
        assert!(matches!(
            harness
                .supervisor
                .spawn_child(spawn_request(
                    occurrences[capacity].clone(),
                    harness.operation,
                ))
                .await,
            Err(SubagentError::ConcurrencyLimit { live, max })
                if live == capacity && max == capacity
        ));

        sqlx::query("DROP TRIGGER block_subagent_finalization_marker")
            .execute(&controls)
            .await
            .expect("recovery marker becomes writable");
        for cancellation in cancellations {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(3), cancellation)
                    .await
                    .expect("checkpoint retry retires retained child")
                    .expect("cancellation observer task joins"),
                Err(SubagentError::Persistence(_))
            ));
        }
        assert_eq!(runtime.occupancy(), SubagentOccupancySnapshot::default());
        assert_eq!(harness.supervisor.live_child_count(), 0);
        sqlx::query("DROP TRIGGER block_subagent_terminal")
            .execute(&controls)
            .await
            .expect("terminal writes become available");
        let admitted = harness
            .supervisor
            .spawn_child(spawn_request(
                occurrences[capacity].clone(),
                harness.operation,
            ))
            .await
            .expect("a new child registers after checkpoint recovery releases capacity");
        wait_for_factory_starts(&harness.factory, capacity + 1).await;
        assert_eq!(runtime.occupancy().operation_owned, 1);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                harness.supervisor.cancel_one(&admitted.id),
            )
            .await
            .expect("post-recovery child cancellation completes")
            .expect("post-recovery child cancellation persists"),
            CancelOutcome::Cancelled
        );
        assert_eq!(runtime.occupancy(), SubagentOccupancySnapshot::default());

        let retired_id = accepted[0].id.clone();
        let retired_before = harness
            .history
            .get_subagent("persistent-checkpoint-capacity-root", &retired_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retired_before.status,
            SubagentRecordStatus::FinalizationFailed
        );
        let continuation_occurrence =
            append_delegate_occurrences(&harness.history, "persistent-checkpoint-capacity-root", 1)
                .await
                .remove(0);
        let continued = harness
            .supervisor
            .spawn_child(SpawnRequest {
                occurrence: continuation_occurrence,
                operation_id: Some(harness.operation),
                target: SpawnTarget::Continue(retired_id.clone()),
                prompt: "continue after checkpoint retirement".to_string(),
                title: None,
            })
            .await
            .expect("checkpoint-retired child can be continued after recovery");
        let continued_record = harness
            .history
            .get_subagent("persistent-checkpoint-capacity-root", &continued.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            continued_record.child_session_id,
            retired_before.child_session_id
        );
        assert_eq!(continued_record.continuation_of, Some(retired_id));
        assert_eq!(runtime.occupancy().operation_owned, 1);
        assert_eq!(
            harness
                .supervisor
                .cancel_one(&continued.id)
                .await
                .expect("continued child cancellation persists"),
            CancelOutcome::Cancelled
        );
        assert_eq!(runtime.occupancy(), SubagentOccupancySnapshot::default());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn continue_from_reconciles_stale_finalization_failed_row_after_store_recovery() {
        let harness = harness(
            "stale-continuation-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let root = "stale-continuation-root";
        let occurrences = append_delegate_occurrences(&harness.history, root, 8).await;
        let source = harness
            .history
            .register_subagent(SubagentRegistration {
                id: SubagentId::generate().unwrap(),
                child_session_id: "stale-continuation-child".to_string(),
                continuation_of: None,
                occurrence: occurrences[0].clone(),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().unwrap(),
                agent: "worker".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "initial task".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("source run registers")
            .record;
        harness
            .history
            .append_message_identified(
                &source.child_session_id,
                Message {
                    role: Role::User,
                    content: "initial task".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("source prompt persists");
        let ended_at = source.started_at + Duration::from_secs(1);
        assert_eq!(
            harness
                .history
                .finish_subagent(
                    root,
                    &source.id,
                    SubagentTerminalUpdate {
                        status: crate::history::SubagentTerminalStatus::Completed,
                        outcome: serde_json::json!({
                            "status": "completed",
                            "summary": "initial work done",
                            "changed_files": { "tracked": [], "shared": [] }
                        }),
                        input_tokens: None,
                        output_tokens: None,
                        ended_at,
                        retired_at: ended_at,
                    },
                )
                .await
                .expect("source terminal write succeeds"),
            SubagentTerminalWrite::Applied
        );
        let interrupted = harness
            .history
            .register_subagent(SubagentRegistration {
                id: SubagentId::generate().unwrap(),
                child_session_id: source.child_session_id.clone(),
                continuation_of: Some(source.id.clone()),
                occurrence: occurrences[1].clone(),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().unwrap(),
                agent: "worker".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "interrupted follow-up".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("interrupted follow-up registers")
            .record;

        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_reconciliation_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test reconciliation terminal persistence unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("reconciliation terminal writes become unavailable");

        harness
            .history
            .resume(SessionSelector::Id(root.to_string()))
            .await
            .expect("restart resume logs and retains unreconciled row");
        assert_eq!(
            harness
                .history
                .get_subagent(root, &interrupted.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::FinalizationFailed
        );

        let restarted =
            SubagentSupervisor::new(Arc::clone(&harness.history), harness.factory.clone())
                .expect("restarted supervisor builds");
        restarted
            .bind_root_session(root)
            .expect("restarted root session binds");
        let restarted_operation = OperationId::generate().unwrap();
        let (wake_tx, _wake_rx) = mpsc::channel(32);
        let (event_tx, _events) = mpsc::channel(256);
        restarted
            .open_operation(restarted_operation, None, wake_tx, event_tx)
            .expect("restarted operation opens");
        let continue_request = |occurrence: ToolCallOccurrence| SpawnRequest {
            occurrence,
            operation_id: Some(restarted_operation),
            target: SpawnTarget::Continue(source.id.clone()),
            prompt: "follow up after restart".to_string(),
            title: None,
        };

        assert!(matches!(
            restarted
                .spawn_child(continue_request(occurrences[2].clone()))
                .await,
            Err(SubagentError::Persistence(_))
        ));
        wait_for_live_child_count(&restarted, 0).await;
        assert_eq!(restarted.runtime_handle().occupancy().total(), 0);
        assert_eq!(
            harness
                .history
                .get_subagent(root, &interrupted.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::FinalizationFailed
        );

        sqlx::query("DROP TRIGGER block_reconciliation_terminal")
            .execute(&controls)
            .await
            .expect("store terminal writes recover");
        let accepted = restarted
            .spawn_child(continue_request(occurrences[3].clone()))
            .await
            .expect("continue_from reconciles stale row once store recovers");
        assert_eq!(
            harness
                .history
                .get_subagent(root, &interrupted.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::Terminal(TerminalStatus::Failed)
        );
        let active_record = harness
            .history
            .get_subagent(root, &accepted.id)
            .await
            .unwrap()
            .expect("continued row persists");
        assert_eq!(active_record.child_session_id, source.child_session_id);
        assert_eq!(active_record.continuation_of, Some(interrupted.id.clone()));
        assert_eq!(
            harness
                .history
                .load_entries(&source.child_session_id)
                .await
                .expect("continued child history loads")
                .iter()
                .filter(|entry| matches!(entry, HistoryEntry::TurnInterrupted { .. }))
                .count(),
            1
        );

        assert!(matches!(
            restarted
                .spawn_child(continue_request(occurrences[4].clone()))
                .await,
            Err(SubagentError::ContinuationInProgress(id)) if id == accepted.id
        ));
        wait_for_live_child_count(&restarted, 1).await;
        assert_eq!(restarted.runtime_handle().occupancy().total(), 1);
        assert_eq!(
            restarted
                .cancel_one(&accepted.id)
                .await
                .expect("continued child cancellation persists"),
            CancelOutcome::Cancelled
        );
        assert_eq!(restarted.runtime_handle().occupancy().total(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn continue_from_does_not_reconcile_a_live_finalization_failed_owner() {
        let harness = harness(
            "live-finalizing-owner-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let root = "live-finalizing-owner-root";
        let source = harness
            .history
            .register_subagent(SubagentRegistration {
                id: SubagentId::generate().unwrap(),
                child_session_id: "live-finalizing-child".to_string(),
                continuation_of: None,
                occurrence: append_delegate_occurrences(&harness.history, root, 1)
                    .await
                    .remove(0),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().unwrap(),
                agent: "worker".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "initial task".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("source run registers")
            .record;
        let ended_at = source.started_at + Duration::from_secs(1);
        harness
            .history
            .finish_subagent(
                root,
                &source.id,
                SubagentTerminalUpdate {
                    status: crate::history::SubagentTerminalStatus::Completed,
                    outcome: serde_json::json!({
                        "status": "completed",
                        "summary": "initial work done",
                        "changed_files": { "tracked": [], "shared": [] }
                    }),
                    input_tokens: None,
                    output_tokens: None,
                    ended_at,
                    retired_at: ended_at,
                },
            )
            .await
            .expect("source terminal write succeeds");

        let mut request = spawn_request(harness.occurrence.clone(), harness.operation);
        request.target = SpawnTarget::Continue(source.id.clone());
        let follow_up = harness
            .supervisor
            .spawn_child(request)
            .await
            .expect("follow-up run registers");
        wait_for_factory_starts(&harness.factory, 1).await;
        let cell = harness.supervisor.child(&follow_up.id).unwrap();

        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_live_owner_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test live owner terminal unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("terminal writes become unavailable");

        let cancel_supervisor = harness.supervisor.clone();
        let cancel_id = follow_up.id.clone();
        let cancellation =
            tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = harness
                    .history
                    .get_subagent(root, &follow_up.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status;
                if status == SubagentRecordStatus::FinalizationFailed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("live follow-up enters finalization_failed retry state");
        assert!(!cell.view_tx.borrow().owner_retired);

        let mut concurrent = spawn_request(
            append_delegate_occurrences(&harness.history, root, 1)
                .await
                .remove(0),
            harness.operation,
        );
        concurrent.target = SpawnTarget::Continue(source.id.clone());
        assert!(matches!(
            harness.supervisor.spawn_child(concurrent).await,
            Err(SubagentError::ContinuationInProgress(id)) if id == follow_up.id
        ));
        assert_eq!(
            harness
                .history
                .get_subagent(root, &follow_up.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::FinalizationFailed
        );
        assert!(!cell.view_tx.borrow().owner_retired);

        sqlx::query("DROP TRIGGER block_live_owner_terminal")
            .execute(&controls)
            .await
            .expect("terminal writes recover");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), cancellation)
                .await
                .expect("live owner finishes on its own retry")
                .expect("cancellation observer task joins"),
            Ok(CancelOutcome::Cancelled)
        ));
        assert_eq!(harness.supervisor.live_child_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn continue_from_does_not_reconcile_another_live_supervisors_finalizing_owner() {
        let harness = harness(
            "cross-supervisor-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let root = "cross-supervisor-root";
        let occurrences = append_delegate_occurrences(&harness.history, root, 6).await;
        let source = harness
            .history
            .register_subagent(SubagentRegistration {
                id: SubagentId::generate().unwrap(),
                child_session_id: "cross-supervisor-child".to_string(),
                continuation_of: None,
                occurrence: occurrences[0].clone(),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().unwrap(),
                agent: "worker".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "initial task".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("source run registers")
            .record;
        let ended_at = source.started_at + Duration::from_secs(1);
        harness
            .history
            .finish_subagent(
                root,
                &source.id,
                SubagentTerminalUpdate {
                    status: crate::history::SubagentTerminalStatus::Completed,
                    outcome: serde_json::json!({
                        "status": "completed",
                        "summary": "initial work done",
                        "changed_files": { "tracked": [], "shared": [] }
                    }),
                    input_tokens: None,
                    output_tokens: None,
                    ended_at,
                    retired_at: ended_at,
                },
            )
            .await
            .expect("source terminal write succeeds");

        let mut request = spawn_request(occurrences[1].clone(), harness.operation);
        request.target = SpawnTarget::Continue(source.id.clone());
        let follow_up = harness
            .supervisor
            .spawn_child(request)
            .await
            .expect("follow-up registers on first supervisor");
        wait_for_factory_starts(&harness.factory, 1).await;
        let cell = harness.supervisor.child(&follow_up.id).unwrap();

        let other = SubagentSupervisor::new(Arc::clone(&harness.history), harness.factory.clone())
            .expect("second live supervisor builds");
        other
            .bind_root_session(root)
            .expect("second supervisor binds root");
        let other_operation = OperationId::generate().unwrap();
        let (wake_tx, _wake_rx) = mpsc::channel(32);
        let (event_tx, _events) = mpsc::channel(256);
        other
            .open_operation(other_operation, None, wake_tx, event_tx)
            .expect("second supervisor operation opens");

        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_cross_supervisor_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test cross supervisor terminal unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("terminal writes become unavailable");

        let cancel_supervisor = harness.supervisor.clone();
        let cancel_id = follow_up.id.clone();
        let cancellation =
            tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = harness
                    .history
                    .get_subagent(root, &follow_up.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status;
                if status == SubagentRecordStatus::FinalizationFailed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("first supervisor owner enters finalization retry");

        let mut from_ancestor = spawn_request(occurrences[2].clone(), other_operation);
        from_ancestor.target = SpawnTarget::Continue(source.id.clone());
        assert!(matches!(
            other.spawn_child(from_ancestor).await,
            Err(SubagentError::ContinuationInProgress(id)) if id == follow_up.id
        ));

        let mut from_failed_row = spawn_request(occurrences[3].clone(), other_operation);
        from_failed_row.target = SpawnTarget::Continue(follow_up.id.clone());
        assert!(matches!(
            other.spawn_child(from_failed_row).await,
            Err(SubagentError::ContinuationInProgress(id)) if id == follow_up.id
        ));

        wait_for_live_child_count(&other, 0).await;
        assert_eq!(other.live_child_count(), 0);
        assert_eq!(
            harness
                .history
                .get_subagent(root, &follow_up.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            SubagentRecordStatus::FinalizationFailed
        );
        assert!(!cell.view_tx.borrow().owner_retired);

        sqlx::query("DROP TRIGGER block_cross_supervisor_terminal")
            .execute(&controls)
            .await
            .expect("terminal writes recover");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), cancellation)
                .await
                .expect("first supervisor owner finishes on its own retry")
                .expect("cancellation observer task joins"),
            Ok(CancelOutcome::Cancelled)
        ));
        assert_eq!(harness.supervisor.live_child_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deterministic_finalization_error_caps_terminal_attempts_and_retires_on_checkpoint() {
        let mut harness = harness(
            "deterministic-finalization-error-root",
            ProviderMode::UnrepresentableUsage,
            ToolRegistry::new(),
            None,
        )
        .await;
        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_subagent_finalization_marker
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status = 'finalization_failed'
             BEGIN
                 SELECT RAISE(ABORT, 'test recovery marker unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("recovery marker becomes unavailable");

        let accepted = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("child registers");
        tokio::time::timeout(
            Duration::from_secs(3),
            harness.factory.provider.started.notified(),
        )
        .await
        .expect("child provider begins");
        let cell = harness
            .supervisor
            .child(&accepted.id)
            .expect("finalizing child remains registered");
        wait_for_finalization_failures(&cell, MAX_FINALIZATION_ATTEMPTS).await;

        let failure = match cell.view_tx.borrow().cleanup.as_ref() {
            Some(ChildCleanupOutcome::FinalizationFailed(source)) => Arc::clone(source),
            _ => panic!("deterministic terminal failure remains visible"),
        };
        let crate::history::HistoryError::InvalidSubagentRecord { detail, .. } = failure.as_ref()
        else {
            panic!("provider usage failure remains a typed history error")
        };
        let expected_detail = if crate::tools::subagent::MAX_OUTCOME_BYTES == 1 {
            "could not encode bounded terminal outcome"
        } else {
            "input token count exceeds SQLite's integer range"
        };
        assert!(detail.contains(expected_detail), "actual failure: {detail}");

        tokio::time::sleep(FINALIZATION_RETRY_MAX + Duration::from_millis(100)).await;
        let current = cell.view_tx.borrow().clone();
        let Some(ChildCleanupOutcome::FinalizationFailed(current_failure)) = current.cleanup else {
            panic!("checkpoint retries retain the original terminal failure")
        };
        assert!(
            Arc::ptr_eq(&failure, &current_failure),
            "checkpoint retry must not run terminal finalization after the cap"
        );
        assert!(!current.owner_retired);
        assert!(current.completion.is_none());
        assert!(harness.supervisor.child(&accepted.id).is_some());
        assert_eq!(harness.supervisor.live_child_count(), 1);

        sqlx::query("DROP TRIGGER block_subagent_finalization_marker")
            .execute(&controls)
            .await
            .expect("recovery marker becomes writable");
        let mut view = cell.view_tx.subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if view.borrow_and_update().owner_retired {
                    return;
                }
                view.changed()
                    .await
                    .expect("finalization owner remains observable");
            }
        })
        .await
        .expect("confirmed checkpoint retires the failed owner");
        assert!(harness.supervisor.child(&accepted.id).is_none());
        assert_eq!(harness.supervisor.live_child_count(), 0);
        assert!(cell.view_tx.borrow().completion.is_none());
        let record = harness
            .history
            .get_subagent("deterministic-finalization-error-root", &accepted.id)
            .await
            .expect("checkpointed row reads")
            .expect("checkpointed row remains durable");
        assert_eq!(record.status, SubagentRecordStatus::FinalizationFailed);
        tokio::time::timeout(Duration::from_secs(2), cell.events.drain())
            .await
            .expect("failed-retirement relay closes and drains");
        while let Ok(event) = harness.events.try_recv() {
            assert!(!matches!(
                event,
                AgentEvent::Subagent { id, event, .. }
                    if id == accepted.id
                        && matches!(event.as_ref(), SubagentEvent::Terminal { .. })
            ));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_finalization_retries_after_sqlite_recovers_without_shutdown() {
        let mut harness = harness(
            "retained-finalization-retry-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let accepted = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("child registers");
        tokio::time::timeout(
            Duration::from_secs(3),
            harness.factory.provider.started.notified(),
        )
        .await
        .expect("child provider begins");
        let cell = harness
            .supervisor
            .child(&accepted.id)
            .expect("retained child remains registered");
        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query(
            "CREATE TRIGGER block_subagent_terminal
             BEFORE UPDATE OF status ON subagents
             WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
             BEGIN
                 SELECT RAISE(ABORT, 'test finalization unavailable');
             END",
        )
        .execute(&controls)
        .await
        .expect("test trigger blocks terminal writes");

        let cancel_supervisor = harness.supervisor.clone();
        let cancel_id = accepted.id.clone();
        let cancel = tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
        let mut view_rx = cell.view_tx.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let view = view_rx.borrow_and_update().clone();
                if matches!(
                    view.cleanup,
                    Some(ChildCleanupOutcome::FinalizationFailed(_))
                ) {
                    break;
                }
                view_rx
                    .changed()
                    .await
                    .expect("retained child view remains available");
            }
        })
        .await
        .expect("failed terminal write remains owned for autonomous retry");
        assert!(cell.view_tx.borrow().completion.is_none());
        assert_eq!(harness.supervisor.live_child_count(), 1);
        let failed_row = harness
            .history
            .get_subagent("retained-finalization-retry-root", &accepted.id)
            .await
            .expect("failed row reads")
            .expect("failed row remains durable");
        assert!(matches!(
            failed_row.status,
            SubagentRecordStatus::FinalizationFailed
        ));

        let (reply, response) = oneshot::channel();
        cell.commands
            .send(ChildCommand::Send {
                request_id: SteerId::from("during-finalization-retry"),
                text: "too late".to_string(),
                reply,
            })
            .await
            .expect("retained owner accepts commands during backoff");
        let response = tokio::time::timeout(Duration::from_millis(500), response)
            .await
            .expect("command receives a prompt stopping result")
            .expect("retained owner sends its command result");
        assert!(matches!(
            response,
            Err(SubagentError::SubagentStopping(id)) if id == accepted.id
        ));

        sqlx::query("DROP TRIGGER block_subagent_terminal")
            .execute(&controls)
            .await
            .expect("SQLite control restores terminal writes");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cancel)
                .await
                .expect("autonomous retry completes without shutdown")
                .expect("cancel observer task joins")
                .expect("cancellation reaches durable terminal state"),
            CancelOutcome::Cancelled
        );
        let terminal = wait_for_terminal(&mut harness.events, &accepted.id).await;
        assert!(matches!(
            terminal.as_ref(),
            SubagentEvent::Terminal { outcome, .. }
                if outcome.status == TerminalStatus::Cancelled
        ));
        cell.events.drain().await;
        while let Ok(event) = harness.events.try_recv() {
            assert!(!matches!(
                event,
                AgentEvent::Subagent { id, event, .. }
                    if id == accepted.id
                        && matches!(event.as_ref(), SubagentEvent::Terminal { .. })
            ));
        }
        assert!(cell.view_tx.borrow().completion.is_some());
        assert_eq!(harness.supervisor.live_child_count(), 0);
        let row = harness
            .history
            .get_subagent("retained-finalization-retry-root", &accepted.id)
            .await
            .expect("terminal row reads")
            .expect("terminal row remains durable");
        assert_eq!(
            row.status,
            SubagentRecordStatus::Terminal(TerminalStatus::Cancelled)
        );
        assert_eq!(
            harness
                .history
                .load_entries(&row.child_session_id)
                .await
                .expect("interrupted child history reads")
                .iter()
                .filter(|entry| matches!(entry, HistoryEntry::TurnInterrupted { .. }))
                .count(),
            1
        );

        let next_call_id = ToolCallId::from("after-retry-call");
        let next_message_id = harness
            .history
            .append_message_identified(
                "retained-finalization-retry-root",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: next_call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("next root delegation call persists");
        let next = harness
            .supervisor
            .spawn_child(spawn_request(
                ToolCallOccurrence {
                    parent_session_id: "retained-finalization-retry-root".to_string(),
                    issuing_message_id: next_message_id,
                    call_id: next_call_id,
                },
                harness.operation,
            ))
            .await
            .expect("recovered capacity admits another child");
        assert_ne!(next.id, accepted.id);
        assert_eq!(harness.supervisor.live_child_count(), 1);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                harness.supervisor.cancel_one(&next.id),
            )
            .await
            .expect("second child cancellation completes")
            .expect("second child cancellation reaches durable terminal state"),
            CancelOutcome::Cancelled
        );
    }

    #[tokio::test]
    async fn page_status_preserves_bad_ordinal_slots_and_advances_signed_cursor() {
        let harness = harness(
            "raw-status-page-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let first_id = SubagentId::generate().expect("first subagent id generates");
        harness
            .history
            .register_subagent(SubagentRegistration {
                id: first_id.clone(),
                child_session_id: format!("subagent-{first_id}"),
                continuation_of: None,
                occurrence: harness.occurrence.clone(),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "first".to_string(),
                title: "first".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("first child row registers");
        let second_call_id = ToolCallId::from("raw-status-second-call");
        let second_message_id = harness
            .history
            .append_message_identified(
                "raw-status-page-root",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: second_call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("second root call persists");
        let second_id = SubagentId::generate().expect("second subagent id generates");
        harness
            .history
            .register_subagent(SubagentRegistration {
                id: second_id.clone(),
                child_session_id: format!("subagent-{second_id}"),
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: "raw-status-page-root".to_string(),
                    issuing_message_id: second_message_id,
                    call_id: second_call_id,
                },
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "second".to_string(),
                title: "second".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("second child row registers");

        let db_path = harness._workspace.path().join("history.sqlite");
        let controls = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_path)
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens");
        sqlx::query("UPDATE subagents SET id = 'invalid-id', ordinal = -7 WHERE id = ?")
            .bind(first_id.as_str())
            .execute(&controls)
            .await
            .expect("test corrupts the first page identity and ordinal");

        let first_page = harness
            .supervisor
            .status(StatusScope::Page {
                cursor: None,
                limit: Some(1),
            })
            .await
            .expect("page status preserves row-level failures");
        assert!(first_page.ordered_ids.is_empty());
        assert!(first_page.failed.is_empty());
        assert_eq!(first_page.failed_rows.len(), 1);
        assert_eq!(first_page.failed_rows[0].0, -7);
        assert!(first_page.subagents.is_empty());
        let cursor = first_page
            .next_cursor
            .expect("page cursor advances over the invalid slot");
        assert!(matches!(
            parse_cursor("raw-status-page-root", &cursor),
            Ok((Some(-7), Some(2)))
        ));

        let second_page = harness
            .supervisor
            .status(StatusScope::Page {
                cursor: Some(cursor),
                limit: Some(1),
            })
            .await
            .expect("signed cursor resumes after the invalid slot");
        assert_eq!(second_page.ordered_ids, vec![second_id.clone()]);
        assert_eq!(second_page.subagents.len(), 1);
        assert_eq!(second_page.subagents[0].id, second_id);
        assert!(second_page.failed_rows.is_empty());
        assert!(second_page.next_cursor.is_none());
    }

    // Drives the registry rather than `supervisor.status` because the defect was
    // in neither: the supervisor produced a cursor the tool layer's outbound
    // validator rejected, failing the whole call. Both sides were green.
    #[tokio::test]
    async fn a_paged_status_cursor_survives_the_tool_layer_and_is_accepted_back() {
        let harness = harness(
            "status-cursor-seam-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let first_id = SubagentId::generate().expect("first subagent id generates");
        harness
            .history
            .register_subagent(SubagentRegistration {
                id: first_id.clone(),
                child_session_id: format!("subagent-{first_id}"),
                continuation_of: None,
                occurrence: harness.occurrence.clone(),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "first".to_string(),
                title: "first".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("first child row registers");
        let second_call_id = ToolCallId::from("status-cursor-seam-second-call");
        let second_message_id = harness
            .history
            .append_message_identified(
                "status-cursor-seam-root",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: second_call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("second root call persists");
        let second_id = SubagentId::generate().expect("second subagent id generates");
        harness
            .history
            .register_subagent(SubagentRegistration {
                id: second_id.clone(),
                child_session_id: format!("subagent-{second_id}"),
                continuation_of: None,
                occurrence: ToolCallOccurrence {
                    parent_session_id: "status-cursor-seam-root".to_string(),
                    issuing_message_id: second_message_id,
                    call_id: second_call_id,
                },
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "second".to_string(),
                title: "second".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("second child row registers");

        let mut registry = ToolRegistry::new();
        crate::tools::subagent::register_tools(
            &mut registry,
            harness.supervisor.host(),
            crate::tools::subagent::DelegationCapability::full(),
        );
        let workspace = tempfile::tempdir().expect("tool execution root is created");
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let status_call = |args: serde_json::Value| ToolCall {
            id: ToolCallId::from("status-cursor-seam-call"),
            name: "subagent_status".to_string(),
            args: args.to_string().into(),
        };

        let first = registry
            .execute_call(
                &status_call(serde_json::json!({ "limit": 1 })),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .expect("a paged status call returns its page");
        let first: serde_json::Value =
            serde_json::from_str(&first.content).expect("status output is JSON");
        let cursor = first["next_cursor"]
            .as_str()
            .expect("a page with a sibling remaining carries a continuation")
            .to_string();

        let second = registry
            .execute_call(
                &status_call(serde_json::json!({ "cursor": cursor, "limit": 1 })),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .expect("the tool layer accepts the cursor it just returned");
        let second: serde_json::Value =
            serde_json::from_str(&second.content).expect("resumed status output is JSON");
        let resumed = second["subagents"]
            .as_array()
            .expect("the resumed page lists its subagents");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["id"], second_id.as_str());
        assert!(second["next_cursor"].is_null());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_operation_while_factory_is_delayed_prevents_seed_provider_work() {
        let gate = Arc::new(StartGate::new());
        let mut harness = harness(
            "registration-close-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            Some(Arc::clone(&gate)),
        )
        .await;
        let spawn_supervisor = harness.supervisor.clone();
        let occurrence = harness.occurrence.clone();
        let operation = harness.operation;
        let spawn = tokio::spawn(async move {
            spawn_supervisor
                .spawn_child(spawn_request(occurrence, operation))
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .expect("factory entered after durable registration");
        let id = harness
            .history
            .get_subagent_by_occurrence(&harness.occurrence)
            .await
            .expect("registration lookup succeeds")
            .expect("starting placeholder is durable")
            .id;
        let cell = harness
            .supervisor
            .child(&id)
            .expect("retained starting cell remains registered");

        let cleanup_supervisor = harness.supervisor.clone();
        let cleanup =
            tokio::spawn(async move { cleanup_supervisor.close_operation(operation).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut intent = cell.intent_tx.subscribe();
            loop {
                if intent
                    .borrow_and_update()
                    .is_some_and(|intent| intent.cancelled)
                {
                    break;
                }
                intent
                    .changed()
                    .await
                    .expect("retained intent remains available");
            }
        })
        .await
        .expect("operation close claims cancellation before factory release");
        assert!(
            cell.activity_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(ChildActivitySink::is_admission_closed)
        );
        gate.release.notify_one();
        cleanup.await.expect("cleanup owner task joins");
        let accepted = tokio::time::timeout(Duration::from_secs(3), spawn)
            .await
            .expect("original spawn caller settles")
            .expect("spawn task joins")
            .expect("admitted child returns its accepted identity");
        assert_eq!(accepted.id, id);
        wait_for_terminal(&mut harness.events, &id).await;
        assert_eq!(harness.factory.provider.calls.load(Ordering::Relaxed), 0);
        let row = harness
            .history
            .get_subagent("registration-close-root", &id)
            .await
            .expect("terminal record reads")
            .expect("child row remains durable");
        assert!(matches!(
            row.status,
            SubagentRecordStatus::Terminal(TerminalStatus::Cancelled)
        ));
        assert!(harness.supervisor.child(&id).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tracked_mutation_keeps_child_slot_and_terminal_until_side_effect_settles() {
        let relative_path = "mutation-committed.txt";
        let (release_tx, release_rx) = std_mpsc::channel();
        let mut release_guard = MutationReleaseGuard(Some(release_tx));
        let mutation_started = Arc::new(Notify::new());
        let mut tools = ToolRegistry::new();
        tools.add(Arc::new(TrackedMutationTool {
            started: Arc::clone(&mutation_started),
            release: Arc::new(Mutex::new(release_rx)),
            relative_path: relative_path.to_string(),
        }));
        let mut harness = harness(
            "tracked-mutation-root",
            ProviderMode::MutationThenComplete,
            tools,
            None,
        )
        .await;
        let accepted = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("tracked child starts");
        tokio::time::timeout(Duration::from_secs(3), mutation_started.notified())
            .await
            .expect("tracked worker is admitted");
        let cell = harness
            .supervisor
            .child(&accepted.id)
            .expect("child remains owned while mutation runs");
        let output = harness._workspace.path().join(relative_path);
        let mut view = cell.view_tx.subscribe();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let current = view.borrow_and_update().clone();
                if matches!(
                    current.cleanup,
                    Some(ChildCleanupOutcome::Incomplete(
                        CleanupIncompleteReason::MutationsStillRunning
                    ))
                ) {
                    break;
                }
                view.changed()
                    .await
                    .expect("retained child view stays subscribed");
            }
        })
        .await
        .expect("fixed mutation grace reports an incomplete retained child");
        assert!(cell.view_tx.borrow().completion.is_none());
        assert!(harness.supervisor.child(&accepted.id).is_some());
        assert!(!output.exists());
        assert!(matches!(
            harness.supervisor.result(&accepted.id).await,
            Ok(None)
        ));
        assert!(matches!(
            harness
                .supervisor
                .send_message(&accepted.id, "do more work".to_string())
                .await,
            Err(SubagentError::SubagentStopping(id)) if id == accepted.id
        ));
        let status = harness
            .supervisor
            .status(StatusScope::Ids {
                ids: vec![accepted.id.clone()],
            })
            .await
            .expect("host status reads the retained cell");
        assert!(matches!(
            status.subagents.first().map(|snapshot| &snapshot.status),
            Some(SubagentStatus::Cancelling)
        ));
        assert_eq!(harness.supervisor.live_child_count(), 1);
        let drain = harness
            .supervisor
            .drain_retained(Duration::from_millis(20))
            .await;
        assert!(
            drain
                .mutations
                .iter()
                .any(|(id, state)| { id == &accepted.id && *state == MutationDrain::StillRunning })
        );
        assert!(cell.view_tx.borrow().completion.is_none());

        release_guard
            .release()
            .expect("worker remains blocked until released");
        let terminal = wait_for_terminal(&mut harness.events, &accepted.id).await;
        assert!(matches!(terminal.as_ref(), SubagentEvent::Terminal { .. }));
        cell.events.drain().await;
        assert_eq!(
            std::fs::read(&output).expect("mutation side effect persists"),
            b"mutation committed"
        );
        assert!(cell.view_tx.borrow().completion.is_some());
        assert!(harness.supervisor.child(&accepted.id).is_none());
        let row = harness
            .history
            .get_subagent("tracked-mutation-root", &accepted.id)
            .await
            .expect("terminal record reads")
            .expect("terminal row remains durable");
        assert!(matches!(
            row.status,
            SubagentRecordStatus::Terminal(TerminalStatus::Completed)
        ));
        let outcome: SubagentOutcome =
            serde_json::from_value(row.outcome.expect("completed child persists its report"))
                .expect("child report decodes");
        assert_eq!(outcome.changed_files.tracked, vec![relative_path]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selected_cancel_joins_natural_finalization_and_usage_is_durable() {
        let harness = harness(
            "natural-finalization-cancel-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let id = SubagentId::generate().expect("subagent id generates");
        let (root_tx, mut root_rx) = mpsc::channel(8);
        let (cell, command_rx) = lifecycle_cell(
            id.clone(),
            harness.occurrence.clone(),
            harness.operation,
            root_tx,
        );
        harness
            .history
            .register_subagent(SubagentRegistration {
                id: cell.id.clone(),
                child_session_id: cell.child_session_id.clone(),
                continuation_of: None,
                occurrence: cell.occurrence.clone(),
                operation_id: Some(harness.operation.to_string()),
                runtime_key: RuntimeKey::generate().expect("runtime key generates"),
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "run child".to_string(),
                title: "worker".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("child row registers");
        let intent = FinalizationIntent {
            claimed_at: Instant::now(),
            cancelled: false,
            forced_kill: false,
        };
        cell.intent_tx.send_replace(Some(intent));
        harness
            .supervisor
            .lock()
            .children
            .insert(id.clone(), Arc::clone(&cell));

        let cancel_supervisor = harness.supervisor.clone();
        let cancel_id = id.clone();
        let cancel = tokio::spawn(async move { cancel_supervisor.cancel_one(&cancel_id).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !cell
                    .cancel_replies
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("selected cancellation joins the claimed finalizer");

        let weak_supervisor = Arc::downgrade(&harness.supervisor.inner);
        let proposal = ChildTerminalProposal {
            cause: ChildTerminalCause::Completed,
            assistant_text: "done".to_string(),
            usage: BudgetUsage {
                reported_input_tokens: 11,
                reported_output_tokens: 7,
                ..BudgetUsage::default()
            },
        };
        finalize_retained_child(
            FinalizationContext {
                weak_supervisor: &weak_supervisor,
                cell: &cell,
                history: &harness.history,
                activity: &harness.supervisor.inner.activity,
                ledger: None,
                write_capability: WriteCapability::ReadOnly,
                proposal: Some(proposal),
                usage: BudgetUsage {
                    reported_input_tokens: 9,
                    reported_output_tokens: 4,
                    ..BudgetUsage::default()
                },
                intent: Some(intent),
                cleanup: None,
                event_forwarder: None,
            },
            command_rx,
        )
        .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), cancel)
                .await
                .expect("selected cancellation observes finalization")
                .expect("cancel task joins")
                .expect("natural terminal state is not reported as stopping"),
            CancelOutcome::AlreadyFinished
        );

        cell.events.drain().await;
        let mut terminal_events = 0;
        while let Ok(event) = root_rx.try_recv() {
            if let AgentEvent::Subagent {
                id: event_id,
                event,
                ..
            } = event
                && event_id == id
                && let SubagentEvent::Terminal { usage, .. } = event.as_ref()
            {
                terminal_events += 1;
                assert_eq!(usage.reported_input_tokens, 11);
                assert_eq!(usage.reported_output_tokens, 7);
            }
        }
        assert_eq!(terminal_events, 1);
        let row = harness
            .history
            .get_subagent("natural-finalization-cancel-root", &id)
            .await
            .expect("terminal row reads")
            .expect("terminal row remains durable");
        assert_eq!(
            row.status,
            SubagentRecordStatus::Terminal(TerminalStatus::Completed)
        );
        assert_eq!(row.input_tokens, Some(11));
        assert_eq!(row.output_tokens, Some(7));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_callers_share_the_retained_owner_after_one_caller_aborts() {
        let mut harness = harness(
            "cancel-owner-race-root",
            ProviderMode::Wait,
            ToolRegistry::new(),
            None,
        )
        .await;
        let accepted = harness
            .supervisor
            .spawn_child(spawn_request(harness.occurrence.clone(), harness.operation))
            .await
            .expect("child registers");
        tokio::time::timeout(
            Duration::from_secs(3),
            harness.factory.provider.started.notified(),
        )
        .await
        .expect("child provider begins");

        let first_supervisor = harness.supervisor.clone();
        let first_id = accepted.id.clone();
        let first = tokio::spawn(async move { first_supervisor.cancel_one(&first_id).await });
        let cell = harness
            .supervisor
            .child(&accepted.id)
            .expect("child stays retained during cancellation");
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut intent = cell.intent_tx.subscribe();
            loop {
                if intent
                    .borrow_and_update()
                    .is_some_and(|intent| intent.cancelled)
                {
                    break;
                }
                intent.changed().await.expect("owner remains alive");
            }
        })
        .await
        .expect("first cancellation claims the owner cell");
        let second_supervisor = harness.supervisor.clone();
        let second_id = accepted.id.clone();
        let second = tokio::spawn(async move { second_supervisor.cancel_one(&second_id).await });
        let cleanup_supervisor = harness.supervisor.clone();
        let cleanup_operation = harness.operation;
        let operation_cleanup =
            tokio::spawn(
                async move { cleanup_supervisor.close_operation(cleanup_operation).await },
            );
        first.abort();
        assert!(
            first
                .await
                .expect_err("caller future is deliberately dropped")
                .is_cancelled()
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), second)
                .await
                .expect("other cancellation caller observes owner completion")
                .expect("second cancellation caller joins")
                .expect("shared owner completes cancellation"),
            CancelOutcome::Cancelled
        );
        let operation_cleanup = tokio::time::timeout(Duration::from_secs(5), operation_cleanup)
            .await
            .expect("operation cleanup observes the same owner")
            .expect("operation cleanup task joins");
        assert!(
            operation_cleanup
                .children
                .iter()
                .any(|child| child.id == accepted.id)
        );
        wait_for_terminal(&mut harness.events, &accepted.id).await;
        cell.events.drain().await;
        let row = harness
            .history
            .get_subagent("cancel-owner-race-root", &accepted.id)
            .await
            .expect("terminal record reads")
            .expect("child remains durable after retirement");
        assert!(matches!(
            row.status,
            SubagentRecordStatus::Terminal(TerminalStatus::Cancelled)
        ));
        assert!(harness.supervisor.child(&accepted.id).is_none());
        assert_eq!(harness.factory.provider.calls.load(Ordering::Relaxed), 1);
        let mut terminal_count = 1;
        while let Ok(event) = harness.events.try_recv() {
            if matches!(event, AgentEvent::Subagent { id, event, .. }
                if id == accepted.id && matches!(event.as_ref(), SubagentEvent::Terminal { .. }))
            {
                terminal_count += 1;
            }
        }
        assert_eq!(terminal_count, 1);
    }
}
