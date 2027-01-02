//! Starts the servers of a session and ends them with it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::environment::{ServerEnvironment, UserEnvironment};
use super::http::{self, Headers};
use super::process::ServerProcess;
use super::rmcp_client::{connect_http, connect_streams};
use super::secrets::KnownSecrets;
use super::{
    EnvVarName, HttpServer, McpConfig, McpConnection, McpError, McpFingerprintError,
    McpLiteralServer, McpProjectConfig, McpServerConfig, McpServerError, McpServerFailure,
    McpServerSet, McpServerSource, McpSession, McpToolLoading, McpToolLoadingDecision,
    McpTransport, McpTransportKind, StdioServer, merge_sources,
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
    enabled: bool,
    tool_loading: McpToolLoading,
    servers: McpServerSet,
    named_variables: BTreeSet<EnvVarName>,
    untrusted: Vec<UntrustedServer>,
}

impl From<&McpConfig> for McpRuntimeInput {
    fn from(config: &McpConfig) -> Self {
        Self {
            enabled: config.enabled,
            tool_loading: config.tool_loading,
            servers: merge_sources([(McpServerSource::GlobalConfig, config.servers())]),
            named_variables: config.named_variables(),
            untrusted: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct UntrustedServer {
    pub(super) name: String,
    pub(super) transport: McpTransportKind,
}

impl McpRuntimeInput {
    /// Admits project servers only when their in-memory configuration matches
    /// an approval bound to the same server name.
    pub fn with_project(
        config: &McpConfig,
        project: McpProjectConfig,
        approved: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, McpFingerprintError> {
        Self::builder(config, approved)
            .with_project(project)
            .build()
    }

    pub fn builder(
        config: &McpConfig,
        approved: impl IntoIterator<Item = (String, String)>,
    ) -> McpRuntimeInputBuilder<'_> {
        McpRuntimeInputBuilder {
            config,
            project: None,
            approved: approved.into_iter().collect(),
            session_servers: Vec::new(),
        }
    }

    /// Restricts this input without overriding a disabled MCP configuration.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled &= enabled;
        self
    }

    pub fn untrusted_project_servers(&self) -> impl Iterator<Item = (&str, McpTransportKind)> {
        self.untrusted
            .iter()
            .map(|server| (server.name.as_str(), server.transport))
    }

    /// The variables to keep from `bash`.
    pub(crate) fn hidden_variables(&self) -> impl Iterator<Item = String> {
        self.named_variables.iter().map(ToString::to_string)
    }

    /// Whether a runtime with this input starts any server, or connects to one.
    /// Either has to be ended with it.
    pub fn starts_servers(&self) -> bool {
        self.starting().next().is_some()
    }

    fn starting(&self) -> impl Iterator<Item = &NamespaceId> {
        self.servers
            .servers
            .iter()
            .filter(|(_, server)| self.enabled && server.enabled())
            .map(|(_, server)| server.key())
    }

    /// What a host tells the user before a start, which can take as long as the
    /// longest startup timeout. `None` if no server starts.
    pub fn startup_notice(&self) -> Option<String> {
        const NAMED: usize = 5;

        let servers: Vec<_> = self.starting().map(NamespaceId::as_str).collect();
        let named = servers.iter().take(NAMED).copied().collect::<Vec<_>>();
        let named = named.join(", ");
        match servers.len() {
            0 => None,
            1 => Some(format!("Starting the MCP server {named} ...")),
            count if count <= NAMED => Some(format!("Starting the MCP servers {named} ...")),
            count => Some(format!(
                "Starting the MCP servers {named}, and {} more ...",
                count - NAMED
            )),
        }
    }
}

#[derive(Debug)]
pub struct McpRuntimeInputBuilder<'a> {
    config: &'a McpConfig,
    project: Option<McpProjectConfig>,
    approved: BTreeSet<(String, String)>,
    session_servers: Vec<McpLiteralServer>,
}

impl McpRuntimeInputBuilder<'_> {
    pub fn with_project(mut self, project: McpProjectConfig) -> Self {
        self.project = Some(project);
        self
    }

    pub fn with_session_servers(
        mut self,
        servers: impl IntoIterator<Item = McpLiteralServer>,
    ) -> Self {
        self.session_servers.extend(servers);
        self
    }

