//! Source-clock accounting for one parent operation and the children it waits on.
//!
//! Activity changes are timestamped under one shared lock. The rendering event
//! stream is deliberately downstream of this authority: a slow frontend cannot
//! change how much work the operation has consumed.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use tokio::{sync::mpsc, time::Instant};

use crate::{
    agent::{AgentInput, BudgetUsage, budget::SharedTokenCeiling},
    history::ToolCallOccurrence,
    identity::{OperationId, SubagentId},
    providers::ToolCallId,
};

use super::super::child::ChildActivitySink;
use super::ChildActivityState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootActivityState {
    Working,
    WaitingChildren,
    WaitingApproval,
    Inactive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OperationActivitySnapshot {
    pub(crate) revision: u64,
    pub(crate) elapsed: Duration,
    pub(crate) active: bool,
    pub(crate) child_usage: BudgetUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivitySubscriptionError {
    OperationFinished,
    WrongRootSession,
    WaiterIdExhausted,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OccurrenceKey {
    session_id: String,
    message_id: i64,
    call_id: ToolCallId,
}

impl From<&ToolCallOccurrence> for OccurrenceKey {
    fn from(occurrence: &ToolCallOccurrence) -> Self {
        Self {
            session_id: occurrence.parent_session_id.clone(),
            message_id: occurrence.issuing_message_id.as_i64(),
            call_id: occurrence.call_id.clone(),
        }
    }
}

#[derive(Debug)]
struct ChildActivity {
    owner: Option<OperationId>,
    state: ChildActivityState,
}

#[derive(Debug)]
struct OperationActivity {
    root_session_id: Option<String>,
    root_state: RootActivityState,
    active_tool_calls: HashSet<OccurrenceKey>,
    waiters: HashMap<OccurrenceKey, HashMap<u64, WaiterSubscription>>,
    owned_children: HashSet<SubagentId>,
    child_states: HashMap<SubagentId, ChildActivityState>,
    child_usage: HashMap<SubagentId, BudgetUsage>,
    accumulated: Duration,
    active_since: Option<Instant>,
    revision: u64,
    wake_pending: bool,
    wake_closed: bool,
    wake_tx: mpsc::Sender<AgentInput>,
    // The runner owns a copy for charging. Retaining this copy here ties the
    // shared ceiling's lifetime to the operation authority, not to a tool task.
    _ceiling: Option<SharedTokenCeiling>,
}

#[derive(Debug)]
struct WaiterSubscription {
    dependencies: HashSet<SubagentId>,
    waiting: bool,
}

#[derive(Debug, Default)]
struct ActivityState {
    next_waiter_id: u64,
    root_session_id: Option<String>,
    operations: HashMap<OperationId, OperationActivity>,
    children: HashMap<SubagentId, ChildActivity>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ActivityAuthority {
    state: Arc<Mutex<ActivityState>>,
}

impl ActivityAuthority {
    pub(crate) fn open_operation(
        &self,
        operation: OperationId,
        ceiling: Option<SharedTokenCeiling>,
        wake_tx: mpsc::Sender<AgentInput>,
    ) -> OperationActivityHandle {
        let mut state = self.lock();
        let root_session_id = state.root_session_id.clone();
        state
            .operations
            .entry(operation)
            .or_insert_with(|| OperationActivity {
                root_session_id,
                root_state: RootActivityState::Inactive,
                active_tool_calls: HashSet::new(),
                waiters: HashMap::new(),
                owned_children: HashSet::new(),
                child_states: HashMap::new(),
                child_usage: HashMap::new(),
                accumulated: Duration::ZERO,
                active_since: None,
                revision: 0,
                wake_pending: false,
                wake_closed: false,
                wake_tx,
                _ceiling: ceiling,
            });
        drop(state);
        OperationActivityHandle {
            authority: self.clone(),
            operation,
        }
    }

    pub(crate) fn bind_root_session(&self, session_id: &str) {
        let mut state = self.lock();
        if let Some(bound) = state.root_session_id.as_deref() {
            if bound != session_id {
                tracing::error!("activity authority was asked to bind a different root session");
                return;
            }
        } else {
            state.root_session_id = Some(session_id.to_string());
        }
        for operation in state.operations.values_mut() {
            if operation.root_session_id.is_none() {
                operation.root_session_id = Some(session_id.to_string());
            } else if operation.root_session_id.as_deref() != Some(session_id) {
                tracing::error!("activity authority was asked to bind a different root session");
            }
        }
    }

    pub(crate) fn register_child(
        &self,
        id: SubagentId,
        owner: Option<OperationId>,
    ) -> ChildActivitySink {
        let authority = self.clone();
        let child = id.clone();
        let wake = {
            let mut state = self.lock();
            state.children.insert(
                id.clone(),
                ChildActivity {
                    owner,
                    state: ChildActivityState::Working,
                },
            );
            if let Some(owner) = owner
                && let Some(operation) = state.operations.get_mut(&owner)
            {
                operation.owned_children.insert(id.clone());
                operation
                    .child_states
                    .insert(id.clone(), ChildActivityState::Working);
            }
            owner.and_then(|owner| {
                state
                    .operations
                    .get_mut(&owner)
                    .and_then(|operation| refresh_activity(operation, Instant::now()))
                    .map(|wake| (owner, wake))
            })
        };
        if let Some((operation, wake)) = wake {
            send_wake(Arc::downgrade(&self.state), operation, wake);
        }
        ChildActivitySink::new(move |next| authority.transition_child(&child, next))
    }

    fn transition_child(&self, child: &SubagentId, next: ChildActivityState) {
        let wakes = {
            let mut state = self.lock();
            let now = Instant::now();
            let Some(activity) = state.children.get_mut(child) else {
                tracing::warn!(%child, "activity transition arrived for an unregistered child");
                return;
            };
            if activity.state == next {
                return;
            }
            activity.state = next.clone();
            let owner = activity.owner;
            let affected = state
                .operations
                .iter()
                .filter_map(|(id, operation)| {
                    (Some(*id) == owner
                        || operation.waiters.values().any(|waiters| {
                            waiters
                                .values()
                                .any(|waiter| waiter.waiting && waiter.dependencies.contains(child))
                        }))
                    .then_some(*id)
                })
                .collect::<Vec<_>>();
            let mut wakes = Vec::new();
            for operation_id in affected {
                if let Some(operation) = state.operations.get_mut(&operation_id) {
                    operation.child_states.insert(child.clone(), next.clone());
                    if let Some(wake) = refresh_activity(operation, now) {
                        wakes.push((operation_id, wake));
                    }
                }
            }
            wakes
        };
        for (operation, wake) in wakes {
            send_wake(Arc::downgrade(&self.state), operation, wake);
        }
    }

    pub(crate) fn retire_child(&self, id: &SubagentId) {
        let wakes = {
            let mut state = self.lock();
            let now = Instant::now();
            let owner = state
                .children
                .remove(id)
                .and_then(|activity| activity.owner);
            let mut wakes = Vec::new();
            for (operation_id, operation) in &mut state.operations {
                let affected = Some(*operation_id) == owner
                    || operation.waiters.values().any(|waiters| {
                        waiters
                            .values()
                            .any(|waiter| waiter.waiting && waiter.dependencies.contains(id))
                    });
                operation.owned_children.remove(id);
                operation.child_states.remove(id);
                for waiters in operation.waiters.values_mut() {
                    for waiter in waiters.values_mut() {
                        waiter.dependencies.remove(id);
                    }
                }
                if affected && let Some(wake) = refresh_activity(operation, now) {
                    wakes.push((*operation_id, wake));
                }
            }
            wakes
        };
        for (operation, wake) in wakes {
            send_wake(Arc::downgrade(&self.state), operation, wake);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ActivityState> {
        self.state.lock().unwrap_or_else(|poisoned| {
            tracing::error!("subagent activity lock poisoned; recovering its contents");
            poisoned.into_inner()
        })
    }
}

/// A cloneable handle for the authoritative clock of one accepted prompt.
#[derive(Clone, Debug)]
pub(crate) struct OperationActivityHandle {
    authority: ActivityAuthority,
    operation: OperationId,
}

impl OperationActivityHandle {
    pub(crate) fn set_root_activity(&self, next: RootActivityState) {
        let wake = {
            let mut state = self.authority.lock();
            let now = Instant::now();
            let Some(operation) = state.operations.get_mut(&self.operation) else {
                tracing::error!(operation = %self.operation, "root activity update for unknown operation");
                return;
            };
            if operation.root_state == next {
                return;
            }
            operation.root_state = next;
            refresh_activity(operation, now)
        };
        if let Some(wake) = wake {
            send_wake(Arc::downgrade(&self.authority.state), self.operation, wake);
        }
    }

    pub(crate) fn set_tool_call_active(&self, occurrence: &ToolCallOccurrence, active: bool) {
        let wake = {
            let mut state = self.authority.lock();
            let now = Instant::now();
            let Some(operation) = state.operations.get_mut(&self.operation) else {
                tracing::error!(operation = %self.operation, "tool activity update for unknown operation");
                return;
            };
            if operation
                .root_session_id
                .as_deref()
                .is_some_and(|session| session != occurrence.parent_session_id)
            {
                tracing::error!(operation = %self.operation, "tool activity occurrence is outside its bound root session");
                return;
            }
            let key = OccurrenceKey::from(occurrence);
            let changed = if active {
                operation.active_tool_calls.insert(key)
            } else {
                operation.active_tool_calls.remove(&key)
            };
            changed.then(|| refresh_activity(operation, now)).flatten()
        };
        if let Some(wake) = wake {
            send_wake(Arc::downgrade(&self.authority.state), self.operation, wake);
        }
    }

    pub(crate) fn subscribe_waiter(
        &self,
        occurrence: &ToolCallOccurrence,
        waiting: &[SubagentId],
    ) -> Result<WaiterActivityGuard, ActivitySubscriptionError> {
        let key = OccurrenceKey::from(occurrence);
        let (waiter, wake) = {
            let mut state = self.authority.lock();
            let now = Instant::now();
            let waiter = state.next_waiter_id;
            state.next_waiter_id = state
                .next_waiter_id
                .checked_add(1)
                .ok_or(ActivitySubscriptionError::WaiterIdExhausted)?;
            let initial_child_states = waiting
                .iter()
                .filter_map(|id| {
                    state
                        .children
                        .get(id)
                        .map(|child| (id.clone(), child.state.clone()))
                })
                .collect::<Vec<_>>();
            let operation = state
                .operations
                .get_mut(&self.operation)
                .ok_or(ActivitySubscriptionError::OperationFinished)?;
            if operation.root_session_id.as_deref() != Some(occurrence.parent_session_id.as_str()) {
                return Err(ActivitySubscriptionError::WrongRootSession);
            }
            operation.child_states.extend(initial_child_states);
            operation.waiters.entry(key.clone()).or_default().insert(
                waiter,
                WaiterSubscription {
                    dependencies: waiting.iter().cloned().collect(),
                    waiting: false,
                },
            );
            let wake = refresh_activity(operation, now);
            (waiter, wake)
        };
        if let Some(wake) = wake {
            send_wake(Arc::downgrade(&self.authority.state), self.operation, wake);
        }
        Ok(WaiterActivityGuard {
            authority: self.authority.clone(),
            operation: self.operation,
            key,
            waiter,
            waiting: false,
        })
    }

    pub(crate) fn active_elapsed(&self) -> Duration {
        self.snapshot().elapsed
    }

    pub(crate) fn active_deadline(&self, max_active: Duration) -> Option<Instant> {
        let mut state = self.authority.lock();
        let now = Instant::now();
        let operation = state.operations.get_mut(&self.operation)?;
        let elapsed = elapsed_at(operation, now);
        operation
            .active_since
            .map(|_| now + max_active.saturating_sub(elapsed))
    }

    pub(crate) fn snapshot(&self) -> OperationActivitySnapshot {
        let mut state = self.authority.lock();
        let now = Instant::now();
        let Some(operation) = state.operations.get_mut(&self.operation) else {
            return OperationActivitySnapshot {
                revision: 0,
                elapsed: Duration::ZERO,
                active: false,
                child_usage: BudgetUsage::default(),
            };
        };
        operation.wake_pending = false;
        let elapsed = elapsed_at(operation, now);
        OperationActivitySnapshot {
            revision: operation.revision,
            elapsed,
            active: operation.active_since.is_some(),
            child_usage: fold_usage(operation.child_usage.values()),
        }
    }

    /// Fold completed child counters into the operation report once per id.
    /// This never charges the shared token ceiling; each child runner charges
    /// its own completed provider response before requesting more work.
    pub(crate) fn update_child_usage(&self, id: &SubagentId, usage: BudgetUsage) {
        let wake = {
            let mut state = self.authority.lock();
            let Some(operation) = state.operations.get_mut(&self.operation) else {
                tracing::warn!(operation = %self.operation, %id, "child usage arrived for unknown operation");
                return;
            };
            if operation.owned_children.contains(id)
                && operation.child_usage.get(id) == Some(&usage)
            {
                return;
            }
            if !operation.owned_children.contains(id) {
                tracing::warn!(operation = %self.operation, %id, "child usage arrived for an unowned child");
                return;
            }
            operation.child_usage.insert(id.clone(), usage);
            refresh_activity(operation, Instant::now())
        };
        if let Some(wake) = wake {
            send_wake(Arc::downgrade(&self.authority.state), self.operation, wake);
        }
    }

    pub(crate) fn finish(&self) {
        let mut state = self.authority.lock();
        state.operations.remove(&self.operation);
    }
}

/// A synchronously removed result-wait subscription.
#[derive(Debug)]
pub(crate) struct WaiterActivityGuard {
    authority: ActivityAuthority,
    operation: OperationId,
    key: OccurrenceKey,
    waiter: u64,
    waiting: bool,
}

impl WaiterActivityGuard {
    /// Exclude only the suspended result wait. Subscription setup and every
    /// durable read/write around it remain active root work.
    pub(crate) fn set_waiting(&mut self, waiting: bool) {
        if self.waiting == waiting {
            return;
        }
        let wake = {
            let mut state = self.authority.lock();
            let now = Instant::now();
            let Some(dependencies) = state
                .operations
                .get(&self.operation)
                .and_then(|operation| operation.waiters.get(&self.key))
                .and_then(|waiters| waiters.get(&self.waiter))
                .map(|subscription| {
                    subscription
                        .dependencies
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
            else {
                self.waiting = waiting;
                return;
            };
            let current_child_states = if waiting {
                dependencies
                    .iter()
                    .map(|id| {
                        (
                            id.clone(),
                            state.children.get(id).map(|child| child.state.clone()),
                        )
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            let Some(operation) = state.operations.get_mut(&self.operation) else {
                self.waiting = waiting;
                return;
            };
            if let Some(subscription) = operation
                .waiters
                .get_mut(&self.key)
                .and_then(|waiters| waiters.get_mut(&self.waiter))
            {
                subscription.waiting = waiting;
            } else {
                self.waiting = waiting;
                return;
            }
            self.waiting = waiting;
            if waiting {
                for (id, current_state) in current_child_states {
                    if let Some(current_state) = current_state {
                        operation.child_states.insert(id, current_state);
                    } else {
                        operation.child_states.remove(&id);
                    }
                }
            }
            refresh_activity(operation, now)
        };
        if let Some(wake) = wake {
            send_wake(Arc::downgrade(&self.authority.state), self.operation, wake);
        }
    }
}

impl Drop for WaiterActivityGuard {
    fn drop(&mut self) {
        let wake = {
            let mut state = self.authority.lock();
            let now = Instant::now();
            let Some(operation) = state.operations.get_mut(&self.operation) else {
                return;
            };
            let Some(waiting) = operation.waiters.get_mut(&self.key) else {
                return;
            };
            waiting.remove(&self.waiter);
            if waiting.is_empty() {
                operation.waiters.remove(&self.key);
            }
            let still_needed: HashSet<_> = operation
                .waiters
                .values()
                .flat_map(|waiters| waiters.values())
                .flat_map(|waiter| waiter.dependencies.iter().cloned())
                .chain(operation.owned_children.iter().cloned())
                .collect();
            operation
                .child_states
                .retain(|id, _| still_needed.contains(id));
            refresh_activity(operation, now)
        };
        if let Some(wake) = wake {
            send_wake(Arc::downgrade(&self.authority.state), self.operation, wake);
        }
    }
}

#[derive(Clone)]
struct WakeRequest {
    revision: u64,
    tx: mpsc::Sender<AgentInput>,
}

fn refresh_activity(operation: &mut OperationActivity, now: Instant) -> Option<WakeRequest> {
    if let Some(since) = operation.active_since.take() {
        operation.accumulated = operation
            .accumulated
            .saturating_add(now.saturating_duration_since(since));
    }
    let active = is_active(operation);
    if active {
        operation.active_since = Some(now);
    }
    operation.revision = operation.revision.saturating_add(1);
    if operation.wake_pending || operation.wake_closed {
        return None;
    }
    operation.wake_pending = true;
    Some(WakeRequest {
        revision: operation.revision,
        tx: operation.wake_tx.clone(),
    })
}

fn is_active(operation: &OperationActivity) -> bool {
    let root_has_unsuspended_call = operation
        .active_tool_calls
        .iter()
        .any(|call| !call_waits_on_live_child(operation, call));
    let root_working = operation.root_state == RootActivityState::Working
        && (operation.active_tool_calls.is_empty() || root_has_unsuspended_call);
    root_working
        || operation.child_states.iter().any(|(id, state)| {
            let is_dependency = operation.owned_children.contains(id)
                || operation.waiters.values().any(|waiters| {
                    waiters
                        .values()
                        .any(|waiter| waiter.waiting && waiter.dependencies.contains(id))
                });
            is_dependency
                && matches!(
                    state,
                    ChildActivityState::Working
                        | ChildActivityState::WaitingWriter { .. }
                        | ChildActivityState::Cancelling
                )
        })
}

fn call_waits_on_live_child(operation: &OperationActivity, call: &OccurrenceKey) -> bool {
    operation.waiters.get(call).is_some_and(|waiters| {
        waiters.values().any(|waiter| {
            waiter.waiting
                && waiter.dependencies.iter().any(|id| {
                    operation
                        .child_states
                        .get(id)
                        .is_some_and(|state| *state != ChildActivityState::Finished)
                })
        })
    })
}

fn elapsed_at(operation: &OperationActivity, now: Instant) -> Duration {
    operation.accumulated.saturating_add(
        operation
            .active_since
            .map(|since| now.saturating_duration_since(since))
            .unwrap_or_default(),
    )
}

fn fold_usage<'a>(usage: impl Iterator<Item = &'a BudgetUsage>) -> BudgetUsage {
    let mut total = BudgetUsage::default();
    for child in usage {
        total.tool_calls = total.tool_calls.saturating_add(child.tool_calls);
        total.reported_input_tokens = total
            .reported_input_tokens
            .saturating_add(child.reported_input_tokens);
        total.reported_output_tokens = total
            .reported_output_tokens
            .saturating_add(child.reported_output_tokens);
        total.cached_input_tokens = total
            .cached_input_tokens
            .saturating_add(child.cached_input_tokens);
        total.cache_write_tokens = total
            .cache_write_tokens
            .saturating_add(child.cache_write_tokens);
    }
    total
}

fn send_wake(state: Weak<Mutex<ActivityState>>, operation: OperationId, wake: WakeRequest) {
    let message = AgentInput::SubagentActivityChanged {
        operation,
        revision: wake.revision,
    };
    match wake.tx.try_send(message) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Closed(_)) => {
            mark_wake_closed(&state, operation);
        }
        Err(mpsc::error::TrySendError::Full(message)) => {
            let tx = wake.tx;
            let Some(runtime) = tokio::runtime::Handle::try_current().ok() else {
                clear_wake(&state, operation);
                tracing::warn!(%operation, "activity wake could not be queued without a runtime");
                return;
            };
            runtime.spawn(async move {
                if tx.send(message).await.is_err() {
                    mark_wake_closed(&state, operation);
                }
            });
        }
    }
}

fn clear_wake(state: &Weak<Mutex<ActivityState>>, operation: OperationId) {
    if let Some(state) = state.upgrade() {
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(operation) = state.operations.get_mut(&operation) {
            operation.wake_pending = false;
        }
    }
}

fn mark_wake_closed(state: &Weak<Mutex<ActivityState>>, operation: OperationId) {
    if let Some(state) = state.upgrade() {
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(operation) = state.operations.get_mut(&operation) {
            operation.wake_pending = false;
            operation.wake_closed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ActivityAuthority, ChildActivityState, RootActivityState};
    use crate::{
        history::{MessageId, ToolCallOccurrence},
        identity::{OperationId, SubagentId, WriterId},
        providers::ToolCallId,
    };
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn occurrence(session: &str, call: &str) -> ToolCallOccurrence {
        ToolCallOccurrence {
            parent_session_id: session.to_string(),
            issuing_message_id: MessageId::from(1),
            call_id: ToolCallId::from(call),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_uses_the_authoritative_child_state_when_waiting_begins() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(8);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::Working);
        let child = SubagentId::generate().expect("child id available");
        let activity = authority.register_child(child.clone(), None);
        let call = occurrence("root-session", "result-call");
        clock.set_tool_call_active(&call, true);
        let mut waiter = clock
            .subscribe_waiter(&call, std::slice::from_ref(&child))
            .expect("occurrence subscribes before the durable read");

        tokio::time::advance(Duration::from_secs(2)).await;
        activity.transition(ChildActivityState::WaitingApproval);
        waiter.set_waiting(true);

        assert!(!clock.snapshot().active);
        assert_eq!(clock.active_elapsed(), Duration::from_secs(2));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(2));

        activity.transition(ChildActivityState::Working);
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_one_waiter_preserves_a_registered_sibling_through_a_durable_gap() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(8);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::Working);
        let child = SubagentId::generate().expect("child id available");
        let activity = authority.register_child(child.clone(), None);
        let first_call = occurrence("root-session", "first-result");
        let second_call = occurrence("root-session", "second-result");
        clock.set_tool_call_active(&first_call, true);
        clock.set_tool_call_active(&second_call, true);
        let mut first_waiter = clock
            .subscribe_waiter(&first_call, std::slice::from_ref(&child))
            .expect("first occurrence subscribes");
        let mut second_waiter = clock
            .subscribe_waiter(&second_call, std::slice::from_ref(&child))
            .expect("second occurrence subscribes");

        first_waiter.set_waiting(true);
        activity.transition(ChildActivityState::WaitingApproval);
        first_waiter.set_waiting(false);
        clock.set_tool_call_active(&first_call, false);
        drop(first_waiter);

        assert!(clock.snapshot().active, "the sibling is doing durable work");
        assert_eq!(
            authority
                .lock()
                .operations
                .get(&operation)
                .and_then(|operation| operation.child_states.get(&child)),
            Some(&ChildActivityState::WaitingApproval)
        );
        let before_gap = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(clock.active_elapsed(), before_gap + Duration::from_secs(2));

        second_waiter.set_waiting(true);
        assert!(!clock.snapshot().active);
        let paused = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(clock.active_elapsed(), paused);

        second_waiter.set_waiting(false);
        assert!(clock.snapshot().active);
        activity.transition(ChildActivityState::Working);
        second_waiter.set_waiting(true);
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(clock.active_elapsed(), paused + Duration::from_secs(3));

        activity.transition(ChildActivityState::WaitingApproval);
        assert!(!clock.snapshot().active);
        let paused_again = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(clock.active_elapsed(), paused_again);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_children_excludes_root_work_but_charges_owned_child_work() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(16);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::WaitingChildren);
        assert!(!clock.snapshot().active);

        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(clock.active_elapsed(), Duration::ZERO);

        let child = SubagentId::generate().expect("child id available");
        let activity = authority.register_child(child, Some(operation));
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(3));

        activity.transition(ChildActivityState::WaitingApproval);
        assert!(!clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(3));

        activity.transition(ChildActivityState::WaitingWriter {
            holder: WriterId::Root,
        });
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(5));

        activity.transition(ChildActivityState::Cancelling);
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(6));

        activity.transition(ChildActivityState::Finished);
        assert!(!clock.snapshot().active);
        let finished_elapsed = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(clock.active_elapsed(), finished_elapsed);
    }
}
