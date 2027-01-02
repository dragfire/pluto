use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use pluto_engine::agent::{AgentEvent, AgentInput, AgentRunner, SubagentRuntimeHandle};
use pluto_engine::agent::{SUBAGENT_DRAIN_TIMEOUT, SUBAGENT_JOIN_TIMEOUT, SupervisorDrainReport};
use pluto_engine::mcp::McpRuntime;
use pluto_engine::runtime::RuntimeParts;
use pluto_engine::tools::subagent::{ChildCleanupOutcome, CleanupReport};
use pluto_engine::tools::{BackgroundDrain, MutationDrain, NamespaceId};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

/// Bound on graceful shutdown: how long a registered background task gets to
/// notice cancellation and return before `RuntimeSession::shutdown` escalates
/// to `JoinHandle::abort`.
///
/// The actor receives `ShutdownRequested`, which cancels and joins its own
/// child tasks before returning. The timeout is an escalation for a wedged
/// provider, store, or task; engine child handles abort on drop, so escalating
/// cannot detach work that outlives the session.
pub(super) const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Bound on the session-level mutation drain, applied *after* the task
/// join/abort pass has stopped everything that could start a new mutation.
///
/// Deliberately far larger than [`SHUTDOWN_JOIN_TIMEOUT`]: that bound exists
/// for a wedged provider or store — work whose handle can be aborted — while
/// this one covers a `spawn_blocking` filesystem commit, which cannot be
/// aborted at all. What is being waited for here is a rename on local storage,
/// not a network deadline.
pub(super) const MUTATION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Which path a task's shutdown took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPath {
    /// Returned on its own, inside the bound, after the cancellation signal.
    Joined,
    /// Did not return inside the bound and was aborted.
    Aborted,
    /// Had already finished before shutdown began.
    AlreadyFinished,
}

/// Outcome of shutting down one owned task, named so a report reader does not
/// have to guess which task an `Aborted` belongs to.
#[derive(Debug)]
pub struct TaskOutcome {
    pub name: &'static str,
    pub path: ShutdownPath,
    /// Set when the task panicked, or (for `Aborted`) when the abort signal
    /// itself failed to land for a reason other than cancellation.
    pub failure: Option<String>,
}

/// What `RuntimeSession::shutdown` observed for every task it owned. Nothing
/// here is swallowed — a caller that ignores this report is choosing to, not
/// forced to by the API.
#[derive(Debug)]
pub struct ShutdownReport {
    pub tasks: Vec<TaskOutcome>,
    /// Outcomes for children whose ownership was closed before the root actor.
    pub child_cleanup: Option<CleanupReport>,
    /// What remained after the root actor and registered tasks had stopped.
    pub retained_children: Option<SupervisorDrainReport>,
    /// Whether every file mutation had finished by the time shutdown returned.
    ///
    /// Separate from `tasks` because it is not a task outcome: the actor's
    /// handle can report `Aborted` while a blocking commit it started is still
    /// running, and that difference is exactly what a caller about to restore
    /// the terminal and exit needs to know.
    pub mutations: MutationDrain,
    /// Whether all session background commands finished after shutdown closed admission.
    pub background: BackgroundDrain,
    /// The MCP servers that did not stop in time.
    pub running_mcp_servers: Vec<NamespaceId>,
}

impl Default for ShutdownReport {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            child_cleanup: None,
            retained_children: None,
            mutations: MutationDrain::Settled,
            background: BackgroundDrain::Settled,
            running_mcp_servers: Vec::new(),
        }
    }
}

