//! The signals that end a host in an orderly way while it runs MCP servers.
//! Their default effect would leave the servers behind.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use pluto_engine::mcp::McpRuntime;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Longer than an orderly end takes, unless most of its parts reach their own
/// limits.
const EXIT_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndSignal {
    Hangup,
    Interrupt,
    Terminate,
}

impl EndSignal {
    const ALL: [Self; 3] = [Self::Hangup, Self::Interrupt, Self::Terminate];

    /// The same on every Unix.
    const fn number(self) -> i32 {
        match self {
            Self::Hangup => 1,
            Self::Interrupt => 2,
            Self::Terminate => 15,
        }
    }

    /// What a shell reports for a process that the signal has killed.
    pub const fn exit_code(self) -> i32 {
        128 + self.number()
    }

    /// Takes its default effect from the signal, for as long as the process
    /// lives, and returns what waits for it. `None` leaves the signal alone.
    #[cfg(unix)]
    fn listen(self) -> Option<impl Future<Output = ()> + Send + 'static> {
        use tokio::signal::unix::{SignalKind, signal};

        // `nohup` and shells start a process like this if it has to survive
        // the signal.
        if is_ignored(self.number()) {
            return None;
        }
        match signal(SignalKind::from_raw(self.number())) {
            Ok(mut arrivals) => Some(async move {
                arrivals.recv().await;
            }),
            Err(error) => {
                tracing::warn!(%error, signal = ?self, "this signal will not stop the MCP servers");
                None
            }
        }
    }

    #[cfg(not(unix))]
    fn listen(self) -> Option<std::future::Ready<()>> {
        None
    }
}

#[cfg(unix)]
fn is_ignored(signal: i32) -> bool {
    let mut current = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: without a new action the call only writes the current one, and
    // it is read only if that succeeded.
    unsafe {
        libc::sigaction(signal, std::ptr::null(), current.as_mut_ptr()) == 0
            && current.assume_init().sa_sigaction == libc::SIG_IGN
    }
}

/// The first of the signals that has arrived since [`Self::listen`]. Later ones
/// change nothing.
#[derive(Debug, Clone)]
pub(super) struct EndSignals {
    /// `None` without servers: then no signal has been touched.
    first: Option<watch::Receiver<Option<EndSignal>>>,
}

impl EndSignals {
    /// Call it once, before any server starts. Without servers it does nothing.
    pub fn listen(starts_mcp_servers: bool) -> Self {
        // No local server can run on other systems.
        if !starts_mcp_servers || cfg!(not(unix)) {
            return Self { first: None };
        }
        let (sender, first) = watch::channel(None);
        for signal in EndSignal::ALL {
            let Some(arrival) = signal.listen() else {
                continue;
            };
            let sender = sender.clone();
            tokio::spawn(async move {
                arrival.await;
                sender.send_if_modified(|first| {
                    let is_first = first.is_none();
                    first.get_or_insert(signal);
                    is_first
                });
            });
        }
        Self { first: Some(first) }
    }

    pub fn arrived(&self) -> Option<EndSignal> {
        self.first.as_ref().and_then(|first| *first.borrow())
    }

    /// Resolves at once if a signal has arrived already.
    pub async fn received(&self) -> EndSignal {
        if let Some(mut first) = self.first.clone()
            && let Ok(signal) = first.wait_for(Option::is_some).await
            && let Some(signal) = *signal
        {
            return signal;
        }
        std::future::pending().await
    }

    /// What cancels the prompt of `pluto run`, which handles an interrupt also
    /// without servers.
    pub async fn prompt_cancelled(&self) -> Result<EndSignal> {
        if self.first.is_some() {
            return Ok(self.received().await);
        }
        tokio::signal::ctrl_c()
            .await
            .context("unable to install cancellation handler")?;
        Ok(EndSignal::Interrupt)
    }

    /// Ends the servers and the process if a signal has not done so in time.
    ///
    /// The host cannot do that itself while its thread is blocked, as it is by a
    /// terminal that takes no more output.
    pub fn limit_exit(&self, servers: &Arc<McpRuntime>) -> ExitLimit {
        let signals = self.clone();
        let servers = Arc::downgrade(servers);
        ExitLimit(tokio::spawn(async move {
            let signal = signals.received().await;
            tokio::time::sleep(EXIT_LIMIT).await;
            tracing::warn!(?signal, "the orderly end took too long");
            if let Some(servers) = servers.upgrade() {
                servers.manager.shutdown().await;
            }
            std::process::exit(signal.exit_code());
        }))
    }
}

/// Dropping it lifts the limit.
#[must_use]
#[derive(Debug)]
pub(super) struct ExitLimit(JoinHandle<()>);

impl Drop for ExitLimit {
    fn drop(&mut self) {
        self.0.abort();
    }
}
