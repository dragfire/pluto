use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use pluto_engine::agent::{Agent, AgentEvent, AgentInput, AgentRunner};
use pluto_engine::providers::LlmProviderRegistry;
use pluto_engine::store::SqliteStore;
use pluto_engine::tools::{ExecutionContext, ToolRegistry};

/// Bound on graceful shutdown: how long a registered background task gets to
/// notice cancellation and return before `RuntimeSession::shutdown` escalates
/// to `JoinHandle::abort`.
///
/// The bound is short by design, not generous: `abort()` only takes effect at
/// the task's next `.await` point, and by the time the bound elapses the
/// actor loop (see `AgentRunner::run_loop`) has already processed the
/// `CancelRequested` this shutdown sent — a purely in-process, synchronous
/// step (aborting its own tool/LLM `JoinHandle`s) with no I/O in the way. The
/// bound exists to give the scheduler a turn to run that step, not to wait out
/// a slow operation; a tool that ignores cancellation and keeps writing is the
/// engine's `CancelRequested` handling aborting it directly, not this bound.
pub(super) const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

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
#[derive(Debug, Default)]
pub struct ShutdownReport {
    pub tasks: Vec<TaskOutcome>,
}

impl ShutdownReport {
    /// True when every owned task returned on its own (or had already
    /// finished) with no panic. False whenever an abort or a panic was
    /// needed — the interesting case worth logging or asserting on.
    pub fn all_clean(&self) -> bool {
        self.tasks.iter().all(|task| {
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
/// Before this type, those tasks were spawned and their `JoinHandle`s
/// discarded (`event_loop::run_app` bound the actor handle to `_loop_task`
/// and never awaited it); shutdown was whatever happened when the process
/// exited and dropped everything at once. `own_task` makes that ownership
/// explicit, and `shutdown` gives it a defined, observable end.
pub struct RuntimeSession {
    pub runner: Arc<AgentRunner<SqliteStore>>,
    pub event_rx: Option<mpsc::Receiver<AgentEvent>>,
    pub input_rx: Option<mpsc::Receiver<AgentInput>>,
    cancel_tx: watch::Sender<bool>,
    tasks: Vec<(&'static str, JoinHandle<()>)>,
}

pub fn assemble(
    store: Arc<SqliteStore>,
    providers: LlmProviderRegistry,
    tools: ToolRegistry,
    execution_context: ExecutionContext,
    agent: Arc<dyn Agent>,
    model_switch: pluto_engine::agent::ModelSwitchResolver,
) -> RuntimeSession {
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(
        AgentRunner::new(
            store,
            providers,
            tools,
            execution_context,
            event_tx,
            input_tx,
            agent,
        )
        .with_model_switching(model_switch),
    );

    RuntimeSession {
        runner,
        event_rx: Some(event_rx),
        input_rx: Some(input_rx),
        cancel_tx: watch::Sender::new(false),
        tasks: Vec::new(),
    }
}

impl RuntimeSession {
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
    /// Semantics chosen for quit: cancel first, don't wait for an in-flight
    /// turn to finish. The user asked to leave; making them wait for a model
    /// response first would turn a keypress into a hang. `runner.cancel()`
    /// reuses the exact `CancelRequested` protocol Ctrl-C already drives
    /// mid-turn (see `AgentEvent::TurnCancelled` / `BusyState::Cancelling` in
    /// `ui::model`) rather than inventing a second cancellation path.
    ///
    /// After that signal, every owned task gets `SHUTDOWN_JOIN_TIMEOUT` to
    /// return before this escalates to `abort()`. The actor loop's task is
    /// never selected against the cancel signal directly — only bounded-timed
    /// out and then `abort()`-ed — because `run_loop`'s own `CancelRequested`
    /// handling is what aborts its in-flight tool/LLM tasks; racing a
    /// `select!` against that future would risk dropping it mid-turn, before
    /// that cleanup ran, orphaning a tool still writing. Letting the bound
    /// elapse first, then hard-aborting, means the abort only ever lands on
    /// the loop while it is parked on `input_rx.recv().await` — after its own
    /// cleanup already ran.
    pub async fn shutdown(&mut self) -> ShutdownReport {
        // Best-effort: a turn that is already idle has nothing to cancel, and
        // a loop whose task already died has no receiver left to hear this —
        // either way there is nothing further shutdown can do about it, and
        // the join/abort below still runs.
        let _ = self.runner.cancel().await;
        // No receivers is not an error here — a headless-style caller that
        // never subscribed still gets its tasks joined/aborted below.
        let _ = self.cancel_tx.send(true);

        let mut report = ShutdownReport::default();
        for (name, handle) in self.tasks.drain(..) {
            report.tasks.push(join_or_abort(name, handle).await);
        }
        report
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
