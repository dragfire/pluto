//! Supervision, persistence, and operation accounting for delegated agents.
//!
//! The child factory is an internal, provider-neutral construction boundary;
//! this module does not depend on `Tool` or frontend rendering decisions.

mod budget;
mod supervisor;

pub(crate) use budget::{ActivityAuthority, OperationActivityHandle, RootActivityState};
pub(crate) use supervisor::SubagentSupervisor;
pub use supervisor::{SubagentOccupancySnapshot, SubagentRuntimeHandle, SupervisorDrainReport};

use crate::identity::WriterId;
use std::time::Duration;

/// Maximum time to join owned child producers after cancellation is requested.
pub const SUBAGENT_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Maximum time to drain retained child finalizers and filesystem mutations.
pub const SUBAGENT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChildActivityState {
    Working,
    WaitingApproval,
    WaitingWriter { holder: WriterId },
    Cancelling,
    Finished,
}

#[cfg(test)]
mod tests {
    use super::budget::ActivitySubscriptionError;
    use super::*;
    use crate::{
        agent::{AgentInput, BudgetUsage, budget::SharedTokenCeiling},
        history::{MessageId, ToolCallOccurrence},
        identity::{OperationId, SubagentId, WriterId},
        providers::ToolCallId,
    };
    use std::{num::NonZeroU64, time::Duration};
    use tokio::sync::mpsc;