    pub fn build(self) -> Result<McpRuntimeInput, McpFingerprintError> {
        let project = self.project.unwrap_or_default();
        let (global_servers, global_failures) = self.config.servers();
        let mut session_servers = Vec::new();
        let mut session_failures = Vec::new();
        for candidate in self.session_servers {
            let name = candidate.name().to_string();
            let key = candidate.key().clone();
            match self.config.server_from_literal(candidate) {
                Ok(server) => session_servers.push(server),
                Err(reason) => session_failures.push(McpServerFailure::new_for_key(
                    &name,
                    key,
                    [McpServerSource::AcpSession],
                    reason,
                )),
            }
        }
        let all = merge_sources([
            (
                McpServerSource::GlobalConfig,
                (global_servers, global_failures),
            ),
            (
                McpServerSource::ProjectFile,
                (project.servers().to_vec(), project.failures().to_vec()),
            ),
            (
                McpServerSource::AcpSession,
                (session_servers, session_failures),
            ),
        ]);
        let mut servers = Vec::new();
        let mut untrusted = Vec::new();
        let mut named_variables = self.config.named_variables();
        for (source, server) in all.servers {
            match source {
                McpServerSource::GlobalConfig => servers.push((source, server)),
                McpServerSource::ProjectFile => {
                    let name = server.key().as_str().to_string();
                    let fingerprint = server.trust_fingerprint()?;
                    let is_approved = self.approved.contains(&(name.clone(), fingerprint));
                    if is_approved {
                        named_variables.extend(server.named_variables());
                    }
                    if is_approved || !server.enabled() {
                        servers.push((source, server));
                    } else {
                        untrusted.push(UntrustedServer {
                            name,
                            transport: server.transport().kind(),
                        });
                    }
                }
                McpServerSource::AcpSession => {
                    named_variables.extend(server.named_variables());
                    servers.push((source, server));
                }
            }
        }
        Ok(McpRuntimeInput {
            enabled: self.config.enabled,
            tool_loading: self.config.tool_loading,
            servers: McpServerSet {
                servers,
                failures: all.failures,
            },
            named_variables,
            untrusted,
        })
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
    /// The servers that nobody wanted to start, in the order of their names.
    pub(super) disabled: Vec<DisabledServer>,
    pub(super) untrusted: Vec<UntrustedServer>,
    pub(crate) tool_loading: McpToolLoading,
    /// Set when the tools are registered.
    pub(crate) tool_loading_decision: McpToolLoadingDecision,
}

#[derive(Debug)]
pub struct McpServerSession {
    pub key: NamespaceId,
    pub source: McpServerSource,
    pub transport: McpTransportKind,
    /// Its tools are only here until they are in the tool registry.
    pub session: McpSession,
    /// How many of its tools are in the tool registry.
    pub registered: usize,
}

#[derive(Debug)]
pub(super) struct DisabledServer {
    pub(super) name: String,
    pub(super) transport: Option<McpTransportKind>,
}

/// Owns the servers of one session, their processes included.
///
/// [`Self::shutdown`] is how a session ends them. Dropping the manager instead
/// kills their processes at once, and waits for no server at a URL.
#[derive(Debug, Default)]
pub struct McpManager {
    servers: Vec<RunningServer>,
}

#[derive(Debug)]
struct RunningServer {
    key: NamespaceId,
    connection: Arc<dyn McpConnection>,
    host: ServerHost,
}

#[derive(Debug)]
enum ServerHost {
    /// A child process of Pluto.
    Process {
        process: Box<Mutex<ServerProcess>>,
        secrets: Arc<KnownSecrets>,
    },
    /// Whatever listens at its URL.
    Remote,
}

impl McpRuntime {
    /// Starts all enabled servers at once in the workspace, each within its own
    /// startup timeout. A server that cannot be used is a failure and stops no
    /// other.
    ///
    /// Dropping the future kills what it has started.
    pub(crate) async fn start(input: McpRuntimeInput, workspace: &Path) -> Self {
        let runtime = if input.enabled {
            let user = UserEnvironment::of_this_process();
            Self::start_for(input.servers, input.untrusted, workspace, &user).await
        } else {
            Self::without_start(input.servers, input.untrusted, true)
        };
        Self {
            tool_loading: input.tool_loading,
            ..runtime
        }
    }

    /// How the model gets the tool definitions in this session.
    pub fn tool_loading_decision(&self) -> McpToolLoadingDecision {
        self.tool_loading_decision
    }

