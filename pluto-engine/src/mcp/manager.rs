//! Starts the servers of a session and ends them with it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::environment::{ServerEnvironment, UserEnvironment};
use super::process::ServerProcess;
use super::rmcp_client::connect_streams;
use super::secrets::KnownSecrets;
use super::{
    McpConnection, McpError, McpServerConfig, McpServerError, McpServerFailure, McpServerSet,
    McpServerSource, McpSession, McpTransport, McpTransportKind, StdioServer,
};
use crate::credentials::SecretString;
use crate::tools::NamespaceId;

/// How long [`McpManager::shutdown`] takes at most, however many servers there
/// are. It leaves time after both graces for the processes to be killed.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(8);
/// How long to wait for the last error output of a server that has ended.
const STDERR_WAIT: Duration = Duration::from_millis(200);

/// The servers of one runtime, as its host knows them. The default has none.
#[derive(Debug, Clone, Default)]
pub struct McpRuntimeInput {
    /// Without it nothing is started and no failure is reported.
    pub enabled: bool,
    pub servers: McpServerSet,
}

impl McpRuntimeInput {
    /// Whether a runtime with this input starts any server.
    pub fn starts_servers(&self) -> bool {
        let mut servers = self.servers.servers.iter();
        self.enabled && servers.any(|(_, server)| server.enabled())
    }
}

/// What came of the servers of one runtime. The default has none.
#[derive(Debug, Default)]
pub struct McpRuntime {
    /// Whoever takes the runtime apart has to keep this: without it the servers
    /// are killed.
    pub manager: McpManager,
    /// The usable servers with their tools, in the order of their keys.
    pub servers: Vec<McpServerSession>,
    /// The entries that cannot be used, in the order of their names.
    pub failures: Vec<McpServerFailure>,
}

#[derive(Debug)]
pub struct McpServerSession {
    pub key: NamespaceId,
    pub source: McpServerSource,
    pub session: McpSession,
}

/// Owns the servers of one session, their processes included.
///
/// [`Self::shutdown`] is how a session ends them. Dropping the manager instead
/// kills their processes at once.
#[derive(Debug, Default)]
pub struct McpManager {
    servers: Vec<RunningServer>,
}

#[derive(Debug)]
struct RunningServer {
    key: NamespaceId,
    connection: Arc<dyn McpConnection>,
    secrets: Arc<KnownSecrets>,
    process: Mutex<ServerProcess>,
}

impl McpRuntime {
    /// Starts all enabled servers at once in the workspace, each within its own
    /// startup timeout. A server that cannot be used is a failure and stops no
    /// other.
    ///
    /// Dropping the future kills what it has started.
    pub(crate) async fn start(input: McpRuntimeInput, workspace: &Path) -> Self {
        if !input.enabled {
            return Self::default();
        }
        let user = UserEnvironment::of_this_process();
        Self::start_for(input.servers, workspace, &user).await
    }

    async fn start_for(set: McpServerSet, workspace: &Path, user: &UserEnvironment) -> Self {
        let enabled = set.servers.iter().filter(|(_, server)| server.enabled());
        let started = join_all(enabled.map(async |(source, server)| {
            let started = RunningServer::start(server, workspace, user).await;
            (*source, server.key().clone(), started)
        }));
        let mut runtime = Self {
            failures: set.failures.clone(),
            ..Self::default()
        };
        for (source, key, started) in started.await {
            match started {
                Ok((server, session)) => {
                    runtime.manager.servers.push(server);
                    runtime.servers.push(McpServerSession {
                        key,
                        source,
                        session,
                    });
                }
                Err(reason) => {
                    let failure = McpServerFailure::new(key.as_str(), [source], reason);
                    runtime.failures.push(failure);
                }
            }
        }
        runtime
            .failures
            .sort_by(|left, right| left.server().cmp(right.server()));
        for failure in &runtime.failures {
            tracing::warn!(%failure, "an MCP server is left out");
        }
        runtime
    }
}

