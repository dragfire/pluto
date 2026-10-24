//! Private construction and lifetime boundary for one-run child actors.
//!
//! The supervisor chooses and persists child work; the runtime factory turns
//! an approved request into a complete `AgentRunner`. Neither side exposes the
//! actor's seed prompt or raw protocol channels as an extension point.

use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::budget::{BudgetKind, BudgetUsage, SharedTokenCeiling};
use super::runner::{AgentRunner, AgentSelection, ChildRuntimeSnapshot};
use super::spec::Agent;
pub(crate) use super::subagent::{ChildActivityState, OperationActivityHandle};
use super::{
    AgentCatalogError, AgentError, AgentEvent, AgentInput, SteerRequest, SubagentSteerAck,
};
use crate::history::HistoryError;
use crate::identity::{OperationId, OperationIdGenerationError, RuntimeKey, SubagentId};
use crate::tools::{
    ChangeLedgerHandle, MutationSupervisor, WriteCapability,
    subagent::{ApprovalRouteOutcome, DelegateMode, SubagentChoice, SubagentCleanup, SubagentHost},
};

#[derive(Debug, Error)]
pub(crate) enum ChildRunnerError {
    #[error("unknown agent {name}; available agents: {available:?}")]
    UnknownAgent {
        name: String,
        available: Vec<String>,
    },
    #[error("agent catalog could not resolve the child: {0}")]
    Catalog(#[from] AgentCatalogError),
    #[error("child runner could not be constructed: {0}")]
    Agent(#[from] AgentError),
    #[error("could not allocate a detached actor operation identity: {0}")]
    OperationId(#[from] OperationIdGenerationError),
    #[error("the root runner has already been dropped")]
    RootRunnerUnavailable,
    #[error("the root runtime has not bound a session yet")]
    RootSessionUnbound,
    #[error("root operation {operation} is no longer active")]
    OperationFinished { operation: OperationId },
    #[error("child runtime is unavailable: {0}")]
    RuntimeFailure(String),
    #[error("child history could not be initialized: {0}")]
    History(#[from] HistoryError),
}

/// The resolved behavior identity and effective write capability for a child.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedChildAgent {
    runtime: ChildRuntimeSnapshot,
    write_capability: WriteCapability,
}

impl ResolvedChildAgent {
    pub(crate) fn new(runtime: ChildRuntimeSnapshot, write_capability: WriteCapability) -> Self {
        Self {
            runtime,
            write_capability,
        }
    }

    pub(crate) fn spec(&self) -> &Arc<dyn Agent> {
        &self.runtime.spec
    }

    pub(crate) fn selection(&self) -> &AgentSelection {
        &self.runtime.selection
    }

    pub(crate) fn write_capability(&self) -> WriteCapability {
        self.write_capability
    }

    pub(crate) fn into_runtime(self) -> ChildRuntimeSnapshot {
        self.runtime
    }
}

/// Immutable inputs needed to create one full child runner.
#[derive(Debug)]
pub(crate) struct ChildRunRequest {
    pub(crate) session_id: String,
    pub(crate) id: SubagentId,
    pub(crate) owner_operation: Option<OperationId>,
    pub(crate) actor_operation: OperationId,
    pub(crate) prompt: String,
    pub(crate) mode: DelegateMode,
    pub(crate) agent: ResolvedChildAgent,
    pub(crate) token_ceiling: Option<SharedTokenCeiling>,
}

/// Synchronous source callback; the authority timestamps and serializes every
/// transition before the actor can publish a rendering event or wakeup.
#[derive(Clone)]
pub(crate) struct ChildActivitySink {
    transition: Arc<dyn Fn(ChildActivityState) + Send + Sync + 'static>,
    usage: Arc<dyn Fn(BudgetUsage) + Send + Sync + 'static>,
    admission_closed: Arc<Mutex<bool>>,
}

impl ChildActivitySink {
    pub(crate) fn new(observer: impl Fn(ChildActivityState) + Send + Sync + 'static) -> Self {
        Self {
            transition: Arc::new(observer),
            usage: Arc::new(|_| {}),
            admission_closed: Arc::new(Mutex::new(false)),
        }
    }

    pub(crate) fn with_usage_reporter(
        mut self,
        reporter: impl Fn(BudgetUsage) + Send + Sync + 'static,
    ) -> Self {
        self.usage = Arc::new(reporter);
        self
    }

    pub(crate) fn transition(&self, state: ChildActivityState) {
        (self.transition)(state);
    }

    pub(crate) fn report_usage(&self, usage: BudgetUsage) {
        (self.usage)(usage);
    }

    pub(crate) fn try_admit<T>(&self, operation: impl FnOnce() -> T) -> Option<T> {
        let admission = self
            .admission_closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *admission {
            return None;
        }
        Some(operation())
    }

    pub(crate) fn close_admission(&self) -> bool {
        let mut admission = self
            .admission_closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *admission {
            return false;
        }
        *admission = true;
        true
    }

    pub(crate) fn is_admission_closed(&self) -> bool {
        *self
            .admission_closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl fmt::Debug for ChildActivitySink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChildActivitySink")
            .finish_non_exhaustive()
    }
}

#[async_trait]
pub(crate) trait ChildRunnerFactory: Send + Sync + fmt::Debug {
    fn choices(&self) -> Vec<SubagentChoice>;
    fn resolve(&self, name: &str) -> Result<ResolvedChildAgent, ChildRunnerError>;
    async fn start_one_run(
        &self,
        request: ChildRunRequest,
        host: Arc<dyn SubagentHost>,
        activity: ChildActivitySink,
    ) -> Result<OneRunActor, ChildRunnerError>;
}

/// Runtime bridge kept opaque inside `AgentRunner`; construction policy stays
/// in `runtime.rs`, while the supervisor owns scheduling and persistence.
#[async_trait]
pub(crate) trait SubagentRuntimeBridge: Send + Sync + fmt::Debug {
    fn cleanup(&self) -> Arc<dyn SubagentCleanup>;
    fn bind_root_session(&self, session_id: &str) -> Result<(), ChildRunnerError>;
    fn finish_operation(&self, operation: OperationId);
    /// Subscribe before capturing the initial snapshot so a child transition
    /// cannot land between the snapshot and subscription.
    fn subscribe_operation_children(
        &self,
        operation: OperationId,
    ) -> Result<OperationChildrenSubscription, ChildRunnerError>;
    /// Read current live children; an inactive operation is an error.
    fn operation_children(
        &self,
        operation: OperationId,
    ) -> Result<OperationChildrenSnapshot, ChildRunnerError>;
    fn open_operation(
        &self,
        operation: OperationId,
        ceiling: Option<SharedTokenCeiling>,
        wake_tx: mpsc::Sender<AgentInput>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<OperationActivityHandle, ChildRunnerError>;
}

/// A point-in-time snapshot of spawn children owned by one root operation.
///
/// Unfailed registrations and children still in flight appear in `waiting`; a
/// retained finalization failure appears only in `persistence_failures`. The
/// runtime key scopes durable notice lookups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OperationChildrenSnapshot {
    pub(crate) runtime_key: RuntimeKey,
    pub(crate) waiting: Vec<SubagentId>,
    pub(crate) persistence_failures: Vec<(SubagentId, String)>,
}

/// A lifecycle subscription paired with the snapshot captured after subscribing.
///
/// The generation is runtime-wide, so changes for other operations can wake a
/// subscriber; callers must refresh their operation-scoped snapshot after each
/// change.
#[derive(Debug)]
pub(crate) struct OperationChildrenSubscription {
    pub(crate) snapshot: OperationChildrenSnapshot,
    pub(crate) changed: watch::Receiver<u64>,
}

/// The terminal disposition of a one-run actor, returned independently of its
/// bounded event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChildTerminalCause {
    Completed,
    Cancelled,
    BudgetExhausted(BudgetKind),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildTerminalProposal {
    pub(crate) cause: ChildTerminalCause,
    pub(crate) assistant_text: String,
    pub(crate) usage: BudgetUsage,
}

#[derive(Debug, Error)]
pub(crate) enum ChildActorError {
    #[error("child actor was aborted")]
    Aborted,
    #[error("child actor panicked")]
    Panicked,
    #[error("child runner failed: {0}")]
    Runner(#[from] AgentError),
    #[error("child actor ended without a terminal proposal")]
    MissingProposal,
}

/// A private handle to one seeded runner. It owns both task and channels so
/// the supervisor can close, route, drain, and join without exposing the
/// child's `AgentRunner` to callers.
pub(crate) struct OneRunActor {
    id: SubagentId,
    actor_operation: OperationId,
    runner: Arc<AgentRunner>,
    events: Option<mpsc::Receiver<AgentEvent>>,
    join: Option<JoinHandle<Result<(), AgentError>>>,
    proposal: Arc<Mutex<Option<ChildTerminalProposal>>>,
}

impl fmt::Debug for OneRunActor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OneRunActor")
            .field("id", &self.id)
            .field("actor_operation", &self.actor_operation)
            .field("running", &self.join.is_some())
            .field("events_available", &self.events.is_some())
            .finish_non_exhaustive()
    }
}

impl OneRunActor {
    pub(crate) fn start(
        id: SubagentId,
        actor_operation: OperationId,
        runner: Arc<AgentRunner>,
        events: mpsc::Receiver<AgentEvent>,
        input_rx: mpsc::Receiver<AgentInput>,
        proposal: Arc<Mutex<Option<ChildTerminalProposal>>>,
        session_id: String,
    ) -> Self {
        let running = Arc::clone(&runner);
        let join = tokio::spawn(async move { running.run_child_loop(&session_id, input_rx).await });
        Self {
            id,
            actor_operation,
            runner,
            events: Some(events),
            join: Some(join),
            proposal,
        }
    }

    pub(crate) fn control(&self) -> OneRunControl {
        OneRunControl {
            runner: Arc::clone(&self.runner),
            actor_operation: self.actor_operation,
            abort: self.join.as_ref().map(JoinHandle::abort_handle),
        }
    }

    pub(crate) async fn join(&mut self) -> Result<ChildTerminalProposal, ChildActorError> {
        let Some(join) = self.join.as_mut() else {
            return self.take_proposal().ok_or(ChildActorError::MissingProposal);
        };
        let result = join.await;
        self.join.take();
        match result {
            Ok(Ok(())) => self.take_proposal().ok_or(ChildActorError::MissingProposal),
            Ok(Err(error)) => Err(ChildActorError::Runner(error)),
            Err(error) if error.is_cancelled() => Err(ChildActorError::Aborted),
            Err(error) if error.is_panic() => Err(ChildActorError::Panicked),
            Err(error) => Err(ChildActorError::Runner(AgentError::Failure(
                error.to_string(),
            ))),
        }
    }

    pub(crate) fn take_events(&mut self) -> Option<mpsc::Receiver<AgentEvent>> {
        self.events.take()
    }

    pub(crate) fn mutations(&self) -> &MutationSupervisor {
        self.runner.execution_context().mutations()
    }

    pub(crate) fn change_ledger(&self) -> ChangeLedgerHandle {
        self.runner.execution_context().change_handle()
    }

    fn take_proposal(&self) -> Option<ChildTerminalProposal> {
        self.proposal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

/// Cloneable command-only access retained while the owner drains events and
/// awaits the actor task. It deliberately exposes neither actor channels nor
/// runner state.
#[derive(Clone)]
pub(crate) struct OneRunControl {
    runner: Arc<AgentRunner>,
    actor_operation: OperationId,
    abort: Option<tokio::task::AbortHandle>,
}

impl fmt::Debug for OneRunControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OneRunControl")
            .field("actor_operation", &self.actor_operation)
            .finish_non_exhaustive()
    }
}

impl OneRunControl {
    pub(crate) async fn send_message(
        &self,
        request: SteerRequest,
    ) -> Result<SubagentSteerAck, AgentError> {
        self.runner
            .route_subagent_steer(self.actor_operation, request)
            .await
    }

    pub(crate) async fn resolve_approval(
        &self,
        request_id: crate::providers::ToolCallId,
        decisions: Vec<(crate::providers::ToolCallId, crate::agent::ApprovalDecision)>,
    ) -> Result<ApprovalRouteOutcome, AgentError> {
        self.runner
            .route_child_approval(self.actor_operation, request_id, decisions)
            .await
    }

    pub(crate) async fn withdraw_approval(
        &self,
        request_id: &crate::providers::ToolCallId,
    ) -> Result<ApprovalRouteOutcome, AgentError> {
        self.runner
            .withdraw_child_approval(self.actor_operation, request_id)
            .await
    }

    pub(crate) fn close_admission(&self) {
        self.runner.close_child_admission();
    }

    pub(crate) async fn cancel(&self) -> Result<(), AgentError> {
        self.close_admission();
        self.runner.cancel().await
    }

    pub(crate) fn abort(&self) {
        if let Some(abort) = &self.abort {
            abort.abort();
        }
    }

    pub(crate) async fn wait_producers(&self) {
        self.runner.wait_child_producers().await;
    }

    pub(crate) fn source_usage_snapshot(&self) -> BudgetUsage {
        self.runner
            .child_source_usage_snapshot()
            .unwrap_or_default()
    }
}