impl ShutdownReport {
    /// True when every owned task returned on its own (or had already
    /// finished) with no panic, and no file mutation outlived the drain.
    /// False whenever an abort, a panic, or a still-running commit was
    /// observed — the interesting case worth logging or asserting on.
    pub fn all_clean(&self) -> bool {
        self.background == BackgroundDrain::Settled
            && self.running_mcp_servers.is_empty()
            && self.mutations == MutationDrain::Settled
            && self.child_cleanup.as_ref().is_none_or(|report| {
                report
                    .children
                    .iter()
                    .all(|child| matches!(&child.outcome, ChildCleanupOutcome::Finalized))
            })
            && self.retained_children.as_ref().is_none_or(|report| {
                report
                    .children
                    .iter()
                    .all(|child| matches!(&child.outcome, ChildCleanupOutcome::Finalized))
                    && report
                        .mutations
                        .iter()
                        .all(|(_, drain)| *drain == MutationDrain::Settled)
            })
            && self.tasks.iter().all(|task| {
                matches!(
                    task.path,
                    ShutdownPath::Joined | ShutdownPath::AlreadyFinished
                ) && task.failure.is_none()
            })
    }
}

/// Owns the interactive runtime's background tasks — the actor loop, the
/// event/control bridge, the tick source — plus the signal used to unwind
/// them.
///
/// Discarding a `JoinHandle` would leave shutdown to whatever happens when the
/// process exits and drops everything at once. `own_task` makes that ownership
/// explicit, and `shutdown` gives it a defined, observable end.
#[derive(Debug)]
pub struct RuntimeSession {
    runner: Arc<AgentRunner>,
    subagents: Option<SubagentRuntimeHandle>,
    mcp: Arc<McpRuntime>,
    event_rx: Option<mpsc::Receiver<AgentEvent>>,
    input_rx: Option<mpsc::Receiver<AgentInput>>,
    cancel_tx: watch::Sender<bool>,
    tasks: Vec<(&'static str, JoinHandle<()>)>,
    task_tx: TaskRegistrar,
    task_rx: mpsc::UnboundedReceiver<(&'static str, JoinHandle<()>)>,
}

/// A handle for registering a task with the session from somewhere that cannot
/// reach `&mut RuntimeSession` — effect execution, which runs inside the loop
/// while the session sits outside it.
///
/// Unbounded because registering must never make an effect wait: the volume is
/// one message per background operation a user starts, and the alternative to
/// sending is going back to detaching the task.
#[derive(Clone, Debug)]
pub struct TaskRegistrar(mpsc::UnboundedSender<(&'static str, JoinHandle<()>)>);

impl TaskRegistrar {
    /// Hand a spawned task to the session. Dropped on the floor with a log if
    /// the session is already gone, which means shutdown has passed the point
    /// where it could join anything anyway.
    /// A registrar over a caller-owned channel, so a test can observe what an
    /// effect hands over without standing up a whole [`RuntimeSession`].
    #[cfg(test)]
    pub(super) fn for_test(tx: mpsc::UnboundedSender<(&'static str, JoinHandle<()>)>) -> Self {
        Self(tx)
    }

    pub fn register(&self, name: &'static str, handle: JoinHandle<()>) {
        if self.0.send((name, handle)).is_err() {
            tracing::debug!(task = name, "task registered after the session ended");
        }
    }
}

impl RuntimeSession {
    pub fn new(parts: RuntimeParts) -> Self {
        let (task_tx, task_rx) = mpsc::unbounded_channel();
        Self {
            runner: parts.runner,
            subagents: parts.subagents,
            mcp: Arc::new(parts.mcp),
            event_rx: Some(parts.event_rx),
            input_rx: Some(parts.input_rx),
            cancel_tx: watch::Sender::new(false),
            tasks: Vec::new(),
            task_tx: TaskRegistrar(task_tx),
            task_rx,
        }
    }

    /// A registrar for tasks spawned outside `run_app`'s prologue. What it
    /// sends is drained by [`Self::shutdown`], so a task handed over this way
    /// is joined or aborted exactly like one passed to [`Self::own_task`].
    pub fn task_registrar(&self) -> TaskRegistrar {
        self.task_tx.clone()
    }

    pub fn runner(&self) -> &Arc<AgentRunner> {
        &self.runner
    }

    pub fn subagents(&self) -> Option<&SubagentRuntimeHandle> {
        self.subagents.as_ref()
    }

    pub fn mcp(&self) -> &Arc<McpRuntime> {
        &self.mcp
    }

    /// Takes the event channel's receiving half. `None` on a second call —
    /// the channel has exactly one consumer and this makes reuse a checked
    /// error instead of a silent second, dead receiver.
    pub fn take_event_rx(&mut self) -> Result<mpsc::Receiver<AgentEvent>> {
        self.event_rx
            .take()
            .context("runtime session event channel already taken")
    }

    /// Takes the agent-input channel's receiving half. See `take_event_rx`.
    pub fn take_input_rx(&mut self) -> Result<mpsc::Receiver<AgentInput>> {
        self.input_rx
            .take()
            .context("runtime session input channel already taken")
    }

    /// The signal `shutdown` fires. Background tasks that can safely drop
    /// their own work mid-flight (the bridge, the tick source) should race it
    /// against their normal work so shutdown can report `Joined` instead of
    /// `Aborted` for them. Tasks that own something unsafe to drop (the actor
    /// loop, which owns in-flight tool `JoinHandle`s) must not select on this
    /// — see `shutdown`'s doc comment for why the bounded abort is safe there
    /// specifically because it does *not* race the loop's own future.
    ///
    /// A `watch` channel, not a one-shot `Notify`: `Notify::notify_waiters`
    /// only wakes tasks already parked in `.notified()` and discards the
    /// signal otherwise, so a task that subscribes a moment late — exactly
    /// the ordering `tokio::spawn` gives no guarantee against — would miss
    /// it. `watch` keeps the latest value, so `changed()` fires for a
    /// subscriber no matter when it starts waiting relative to the send.
    pub fn cancel_signal(&self) -> watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    /// Registers a spawned background task under this session's ownership.
    /// Every task `run_app` spawns must be handed here — an un-registered
    /// task is exactly the ownership gap this type exists to close.
    pub fn own_task(&mut self, name: &'static str, handle: JoinHandle<()>) {
        self.tasks.push((name, handle));
    }

    /// Graceful, idempotent shutdown: safe to call whether a turn is in
    /// flight or not, and safe to call more than once (a second call simply
    /// reports an empty set of tasks, since the first drained them).
    ///
    /// Semantics chosen for quit: stop the actor rather than merely cancelling
    /// its current operation. The actor cancels and joins its own child tasks,
    /// preserving any partial assistant response the LLM task can save before
    /// it returns.
    ///
    /// Every owned task gets `SHUTDOWN_JOIN_TIMEOUT` to return before this
    /// escalates to `abort()`. The engine wraps its child handles in
    /// abort-on-drop ownership, so even escalation cannot orphan them.
    ///
    /// Filesystem mutations are drained *after* that pass, by the session
    /// rather than by the actor. The actor settles the supervisor itself when
    /// it processes `ShutdownRequested`, but that await sits inside the
    /// actor's own future: aborting the actor at the bound — or the actor
    /// exiting with an error before reaching the settle — drops the waiter
    /// while the tracked `spawn_blocking` commits keep running, since a
    /// blocking closure cannot be aborted. Draining here is the only place
    /// with ownership that survives both, and it runs last so nothing is left
    /// that could start another mutation.
    pub async fn shutdown(&mut self) -> ShutdownReport {
        // Close background command admission and signal termination first, so
        // jobs die even if the actor later needs to be force-aborted below.
        self.runner
            .execution_context()
            .background_commands()
            .close_admission();
        let mut report = ShutdownReport::default();
        if let Some(subagents) = &self.subagents {
            report.child_cleanup = Some(subagents.shutdown_all(SUBAGENT_JOIN_TIMEOUT).await);
        }
        // Best-effort: a loop whose task already died has no receiver left to
        // hear this. The join/abort below still observes its outcome.
        if let Err(error) = self.runner.shutdown().await {
            tracing::debug!(%error, "agent actor was already unavailable during shutdown");
        }
        // No receivers is not an error here — a headless-style caller that
        // never subscribed still gets its tasks joined/aborted below.
        let _ = self.cancel_tx.send(true);

        drain_registrations(&mut self.task_rx, &mut self.tasks);

        for (name, handle) in self.tasks.drain(..) {
            report.tasks.push(join_or_abort(name, handle).await);
        }
        if let Some(subagents) = &self.subagents {
            report.retained_children = Some(subagents.drain_retained(SUBAGENT_DRAIN_TIMEOUT).await);
        }
        report.mutations = self
            .runner
            .execution_context()
            .mutations()
            .settle_within(MUTATION_DRAIN_TIMEOUT)
            .await;
        if report.mutations == MutationDrain::StillRunning {
            tracing::warn!(
                timeout_ms = MUTATION_DRAIN_TIMEOUT.as_millis(),
                "a file mutation was still running when shutdown returned"
            );
        }
        report.background = self
            .runner
            .execution_context()
            .background_commands()
            .drain_within(MUTATION_DRAIN_TIMEOUT)
            .await;
        if report.background != BackgroundDrain::Settled {
            tracing::warn!("background commands did not drain before shutdown returned");
        }
        report.running_mcp_servers = self.shutdown_mcp().await;
        report
    }

    /// Ends the MCP servers and returns those that did not stop, which are also
    /// logged. Call it on its own only where something else than
    /// [`Self::shutdown`] has stopped the actor, which uses their tools.
    pub async fn shutdown_mcp(&self) -> Vec<NamespaceId> {
        self.mcp.manager.shutdown().await
    }
}

/// Close the registration channel, then move everything a [`TaskRegistrar`] has
/// already delivered into the owned-task list.
///
/// Called by `shutdown` before it joins anything, so a background operation
/// started on the loop's last iteration is still accounted for rather than
/// left running past the process.
///
/// Closing *first* is what makes the drain complete rather than merely
/// well-timed. A registration arriving after the drain but before the join loop
/// finished would otherwise sit in the queue: never joined, never aborted,
/// never logged — exactly the leak this type exists to close. After the close,
/// `TaskRegistrar::register` fails its send and says so.
fn drain_registrations(
    rx: &mut mpsc::UnboundedReceiver<(&'static str, JoinHandle<()>)>,
    tasks: &mut Vec<(&'static str, JoinHandle<()>)>,
) {
    rx.close();
    while let Ok(registration) = rx.try_recv() {
        tasks.push(registration);
    }
}

async fn join_or_abort(name: &'static str, mut handle: JoinHandle<()>) -> TaskOutcome {
    if handle.is_finished() {
        let failure = match handle.await {
            Ok(()) => None,
            Err(error) => Some(error.to_string()),
        };
        return TaskOutcome {
            name,
            path: ShutdownPath::AlreadyFinished,
            failure,
        };
    }

    match tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut handle).await {
        Ok(Ok(())) => TaskOutcome {
            name,
            path: ShutdownPath::Joined,
            failure: None,
        },
        Ok(Err(error)) => TaskOutcome {
            name,
            path: ShutdownPath::Joined,
            failure: Some(error.to_string()),
        },
        Err(_elapsed) => {
            handle.abort();
            let failure = match handle.await {
                Ok(()) => None,
                Err(error) if error.is_cancelled() => None,
                Err(error) => Some(error.to_string()),
            };
            TaskOutcome {
                name,
                path: ShutdownPath::Aborted,
                failure,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};

    use pluto_engine::agent::{Agent, AgentSpec, PromptTurnBudget, ToolFilter};
    use pluto_engine::config::CompactionMode;
    use pluto_engine::history::History;
    use pluto_engine::registry::Registry;
    use pluto_engine::runtime::ProviderReadiness;
    use pluto_engine::tools::ExecutionContext;
    use tempfile::TempDir;

    /// A real `RuntimeSession` over a real `AgentRunner` and a real
    /// `MutationSupervisor`, rooted at `workspace`.
    ///
    /// No provider and no tools: the drain under test is a property of the
    /// session's shutdown ordering, and the mutation is registered with the
    /// supervisor directly — the same supervisor `write_file` and `edit_file`
    /// spawn onto — rather than by driving a model turn.
    async fn test_session(workspace: &Path) -> RuntimeSession {
        let store = Arc::new(History::in_memory().await.expect("in-memory history"));
        let (event_tx, event_rx) = mpsc::channel(64);
        let (input_tx, input_rx) = mpsc::channel(64);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "test".to_string(),
            provider: "none".to_string(),
            system_prompt: "test".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        });
        let runner = Arc::new(AgentRunner::new(
            store,
            Registry::new(),
            Registry::new(),
            ExecutionContext::with_test_policy(workspace.to_path_buf()),
            event_tx,
            input_tx,
            spec,
        ));
        RuntimeSession::new(RuntimeParts {
            runner,
            event_rx,
            input_rx,
            context_tokens: 8_192,
            reasoning_effort: None,
            auto_approve: false,
            compaction_mode: CompactionMode::default(),
            provider_failures: Vec::new(),
            readiness: ProviderReadiness::Ready,
            subagents: None,
            delegation_capability: pluto_engine::tools::subagent::DelegationCapability {
                approvals: pluto_engine::tools::subagent::DelegationSupport::Unavailable,
            },
            capability_report: Default::default(),
            mcp: Default::default(),
        })
    }

    /// Park a mutation past its cancellation check for four times the join
    /// bound, then commit. This is the state the real `write_file`/`edit_file`
    /// workers reach: once past the check they finish the rename whatever the
    /// token says, and `spawn_blocking` gives no one the power to stop them.
    fn park_a_commit(session: &RuntimeSession, target: PathBuf) -> JoinHandle<()> {
        session
            .runner()
            .execution_context()
            .mutations()
            .spawn(move || {
                std::thread::sleep(SHUTDOWN_JOIN_TIMEOUT * 4);
                std::fs::write(&target, b"committed").expect("commit");
            })
            .expect("mutation admission is open")
    }

    /// The actor settles the supervisor when it handles
    /// `ShutdownRequested`, but that await lives inside the actor's own
    /// future: the escalation to `abort()` at the join bound drops the waiter
    /// while the blocking commit runs on. Shutdown must not report back until
    /// the filesystem is quiet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_waits_for_a_commit_that_outlives_the_task_abort() {
        let workspace = TempDir::new().expect("workspace");
        let committed = workspace.path().join("committed.txt");
        let mut session = test_session(workspace.path()).await;
        let worker = park_a_commit(&session, committed.clone());

        // Stands in for the actor: owned by the session and never returning on
        // its own, so the join pass has to escalate exactly as it does when
        // the real actor is still inside its own settle.
        session.own_task("actor", tokio::spawn(std::future::pending::<()>()));

        let report = session.shutdown().await;

        assert!(
            committed.exists(),
            "shutdown returned before the mutation committed"
        );
        // The drain can see the end of the work before the handle does.
        worker.await.expect("the commit worker");
        assert_eq!(report.mutations, MutationDrain::Settled);
        // The abort still happened and is still reported — the drain does not
        // launder it into a clean shutdown.
        assert_eq!(report.tasks[0].path, ShutdownPath::Aborted);
        assert!(!report.all_clean());
    }

    /// The same guarantee when the actor never reaches its own `settle()` at
    /// all. An actor that exits with an error returns before processing
    /// `ShutdownRequested`, so every settle inside `run_loop` is skipped and
    /// the session-level drain is the only thing left holding the commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_drains_the_commit_when_the_actor_exited_early() {
        let workspace = TempDir::new().expect("workspace");
        let committed = workspace.path().join("committed.txt");
        let mut session = test_session(workspace.path()).await;
        let worker = park_a_commit(&session, committed.clone());

        // Already gone by the time shutdown looks: the error exit, which
        // reaches none of `run_loop`'s settle calls.
        let actor = tokio::spawn(async {});
        while !actor.is_finished() {
            tokio::task::yield_now().await;
        }
        session.own_task("actor", actor);

        let report = session.shutdown().await;

        assert!(
            committed.exists(),
            "shutdown returned before the mutation committed"
        );
        // The drain can see the end of the work before the handle does.
        worker.await.expect("the commit worker");
        assert_eq!(report.tasks[0].path, ShutdownPath::AlreadyFinished);
        assert_eq!(report.mutations, MutationDrain::Settled);
        assert!(report.all_clean());
    }

    /// The drain has to run *after* the join/abort pass, not before it. A task
    /// that is still alive can start a mutation, so draining first leaves the
    /// supervisor reopened and the new commit untracked by the time shutdown
    /// returns — which is the production shape: the actor is mid-turn and its
    /// tool spawns a write while the session is unwinding.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_mutation_started_during_shutdown_is_still_drained() {
        let workspace = TempDir::new().expect("workspace");
        let committed = workspace.path().join("committed.txt");
        let mut session = test_session(workspace.path()).await;

        let mutations = session.runner().execution_context().mutations().clone();
        let target = committed.clone();
        let mut cancel = session.cancel_signal();
        session.own_task(
            "actor",
            tokio::spawn(async move {
                let _ = cancel.changed().await;
                // Inside the join bound, so the join pass is still waiting on
                // this task when the mutation is registered.
                tokio::time::sleep(SHUTDOWN_JOIN_TIMEOUT / 10).await;
                mutations
                    .spawn(move || {
                        std::thread::sleep(SHUTDOWN_JOIN_TIMEOUT * 3);
                        std::fs::write(&target, b"committed").expect("commit");
                    })
                    .expect("mutation admission is open");
                std::future::pending::<()>().await;
            }),
        );

        let report = session.shutdown().await;

        assert!(
            committed.exists(),
            "a mutation started during shutdown escaped the drain"
        );
        assert_eq!(report.mutations, MutationDrain::Settled);
    }

    /// A commit that outlasts even the drain bound is reported as still
    /// running rather than counted as a clean shutdown. There is no way to
    /// stop a blocking worker, so the honest options are to wait or to say so;
    /// it must not silently return `Settled`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_commit_outlasting_the_drain_bound_is_reported_not_hidden() {
        let workspace = TempDir::new().expect("workspace");
        let mut session = test_session(workspace.path()).await;
        // Released by a send, but with its own ceiling: a worker parked on an
        // unconditional barrier survives a failing assertion below and wedges
        // the whole test binary, since the blocking pool cannot be aborted.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker = session
            .runner()
            .execution_context()
            .mutations()
            .spawn(move || {
                let _ = release_rx.recv_timeout(MUTATION_DRAIN_TIMEOUT * 4);
            })
            .expect("mutation admission is open");

        let report = tokio::time::timeout(MUTATION_DRAIN_TIMEOUT * 3, session.shutdown())
            .await
            .expect("the drain must be bounded, not indefinite");

        assert_eq!(report.mutations, MutationDrain::StillRunning);
        assert!(!report.all_clean());
        assert!(!worker.is_finished());

        let _ = release_tx.send(());
        worker.await.expect("worker");
    }

    /// A task registered from inside the loop is picked up by the drain and
    /// therefore reaches the join/abort pass, rather than being detached and
    /// left to outlive the process. `/provider add` spawns exactly such a
    /// task, and it writes `~/.pluto/config.toml`.
    #[tokio::test]
    async fn a_registered_task_is_collected_before_shutdown_joins() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let registrar = TaskRegistrar(tx);
        registrar.register("provider_setup", tokio::spawn(std::future::pending::<()>()));

        let mut tasks = Vec::new();
        drain_registrations(&mut rx, &mut tasks);

        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].0, "provider_setup");
        // It is a real, still-running task, so the pass has to escalate to an
        // abort — which is the point: the report says so instead of the task
        // vanishing with the process.
        let (name, handle) = tasks.pop().unwrap();
        assert_eq!(
            join_or_abort(name, handle).await.path,
            ShutdownPath::Aborted
        );
    }

    /// Once the drain has run, a further registration is refused rather than
    /// queued. A queued-but-unjoined handle is the leak this type exists to
    /// close: the drain happens once, before the join loop, so anything landing
    /// after it would never be joined, aborted, or reported.
    #[tokio::test]
    async fn registering_after_the_drain_is_refused_rather_than_queued() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let registrar = TaskRegistrar(tx);

        let mut tasks = Vec::new();
        drain_registrations(&mut rx, &mut tasks);
        assert!(tasks.is_empty());

        registrar.register("late", tokio::spawn(std::future::pending::<()>()));

        // Refused at the send, so nothing is sitting in the queue for a second
        // drain to have to find.
        drain_registrations(&mut rx, &mut tasks);
        assert!(
            tasks.is_empty(),
            "a post-drain registration must not be silently queued"
        );
    }

    /// Registering against a session that has already gone is a logged no-op,
    /// not a panic. A background operation can outlive the receiver, and an
    /// effect has nowhere to propagate an error to.
    #[test]
    fn registering_after_the_session_ended_is_not_fatal() {
        let (tx, rx) = mpsc::unbounded_channel::<(&'static str, JoinHandle<()>)>();
        let registrar = TaskRegistrar(tx);
        drop(rx);

        registrar.register(
            "late",
            tokio::runtime::Runtime::new().unwrap().spawn(async {}),
        );
    }

    /// A task that returns as soon as it observes the cancel signal is
    /// reported `Joined`, not escalated to `Aborted` — the whole point of
    /// racing the signal instead of always waiting out the bound. The send
    /// happens after the task is spawned, exercising the exact "signal
    /// arrives before the subscriber starts waiting" ordering that a plain
    /// `Notify` would drop.
    #[tokio::test]
    async fn a_task_that_notices_cancellation_joins_cleanly() {
        let cancel_tx = watch::Sender::new(false);
        let mut waiter = cancel_tx.subscribe();
        let handle = tokio::spawn(async move {
            let _ = waiter.changed().await;
        });
        let _ = cancel_tx.send(true);
        let outcome = join_or_abort("cooperative", handle).await;
        assert_eq!(outcome.path, ShutdownPath::Joined);
        assert!(outcome.failure.is_none());
    }

    /// A task that ignores the signal (`std::future::pending` stands in for
    /// "this task will never return on its own" — no clock involved, so the
    /// bound always wins deterministically) is aborted once the bound
    /// elapses, and the abort is reported — not silently dropped.
    #[tokio::test]
    async fn a_task_that_never_returns_is_aborted_and_reported() {
        let handle = tokio::spawn(std::future::pending::<()>());
        let outcome = join_or_abort("stubborn", handle).await;
        assert_eq!(outcome.path, ShutdownPath::Aborted);
    }

    /// A task that already finished before shutdown looked at it is reported
    /// as such, distinct from a task that had to be joined or aborted.
    #[tokio::test]
    async fn an_already_finished_task_is_reported_as_such() {
        let handle = tokio::spawn(async {});
        // Give the spawned task a chance to actually complete before
        // shutdown inspects it.
        tokio::task::yield_now().await;
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
        let outcome = join_or_abort("quick", handle).await;
        assert_eq!(outcome.path, ShutdownPath::AlreadyFinished);
    }
}