    /// Every entry is disabled, also one that could not be used.
    fn without_start(
        set: McpServerSet,
        untrusted: Vec<UntrustedServer>,
        treat_untrusted_as_disabled: bool,
    ) -> Self {
        let servers = set.servers.iter().map(|(_, server)| DisabledServer {
            name: server.key().to_string(),
            transport: Some(server.transport().kind()),
        });
        let failures = set.failures.iter().map(|failure| DisabledServer {
            name: failure.server().to_string(),
            transport: failure.transport(),
        });
        let (project_disabled, untrusted) = if treat_untrusted_as_disabled {
            (
                untrusted
                    .into_iter()
                    .map(|server| DisabledServer {
                        name: server.name,
                        transport: Some(server.transport),
                    })
                    .collect::<Vec<_>>(),
                Vec::new(),
            )
        } else {
            (Vec::new(), untrusted)
        };
        let mut disabled: Vec<_> = servers.chain(failures).chain(project_disabled).collect();
        disabled.sort_by(|left, right| left.name.cmp(&right.name));
        Self {
            disabled,
            untrusted,
            ..Self::default()
        }
    }

    async fn start_for(
        set: McpServerSet,
        untrusted: Vec<UntrustedServer>,
        workspace: &Path,
        user: &UserEnvironment,
    ) -> Self {
        let (enabled, disabled): (Vec<_>, Vec<_>) = set
            .servers
            .into_iter()
            .partition(|(_, server)| server.enabled());
        let started = join_all(enabled.iter().map(async |(source, server)| {
            let started = RunningServer::start(server, workspace, user).await;
            (*source, server, started)
        }));
        let mut runtime = Self::without_start(
            McpServerSet {
                servers: disabled,
                failures: Vec::new(),
            },
            untrusted,
            false,
        );
        runtime.failures = set.failures;
        for (source, server, started) in started.await {
            let key = server.key().clone();
            let transport = server.transport().kind();
            match started {
                Ok((server, session)) => {
                    runtime.manager.servers.push(server);
                    runtime.servers.push(McpServerSession {
                        key,
                        source,
                        transport,
                        session,
                        registered: 0,
                    });
                }
                Err(reason) => {
                    let failure = McpServerFailure::new(key.as_str(), [source], reason);
                    runtime
                        .failures
                        .push(failure.with_transport(Some(transport)));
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
        match server.transport() {
            McpTransport::Stdio(stdio) => Self::spawn(server, stdio, workspace, user).await,
            McpTransport::StreamHttp(http) => Self::connect(server, http, user).await,
        }
    }

    async fn connect(
        server: &McpServerConfig,
        http: &HttpServer,
        user: &UserEnvironment,
    ) -> Result<(Self, McpSession), McpServerError> {
        let Headers { values, secrets } = http::resolve_headers(http, user)?;
        let client = http::client(http.url())?;
        let session = connect_http(server, http.url(), client, values, Arc::new(secrets)).await?;
        let running = Self {
            key: server.key().clone(),
            connection: Arc::clone(&session.connection),
            host: ServerHost::Remote,
        };
        Ok((running, session))
    }

    async fn spawn(
        server: &McpServerConfig,
        stdio: &StdioServer,
        workspace: &Path,
        user: &UserEnvironment,
    ) -> Result<(Self, McpSession), McpServerError> {
        let environment = ServerEnvironment::resolve(stdio, user)?;
        let secrets = Arc::new(known_secrets(stdio, &environment));
        let (mut process, (input, output)) = ServerProcess::spawn(stdio, &environment, workspace)?;
        match connect_streams(server, Arc::clone(&secrets), output, input).await {
            Ok(session) => {
                let running = Self {
                    key: server.key().clone(),
                    connection: Arc::clone(&session.connection),
                    host: ServerHost::Process {
                        process: Box::new(Mutex::new(process)),
                        secrets,
                    },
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

    /// Returns whether no process of the server is left.
    async fn stop(&self, deadline: Instant) -> bool {
        match &self.host {
            ServerHost::Process { process, secrets } => {
                let mut process = process.lock().await;
                let stopped = process.stop(self.connection.close(), deadline).await;
                let deadline = deadline.min(Instant::now() + STDERR_WAIT);
                log_stderr(&self.key, &mut process, secrets, deadline).await;
                stopped
            }
            ServerHost::Remote => {
                let ended = tokio::time::timeout_at(deadline, self.connection.close());
                if ended.await.is_err() {
                    tracing::warn!(
                        server = %self.key,
                        "the session at an MCP server was not ended in time"
                    );
                }
                true
            }
        }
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
    /// Ends all servers and sessions at once and waits for that, for at most 8
    /// seconds. Returns the servers of which a process is still running then.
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