    fn occurrence(session: &str, call: &str) -> ToolCallOccurrence {
        ToolCallOccurrence {
            parent_session_id: session.to_string(),
            issuing_message_id: MessageId::from(1),
            call_id: ToolCallId::from(call),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn child_wait_activity_tracks_children_and_pauses_only_for_human_approval() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, mut wake_rx) = mpsc::channel(8);
        let clock = authority.open_operation(
            operation,
            Some(SharedTokenCeiling::new(
                NonZeroU64::new(100).expect("nonzero"),
            )),
            wake_tx,
        );
        clock.set_root_activity(RootActivityState::Working);
        let child = SubagentId::generate().expect("child id available");
        let sink = authority.register_child(child.clone(), None);
        clock.set_tool_call_active(&occurrence("root-session", "result-call"), true);
        let mut guard = clock
            .subscribe_waiter(
                &occurrence("root-session", "result-call"),
                std::slice::from_ref(&child),
            )
            .expect("occurrence is bound to the root");
        guard.set_waiting(true);
        assert!(clock.snapshot().active);

        tokio::time::advance(Duration::from_secs(5)).await;
        sink.transition(ChildActivityState::WaitingApproval);
        assert!(!clock.snapshot().active);
        let paused_elapsed = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(clock.active_elapsed(), paused_elapsed);

        sink.transition(ChildActivityState::WaitingWriter {
            holder: WriterId::Root,
        });
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(7)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(12));
        drop(guard);
        assert!(clock.snapshot().active);
        assert!(matches!(
            wake_rx.try_recv(),
            Ok(AgentInput::SubagentActivityChanged { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn activity_waiters_are_occurrence_scoped_and_detached_dependencies_wake_them() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, mut wake_rx) = mpsc::channel(8);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::Working);
        let child = SubagentId::generate().expect("child id available");
        let sink = authority.register_child(child.clone(), None);
        let result_call = occurrence("root-session", "result-call");
        clock.set_tool_call_active(&result_call, true);
        let mut guard = clock
            .subscribe_waiter(&result_call, std::slice::from_ref(&child))
            .expect("matching occurrence subscribes");
        guard.set_waiting(true);
        assert!(matches!(
            clock.subscribe_waiter(
                &occurrence("other-session", "result-call"),
                std::slice::from_ref(&child)
            ),
            Err(ActivitySubscriptionError::WrongRootSession)
        ));

        while wake_rx.try_recv().is_ok() {}
        clock.snapshot();
        sink.transition(ChildActivityState::Finished);
        assert!(matches!(
            wake_rx.try_recv(),
            Ok(AgentInput::SubagentActivityChanged { .. })
        ));
        assert!(clock.snapshot().active);
        drop(guard);
        assert!(clock.snapshot().active);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_activity_wakes_coalesce_until_the_authoritative_snapshot_is_read() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, mut wake_rx) = mpsc::channel(1);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::Working);
        let first = wake_rx.try_recv().expect("first transition wakes root");
        clock.snapshot();
        let child = SubagentId::generate().expect("child id available");
        let sink = authority.register_child(child, Some(operation));
        sink.transition(ChildActivityState::WaitingApproval);
        let coalesced = wake_rx
            .try_recv()
            .expect("child membership transition invalidates the snapshot");
        assert!(wake_rx.try_recv().is_err());
        let latest = clock.snapshot();
        assert_eq!(latest.revision, 3);
        assert!(matches!(
            coalesced,
            AgentInput::SubagentActivityChanged { operation: found, revision: 2 }
                if found == operation
        ));
        sink.transition(ChildActivityState::Working);
        assert!(matches!(
            wake_rx.try_recv(),
            Ok(AgentInput::SubagentActivityChanged { operation: found, .. }) if found == operation
        ));
        assert!(
            matches!(first, AgentInput::SubagentActivityChanged { operation: found, .. } if found == operation)
        );
        assert!(clock.active_deadline(Duration::from_secs(5)).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn result_subscription_keeps_database_work_active_and_pauses_only_live_human_waits() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(16);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::Working);
        let call = occurrence("root-session", "result-call");
        let child = SubagentId::generate().expect("child id available");
        let activity = authority.register_child(child.clone(), None);
        clock.set_tool_call_active(&call, true);
        let mut waiter = clock
            .subscribe_waiter(&call, std::slice::from_ref(&child))
            .expect("occurrence subscribes before the first durable read");

        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(2)).await;
        waiter.set_waiting(true);
        activity.transition(ChildActivityState::Working);
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(3)).await;
        activity.transition(ChildActivityState::WaitingApproval);
        assert!(!clock.snapshot().active);
        let paused = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(clock.active_elapsed(), paused);

        waiter.set_waiting(false);
        assert!(clock.snapshot().active);
        activity.transition(ChildActivityState::Finished);
        assert!(clock.snapshot().active);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_dependency_set_does_not_pause_root_work() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(8);
        let clock = authority.open_operation(operation, None, wake_tx);
        clock.set_root_activity(RootActivityState::Working);
        let call = occurrence("root-session", "result-call");
        clock.set_tool_call_active(&call, true);
        let mut waiter = clock
            .subscribe_waiter(&call, &[])
            .expect("empty subscriptions are valid but are not waits");
        waiter.set_waiting(true);
        assert!(clock.snapshot().active);
    }

    #[tokio::test(start_paused = true)]
    async fn root_approval_pauses_only_after_owned_children_are_human_blocked() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(16);
        let clock = authority.open_operation(operation, None, wake_tx);
        let child = SubagentId::generate().expect("child id available");
        let activity = authority.register_child(child, Some(operation));
        clock.set_root_activity(RootActivityState::Working);

        tokio::time::advance(Duration::from_secs(2)).await;
        clock.set_root_activity(RootActivityState::WaitingApproval);
        assert!(clock.snapshot().active, "the owned child is still working");
        tokio::time::advance(Duration::from_secs(3)).await;
        activity.transition(ChildActivityState::WaitingApproval);
        assert!(!clock.snapshot().active);
        let paused_at = clock.active_elapsed();
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(clock.active_elapsed(), paused_at);

        activity.transition(ChildActivityState::WaitingWriter {
            holder: WriterId::Root,
        });
        assert!(clock.snapshot().active);
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(clock.active_elapsed(), Duration::from_secs(9));
    }

    #[tokio::test(start_paused = true)]
    async fn detached_child_state_updates_each_scoped_waiter_and_retires_cleanly() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let first_operation = OperationId::generate().expect("first operation id available");
        let second_operation = OperationId::generate().expect("second operation id available");
        let (first_wake, mut first_wake_rx) = mpsc::channel(8);
        let (second_wake, mut second_wake_rx) = mpsc::channel(8);
        let first = authority.open_operation(first_operation, None, first_wake);
        let second = authority.open_operation(second_operation, None, second_wake);
        let child = SubagentId::generate().expect("detached child id available");
        let activity = authority.register_child(child.clone(), None);
        let first_call = occurrence("root-session", "first-result");
        let second_call = occurrence("root-session", "second-result");
        first.set_tool_call_active(&first_call, true);
        second.set_tool_call_active(&second_call, true);
        let mut first_waiter = first
            .subscribe_waiter(&first_call, std::slice::from_ref(&child))
            .expect("first occurrence subscribes");
        let mut second_waiter = second
            .subscribe_waiter(&second_call, std::slice::from_ref(&child))
            .expect("second occurrence subscribes");
        first_waiter.set_waiting(true);
        second_waiter.set_waiting(true);
        activity.transition(ChildActivityState::WaitingApproval);
        assert!(!first.snapshot().active);
        assert!(!second.snapshot().active);
        tokio::time::advance(Duration::from_secs(10)).await;
        let first_paused = first.active_elapsed();
        let second_paused = second.active_elapsed();

        activity.transition(ChildActivityState::Working);
        assert!(first.snapshot().active);
        assert!(second.snapshot().active);
        tokio::time::advance(Duration::from_secs(3)).await;
        drop(first_waiter);
        assert!(!first.snapshot().active);
        assert!(second.snapshot().active);
        assert_eq!(
            first.active_elapsed(),
            first_paused + Duration::from_secs(3)
        );
        assert_eq!(
            second.active_elapsed(),
            second_paused + Duration::from_secs(3)
        );
        assert!(matches!(
            first_wake_rx.try_recv(),
            Ok(AgentInput::SubagentActivityChanged { operation, .. }) if operation == first_operation
        ));
        assert!(matches!(
            second_wake_rx.try_recv(),
            Ok(AgentInput::SubagentActivityChanged { operation, .. }) if operation == second_operation
        ));

        first.finish();
        let next_operation = OperationId::generate().expect("next operation id available");
        let (next_wake, _next_wake_rx) = mpsc::channel(8);
        let next = authority.open_operation(next_operation, None, next_wake);
        activity.transition(ChildActivityState::WaitingApproval);
        assert!(
            !next.snapshot().active,
            "old detached work is not owned by a new prompt"
        );
        activity.transition(ChildActivityState::Finished);
        assert!(!second.snapshot().active);
        drop(second_waiter);
        assert!(!second.snapshot().active);
    }

    #[tokio::test]
    async fn source_usage_replaces_cumulative_child_counts_and_does_not_cross_operations() {
        let authority = ActivityAuthority::default();
        authority.bind_root_session("root-session");
        let operation = OperationId::generate().expect("operation id available");
        let (wake_tx, _wake_rx) = mpsc::channel(16);
        let clock = authority.open_operation(operation, None, wake_tx);
        let child = SubagentId::generate().expect("child id available");
        let _activity = authority.register_child(child.clone(), Some(operation));
        let first = BudgetUsage {
            model_requests: 2,
            tool_calls: 3,
            reported_input_tokens: 10,
            reported_output_tokens: 4,
            ..BudgetUsage::default()
        };
        clock.update_child_usage(&child, first);
        let first_snapshot = clock.snapshot();
        assert_eq!(first_snapshot.child_usage.tool_calls, 3);
        assert_eq!(first_snapshot.child_usage.reported_input_tokens, 10);
        assert_eq!(first_snapshot.child_usage.model_requests, 0);
        clock.update_child_usage(&child, first);
        assert_eq!(clock.snapshot().revision, first_snapshot.revision);

        let cumulative = BudgetUsage {
            model_requests: 5,
            tool_calls: 7,
            reported_input_tokens: 23,
            reported_output_tokens: 8,
            cached_input_tokens: 6,
            ..BudgetUsage::default()
        };
        clock.update_child_usage(&child, cumulative);
        let cumulative_snapshot = clock.snapshot();
        assert_eq!(cumulative_snapshot.child_usage.tool_calls, 7);
        assert_eq!(cumulative_snapshot.child_usage.reported_input_tokens, 23);
        assert_eq!(cumulative_snapshot.child_usage.reported_output_tokens, 8);
        assert_eq!(cumulative_snapshot.child_usage.cached_input_tokens, 6);
        assert_eq!(cumulative_snapshot.child_usage.model_requests, 0);

        clock.finish();
        let next_operation = OperationId::generate().expect("next operation id available");
        let (next_wake, _next_wake_rx) = mpsc::channel(8);
        let next = authority.open_operation(next_operation, None, next_wake);
        clock.update_child_usage(&child, cumulative);
        assert_eq!(next.snapshot().child_usage, BudgetUsage::default());
    }
}