impl RunningServer {
    async fn start(
        server: &McpServerConfig,
        workspace: &Path,
        user: &UserEnvironment,
    ) -> Result<(Self, McpSession), McpServerError> {
        let stdio = match server.transport() {
            McpTransport::Stdio(stdio) => stdio,
            McpTransport::StreamHttp(_) => {
                return Err(McpServerError::UnsupportedTransport(
                    McpTransportKind::StreamHttp,
                ));
            }
        };
        let environment = ServerEnvironment::resolve(stdio, user)?;
        let secrets = Arc::new(known_secrets(stdio, &environment));
        let (mut process, (input, output)) = ServerProcess::spawn(stdio, &environment, workspace)?;
        match connect_streams(server, Arc::clone(&secrets), output, input).await {
            Ok(session) => {
                let running = Self {
                    key: server.key().clone(),
                    connection: Arc::clone(&session.connection),
                    secrets,
                    process: Mutex::new(process),
                };
                Ok((running, session))
            }
            Err(error) => {
                if !process.kill().await {
                    tracing::warn!(server = %server.key(), "a failed MCP server is still running");
                }
                let deadline = Instant::now() + STDERR_WAIT;
                log_stderr(server.key(), &mut process, &secrets, deadline).await;
                Err(without_race(error))
            }
        }
    }

    async fn stop(&self, deadline: Instant) -> bool {
        let mut process = self.process.lock().await;
        let stopped = process.stop(self.connection.close(), deadline).await;
        let deadline = deadline.min(Instant::now() + STDERR_WAIT);
        log_stderr(&self.key, &mut process, &self.secrets, deadline).await;
        stopped
    }
}

/// The values of the entry, and its arguments, because people also pass secrets
/// there, as `--token=value` too.
fn known_secrets(server: &StdioServer, environment: &ServerEnvironment) -> KnownSecrets {
    let arguments = server.args().iter().flat_map(|argument| {
        let value = argument.expose().split_once('=').map(|(_, value)| value);
        [Some(argument.clone()), value.map(SecretString::from)]
    });
    let configured = environment.configured_values().cloned();
    KnownSecrets::new(configured.chain(arguments.flatten()))
}

/// Writing to a server that has just ended can fail before its output is seen
/// to be closed. Which of the two comes first says nothing.
fn without_race(error: McpServerError) -> McpServerError {
    match error {
        McpServerError::Handshake(McpError::SendFailed) => {
            McpServerError::Handshake(McpError::ConnectionClosed)
        }
        McpServerError::ListTools(McpError::SendFailed) => {
            McpServerError::ListTools(McpError::ConnectionClosed)
        }
        error => error,
    }
}

async fn log_stderr(
    key: &NamespaceId,
    process: &mut ServerProcess,
    secrets: &KnownSecrets,
    deadline: Instant,
) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let stderr = process.stderr(secrets, deadline).await;
    if !stderr.is_empty() {
        tracing::debug!(server = %key, %stderr, "the end of the error output of an MCP server");
    }
}

impl McpManager {
    /// Ends all servers at once and waits for that, for at most 8 seconds.
    /// Returns the servers of which a process is still running then.
    ///
    /// Call it once nothing uses the tools any more. A second call only looks
    /// after the servers that are left.
    pub async fn shutdown(&self) -> Vec<NamespaceId> {
        self.shutdown_within(SHUTDOWN_LIMIT).await
    }

    async fn shutdown_within(&self, limit: Duration) -> Vec<NamespaceId> {
        let deadline = Instant::now() + limit;
        let stopped = join_all(self.servers.iter().map(|server| server.stop(deadline))).await;
        let running: Vec<_> = self
            .servers
            .iter()
            .zip(stopped)
            .filter(|(_, stopped)| !stopped)
            .map(|(server, _)| server.key.clone())
            .collect();
        for server in &running {
            tracing::warn!(%server, "an MCP server is still running after the shutdown");
        }
        running
    }
}

#[cfg(all(test, unix))]
mod tests;
