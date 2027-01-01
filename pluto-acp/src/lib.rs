//! Agent Client Protocol frontend for Pluto.
//!
//! This crate is a library, not a binary. `pluto-cli` owns process startup,
//! configuration discovery, and tracing; it builds [`AcpServeOptions`] and
//! calls [`serve`]. The transport is stdin/stdout and stdout is reserved
//! exclusively for ACP JSON-RPC frames.

mod call_fields;
mod event_map;
mod external_files;
mod mcp_call;
mod session;
mod state;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::schema::v1::{
    AgentCapabilities, CancelNotification, ContentBlock, Implementation, InitializeRequest,
    InitializeResponse, LoadSessionRequest, LoadSessionResponse, McpServer, NewSessionRequest,
    NewSessionResponse, PromptRequest, PromptResponse, ResourceLink,
    SessionAdditionalDirectoriesCapabilities, SessionCapabilities, SessionId, SessionNotification,
};
use agent_client_protocol::{
    Agent, Client, ConnectTo, ConnectionTo, Error as AcpError, Result as AcpResult,
};
use pluto_engine::access::PromptSourcePaths;
use pluto_engine::agent::AgentCatalog;
use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::credentials::Credentials;
use pluto_engine::history::History;
use pluto_engine::mcp::{McpLiteralServer, McpLiteralServerError};

pub use session::TurnEnd;
pub use state::AcpState;

/// Everything the ACP frontend needs that is not provided by an ACP session.
///
/// `pluto-cli` resolves config paths, agent catalog entries, model selection,
/// and approval policy; `pluto-acp` only builds per-session runtimes from those
/// host-owned choices. Keeping these fields plain data also makes protocol
/// tests able to construct an in-memory server against a wiremock provider.
#[derive(Debug)]
pub struct AcpServeOptions {
    pub config: EngineConfig,
    pub catalog: Arc<AgentCatalog>,
    pub history: Arc<History>,
    pub active_agent: String,
    pub active_model: String,
    pub context_limit: Option<u32>,
    pub auto_approve: bool,
    /// Trusts every valid project MCP server in each session's workspace.
    pub trust_project_mcp: bool,
    /// The merged model catalog used to bind provider instances to model ids.
    /// The host owns loading the cache because the engine does not own paths.
    pub models: BTreeMap<String, ModelDescriptor>,
    /// Stored provider credentials supplied by the host without exposing paths
    /// or file-format concerns to the ACP library.
    pub credentials: Credentials,
    /// Roots no filesystem tool may touch in any session. The host computes
    /// them because neither this library nor the engine looks for a home.
    pub protected_roots: Vec<PathBuf>,
    pub prompt_sources: PromptSourcePaths,
}

/// Serve ACP over the process stdio transport until stdin closes or `stop`
/// resolves. Both end all sessions first.
///
/// Standard output is owned by the ACP transport. Callers must direct all
/// logging and diagnostics to stderr or files before invoking this function.
pub async fn serve(options: AcpServeOptions, stop: impl Future<Output = ()>) -> anyhow::Result<()> {
    PlutoAcpAgent::new(options)
        .serve_until(agent_client_protocol::Stdio::new(), stop)
        .await?;
    Ok(())
}

/// An ACP agent component backed by `pluto-engine`.
///
/// Exposed so protocol tests can drive the same production handler stack over
/// in-memory [`agent_client_protocol::Channel`]s.
#[derive(Debug)]
pub struct PlutoAcpAgent {
    options: AcpServeOptions,
}

impl PlutoAcpAgent {
    pub fn new(options: AcpServeOptions) -> Self {
        Self { options }
    }

    async fn serve_until(
        self,
        client: impl ConnectTo<Agent>,
        stop: impl Future<Output = ()>,
    ) -> AcpResult<()> {
        let state = Arc::new(AcpState::new(self.options));
        let outcome = tokio::select! {
            outcome = build_agent(Arc::clone(&state)).connect_to(client) => outcome,
            () = stop => Ok(()),
        };
        // `on_close` does not run if the transport fails, and does not finish if
        // `stop` resolves meanwhile.
        state.shutdown().await;
        outcome
    }
}

impl ConnectTo<Client> for PlutoAcpAgent {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> AcpResult<()> {
        self.serve_until(client, std::future::pending()).await
    }
}

fn build_agent(state: Arc<AcpState>) -> impl ConnectTo<Client> {
    let initialize_state = Arc::clone(&state);
    let new_session_state = Arc::clone(&state);
    let load_session_state = Arc::clone(&state);
    let prompt_state = Arc::clone(&state);
    let cancel_state = Arc::clone(&state);
    let close_state = Arc::clone(&state);

    Agent
        .builder()
        .name("pluto-acp")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _connection| {
                let state = Arc::clone(&initialize_state);
                initialize(state, request, responder).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, connection| {
                let state = Arc::clone(&new_session_state);
                new_session(state, request, responder, connection).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, connection| {
                let state = Arc::clone(&load_session_state);
                load_session(state, request, responder, connection).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, connection| {
                let state = Arc::clone(&prompt_state);
                prompt(state, request, responder, connection).await
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |request: CancelNotification, _connection| {
                let state = Arc::clone(&cancel_state);
                cancel(state, request).await
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_close(move |_connection| async move {
            close_state.shutdown().await;
            Ok(())
        })
}

async fn initialize(
    state: Arc<AcpState>,
    request: InitializeRequest,
    responder: agent_client_protocol::Responder<InitializeResponse>,
) -> AcpResult<()> {
    state
        .record_client_capabilities(request.client_capabilities.clone())
        .await;

    // Pluto speaks protocol v1. The ACP builder negotiates the requested
    // version before this handler runs.
    let capabilities = AgentCapabilities::new()
        .load_session(true)
        .mcp_capabilities(
            agent_client_protocol::schema::v1::McpCapabilities::new()
                .http(true)
                .sse(false),
        )
        .session_capabilities(
            SessionCapabilities::new()
                .additional_directories(SessionAdditionalDirectoriesCapabilities::new()),
        );

    responder.respond(
        InitializeResponse::new(request.protocol_version)
            .agent_capabilities(capabilities)
            .agent_info(Implementation::new("pluto", env!("CARGO_PKG_VERSION"))),
    )
}

async fn new_session(
    state: Arc<AcpState>,
    request: NewSessionRequest,
    responder: agent_client_protocol::Responder<NewSessionResponse>,
    connection: ConnectionTo<Client>,
) -> AcpResult<()> {
    let cwd = validate_workspace(&request.cwd)?;
    let session_mcp = convert_acp_mcp_servers(request.mcp_servers);
    let extra_read_roots =
        convert_additional_directories(request.additional_directories, &cwd).await?;
    let session_id = uuid::Uuid::new_v4().to_string();

    let starter = Arc::clone(&state);
    let start = move |session_mcp| async move {
        match starter
            .create_session(
                session_id.clone(),
                cwd,
                session_mcp,
                extra_read_roots,
                connection,
            )
            .await
        {
            Ok(session) => {
                tracing::info!(session_id = %session.session_id(), "created ACP session");
                responder.respond(NewSessionResponse::new(SessionId::new(session_id)))
            }
            Err(error) => responder.respond_with_error(error),
        }
    };
    state.run_session_start(session_mcp, start).await
}

async fn load_session(
    state: Arc<AcpState>,
    request: LoadSessionRequest,
    responder: agent_client_protocol::Responder<LoadSessionResponse>,
    connection: ConnectionTo<Client>,
) -> AcpResult<()> {
    let cwd = validate_workspace(&request.cwd)?;
    let session_mcp = convert_acp_mcp_servers(request.mcp_servers);
    let extra_read_roots =
        convert_additional_directories(request.additional_directories, &cwd).await?;
    let session_id = request.session_id.to_string();

    let starter = Arc::clone(&state);
    let start = move |session_mcp| async move {
        match starter
            .load_session(
                session_id.clone(),
                cwd,
                session_mcp,
                extra_read_roots,
                connection.clone(),
            )
            .await
        {
            Ok((session, replay)) => {
                for update in event_map::identified_history_updates(replay.entries) {
                    let notification =
                        SessionNotification::new(SessionId::new(session_id.clone()), update);
                    connection.send_notification(notification)?;
                }
                for entry in replay.subagents {
                    for update in event_map::subagent_replay_updates(entry) {
                        let notification =
                            SessionNotification::new(SessionId::new(session_id.clone()), update);
                        connection.send_notification(notification)?;
                    }
                }
                tracing::info!(session_id = %session.session_id(), "loaded ACP session");
                responder.respond(LoadSessionResponse::new())
            }
            Err(error) => responder.respond_with_error(error),
        }
    };
    state.run_session_start(session_mcp, start).await
}

async fn prompt(
    state: Arc<AcpState>,
    request: PromptRequest,
    responder: agent_client_protocol::Responder<PromptResponse>,
    connection: ConnectionTo<Client>,
) -> AcpResult<()> {
    let session_id = request.session_id.to_string();
    let Some(session) = state.get_session(&session_id).await else {
        return responder.respond_with_error(unknown_session(&session_id));
    };

    let request_cancellation = responder.cancellation();
    // Resource links may require an `fs/read_text_file` request back to the
    // client. Run prompt preparation in a spawned task so that request can be
    // answered by the ACP dispatcher instead of blocking it inside this
    // handler.
    let task_session = Arc::clone(&session);
    let task = async move {
        let text = match request_cancellation
            .run_until_cancelled(flatten_prompt(
                request.prompt,
                Some(&task_session),
                Some(&request_cancellation),
            ))
            .await
        {
            Ok(text) => text,
            Err(error) => return responder.respond_with_error(error),
        };
        let turn_end_rx = match task_session
            .begin_prompt(text, request_cancellation.clone())
            .await
        {
            Ok(turn_end_rx) => turn_end_rx,
            Err(error) => return responder.respond_with_error(error),
        };

        // Keep the ACP request pending until the engine emits a terminal event,
        // while the connection remains free to process cancellation and
        // approval responses.
        enum PromptWait {
            Shutdown,
            RequestCancelled,
            Turn(TurnEnd),
        }

        let shutdown_token = task_session.shutdown_token();
        tokio::pin!(turn_end_rx);
        let outcome = tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => PromptWait::Shutdown,
            _ = request_cancellation.cancelled() => {
                if let Err(error) = task_session.cancel().await {
                    tracing::debug!(%error, "cancelled ACP prompt could not reach the agent actor");
                }
                // A cancelled JSON-RPC request is acknowledged only after the
                // engine has finalized partial history and emitted its terminal
                // event. Otherwise a client could immediately resume and
                // observe a still-active turn.
                tokio::select! {
                    _ = shutdown_token.cancelled() => {}
                    terminal = &mut turn_end_rx => {
                        if let Err(error) = terminal {
                            tracing::debug!(%error, "cancelled ACP prompt ended without a terminal event");
                        }
                    }
                }
                PromptWait::RequestCancelled
            }
            turn_end = &mut turn_end_rx => PromptWait::Turn(turn_end.map_err(|_| {
                AcpError::internal_error().data(
                    "agent event task stopped before reporting a turn result",
                )
            })?)
        };

        match outcome {
            PromptWait::Turn(TurnEnd::Stop(stop_reason)) => {
                responder.respond(PromptResponse::new(stop_reason))
            }
            PromptWait::Turn(TurnEnd::Fault(message)) => {
                responder.respond_with_error(AcpError::internal_error().data(message))
            }
            PromptWait::RequestCancelled => {
                match responder.respond_with_error(AcpError::request_cancelled()) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        // The peer may have already withdrawn the request that
                        // triggered this cancellation; that expected response
                        // race must not tear down unrelated ACP sessions.
                        tracing::debug!(%error, "cancelled ACP prompt response was no longer deliverable");
                        Ok(())
                    }
                }
            }
            PromptWait::Shutdown => Ok(()),
        }
    };
    connection.spawn(task)?;
    Ok(())
}

async fn cancel(state: Arc<AcpState>, request: CancelNotification) -> AcpResult<()> {
    let session_id = request.session_id.to_string();
    let Some(session) = state.get_session(&session_id).await else {
        // `session/cancel` is a notification; there is nowhere to send an
        // error. Log and continue, exactly as the engine drops unknown input.
        tracing::debug!(session_id, "cancel for unknown ACP session");
        return Ok(());
    };
    session.cancel().await
}

fn validate_workspace(cwd: &Path) -> AcpResult<PathBuf> {
    if !cwd.is_absolute() {
        return Err(AcpError::invalid_params().data("cwd must be an absolute path"));
    }
    let canonical = std::fs::canonicalize(cwd).map_err(|error| {
        AcpError::invalid_params().data(format!("cannot resolve cwd {}: {error}", cwd.display()))
    })?;
    if !canonical.is_dir() {
        return Err(
            AcpError::invalid_params().data(format!("cwd is not a directory: {}", cwd.display()))
        );
    }
    Ok(canonical)
}

async fn convert_additional_directories(
    paths: Vec<PathBuf>,
    workspace: &Path,
) -> AcpResult<Vec<PathBuf>> {
    let workspace = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut roots = BTreeSet::new();
        for path in paths {
            if !path.is_absolute() {
                return Err(AcpError::invalid_params().data(format!(
                    "additional directory must be an absolute path: {}",
                    path.display()
                )));
            }
            let canonical = std::fs::canonicalize(&path).map_err(|error| {
                AcpError::invalid_params().data(format!(
                    "cannot resolve additional directory {}: {error}",
                    path.display()
                ))
            })?;
            let metadata = std::fs::metadata(&canonical).map_err(|error| {
                AcpError::invalid_params().data(format!(
                    "cannot inspect additional directory {}: {error}",
                    path.display()
                ))
            })?;
            if !metadata.is_dir() {
                return Err(AcpError::invalid_params().data(format!(
                    "additional directory is not a directory: {}",
                    path.display()
                )));
            }
            if canonical != workspace {
                roots.insert(canonical);
            }
        }
        Ok(roots.into_iter().collect())
    })
    .await
    .map_err(|error| {
        AcpError::internal_error().data(format!("directory validation task failed: {error}"))
    })?
}

fn convert_acp_mcp_servers(servers: Vec<McpServer>) -> Vec<McpLiteralServer> {
    servers
        .into_iter()
        .map(|server| match server {
            McpServer::Stdio(stdio) => match stdio.command.to_str() {
                Some(command) => McpLiteralServer::stdio(
                    stdio.name,
                    command.to_owned(),
                    stdio.args,
                    stdio
                        .env
                        .into_iter()
                        .map(|variable| (variable.name, variable.value))
                        .collect(),
                ),
                None => {
                    McpLiteralServer::unsupported(stdio.name, McpLiteralServerError::NonUtf8Command)
                }
            },
            McpServer::Http(http) => McpLiteralServer::stream_http(
                http.name,
                http.url,
                http.headers
                    .into_iter()
                    .map(|header| (header.name, header.value))
                    .collect(),
            ),
            McpServer::Sse(sse) => {
                McpLiteralServer::unsupported(sse.name, McpLiteralServerError::UnsupportedTransport)
            }
            _ => McpLiteralServer::unsupported(
                "unsupported",
                McpLiteralServerError::UnsupportedTransport,
            ),
        })
        .collect()
}

async fn flatten_prompt(
    prompt: Vec<ContentBlock>,
    session: Option<&session::SessionRuntime>,
    request_cancellation: Option<&agent_client_protocol::RequestCancellation>,
) -> AcpResult<String> {
    let mut blocks = Vec::with_capacity(prompt.len());
    for block in prompt {
        match block {
            ContentBlock::Text(text) => blocks.push(text.text),
            ContentBlock::ResourceLink(resource) => {
                let Some(session) = session else {
                    return Err(AcpError::internal_error()
                        .data("resource links require an active ACP session"));
                };
                let Some(request_cancellation) = request_cancellation else {
                    return Err(AcpError::internal_error()
                        .data("resource links require request cancellation state"));
                };
                blocks.push(format_resource_link(
                    &resource,
                    session
                        .read_resource_link(&resource, request_cancellation)
                        .await?,
                ));
            }
            other => {
                return Err(AcpError::invalid_params().data(format!(
                    "unsupported prompt content block: {}",
                    content_block_kind(&other)
                )));
            }
        }
    }
    Ok(blocks.join("\n\n"))
}

fn format_resource_link(resource: &ResourceLink, content: String) -> String {
    format!(
        "[Attached resource: {} ({})]\n{}\n[/Attached resource]",
        resource.name, resource.uri, content
    )
}

fn content_block_kind(block: &agent_client_protocol::schema::v1::ContentBlock) -> &'static str {
    match block {
        agent_client_protocol::schema::v1::ContentBlock::Text(_) => "text",
        agent_client_protocol::schema::v1::ContentBlock::Image(_) => "image",
        agent_client_protocol::schema::v1::ContentBlock::Audio(_) => "audio",
        agent_client_protocol::schema::v1::ContentBlock::ResourceLink(_) => "resource_link",
        agent_client_protocol::schema::v1::ContentBlock::Resource(_) => "resource",
        _ => "unknown",
    }
}

fn unknown_session(session_id: &str) -> AcpError {
    AcpError::invalid_params().data(format!("unknown session {session_id:?}"))
}

#[cfg(test)]
mod approval_tests;
#[cfg(all(test, unix))]
mod mcp_call_tests;
#[cfg(all(test, unix))]
#[path = "../../pluto-engine/tests/support/mcp_fixture.rs"]
pub mod mcp_fixture;
#[cfg(all(test, unix))]
#[path = "../../pluto-engine/tests/support/mcp_http.rs"]
pub mod mcp_http;
#[cfg(all(test, unix))]
mod mcp_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::schema::v1::{
        ClientCapabilities, ErrorCode, FileSystemCapabilities, McpServer, McpServerStdio,
        PermissionOptionKind, ReadTextFileRequest, ReadTextFileResponse, RequestPermissionOutcome,
        RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
        SessionUpdate, StopReason,
    };
    use agent_client_protocol::{Channel, Client};
    use pluto_engine::config::EngineConfig;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(super) async fn test_options() -> AcpServeOptions {
        AcpServeOptions {
            config: EngineConfig::default(),
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history: Arc::new(History::in_memory().await.expect("in-memory history")),
            active_agent: "build".to_string(),
            active_model: String::new(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_client_command_is_an_unsupported_neutral_candidate() {
        use std::os::unix::ffi::OsStringExt;

        let command = PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff]));
        let converted = convert_acp_mcp_servers(vec![McpServer::Stdio(McpServerStdio::new(
            "bad-command",
            command,
        ))]);
        assert_eq!(converted.len(), 1);
        assert!(format!("{:?}", converted[0]).contains("unsupported"));
    }

    #[tokio::test]
    async fn channel_handshake_advertises_supported_session_inputs() {
        let workspace = tempfile::tempdir().expect("workspace");
        let (server_transport, client_transport) = Channel::duplex();
        let server =
            tokio::spawn(PlutoAcpAgent::new(test_options().await).connect_to(server_transport));

        let client = Client
            .builder()
            .connect_with(client_transport, async move |connection| {
                let initialized = connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert!(initialized.agent_capabilities.load_session);
                assert!(initialized.agent_capabilities.mcp_capabilities.http);
                assert!(!initialized.agent_capabilities.mcp_capabilities.sse);
                assert!(
                    initialized
                        .agent_capabilities
                        .session_capabilities
                        .additional_directories
                        .is_some()
                );

                let session = connection
                    .send_request(NewSessionRequest::new(workspace.path()))
                    .block_task()
                    .await?;
                assert!(!session.session_id.to_string().is_empty());

                let with_client_server =
                    NewSessionRequest::new(workspace.path()).mcp_servers(vec![McpServer::Stdio(
                        McpServerStdio::new("fixture", "/bin/true"),
                    )]);
                let session = connection
                    .send_request(with_client_server)
                    .block_task()
                    .await
                    .expect("client-supplied stdio server is accepted");
                assert!(!session.session_id.to_string().is_empty());
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "client protocol run failed: {client:?}");
        assert!(server.await.expect("server task").is_ok());
    }

    #[tokio::test]
    async fn channel_load_replays_durable_history_without_starting_work() {
        let workspace = tempfile::tempdir().expect("workspace");
        use pluto_engine::{
            history::{
                Message, Role, SubagentMode, SubagentTerminalStatus, SubagentTerminalUpdate,
                ToolOutcome, WorkspaceKey,
            },
            providers::{ToolCall, ToolCallId},
            tools::subagent::{ChangedFiles, OutcomeTruncation, SubagentOutcome},
        };
        use std::time::SystemTime;

        let server = MockServer::start().await;
        let provider_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider_calls_for_prompt = Arc::clone(&provider_calls);
        let provider_calls_for_response = Arc::clone(&provider_calls);
        let response = ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"prompt response\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            ));
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_request: &wiremock::Request| {
                provider_calls_for_response.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                response.clone()
            })
            .expect(1)
            .mount(&server)
            .await;
        let config_path = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(
            config_path.path(),
            format!(
                "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
                server.uri()
            ),
        )
        .expect("provider config writes");
        let history = Arc::new(History::in_memory().await.expect("history"));
        history
            .register_session("resume-id", &WorkspaceKey::new(workspace.path()))
            .await
            .expect("resumable root session registers");
        history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::User,
                    content: "persisted prompt".to_string(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("persisted user prompt writes");
        let first_provider_id = ToolCallId::from("reused-provider-id");
        let first_issuer = history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: first_provider_id.clone(),
                        name: "read_file".to_string(),
                        args: "{\"path\":\"first.rs\"}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("first issued call persists");
        history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::Tool,
                    content: "first result".to_string(),
                    tool_call_id: Some(first_provider_id.as_str().to_string()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(ToolOutcome::Ok),
                },
            )
            .await
            .expect("first result persists");
        let second_issuer = history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: first_provider_id.clone(),
                        name: "search_files".to_string(),
                        args: "{\"pattern\":\"entrypoint\"}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("second issued call persists with a reused provider id");
        history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::Tool,
                    content: "second result".to_string(),
                    tool_call_id: Some(first_provider_id.as_str().to_string()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(ToolOutcome::Ok),
                },
            )
            .await
            .expect("second result persists");
        let delegate_id = ToolCallId::from("delegate-provider-id");
        let delegate_issuer = history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: delegate_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("delegate issuer persists");
        history
            .append_message_identified(
                "resume-id",
                Message {
                    role: Role::Tool,
                    content: "child work completed".to_string(),
                    tool_call_id: Some(delegate_id.as_str().to_string()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(ToolOutcome::Ok),
                },
            )
            .await
            .expect("delegate tool result persists");
        let child_id = pluto_engine::identity::SubagentId::generate().expect("child id");
        let occurrence = pluto_engine::history::ToolCallOccurrence {
            parent_session_id: "resume-id".to_string(),
            issuing_message_id: delegate_issuer,
            call_id: delegate_id,
        };
        let now = SystemTime::now();
        history
            .register_subagent(pluto_engine::history::SubagentRegistration {
                id: child_id.clone(),
                child_session_id: format!("subagent-{child_id}"),
                continuation_of: None,
                occurrence: occurrence.clone(),
                operation_id: Some("op-restored".to_string()),
                runtime_key: pluto_engine::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "plan".to_string(),
                model: "lmstudio".to_string(),
                mode: SubagentMode::Spawn,
                prompt: "inspect the saved task".to_string(),
                title: "Saved child".to_string(),
                started_at: now,
            })
            .await
            .expect("child registration persists");
        let outcome = SubagentOutcome {
            status: pluto_engine::tools::subagent::TerminalStatus::Completed,
            summary: "Saved child report".to_string(),
            changed_files: ChangedFiles::default(),
            verification: vec!["cargo test: passed".to_string()],
            unresolved: Vec::new(),
            truncation: OutcomeTruncation::default(),
        };
        history
            .finish_subagent(
                "resume-id",
                &child_id,
                SubagentTerminalUpdate {
                    status: SubagentTerminalStatus::Completed,
                    outcome: serde_json::to_value(&outcome).expect("outcome serializes"),
                    input_tokens: Some(13),
                    output_tokens: Some(5),
                    ended_at: now,
                    retired_at: now,
                },
            )
            .await
            .expect("child terminal outcome persists");

        let options = AcpServeOptions {
            config: EngineConfig::load(config_path.path()).expect("provider config loads"),
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history,
            active_agent: "build".to_string(),
            active_model: "lmstudio".to_string(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        };

        let (server_transport, client_transport) = Channel::duplex();
        let server = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = Client
            .builder()
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    updates_tx
                        .send(notification)
                        .map_err(|_| agent_client_protocol::Error::internal_error())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_transport, async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                connection
                    .send_request(LoadSessionRequest::new("resume-id", workspace.path()))
                    .block_task()
                    .await?;
                assert_eq!(
                    provider_calls_for_prompt.load(std::sync::atomic::Ordering::Relaxed),
                    0
                );
                let response = connection
                    .send_request(PromptRequest::new(
                        "resume-id",
                        vec![ContentBlock::Text(
                            agent_client_protocol::schema::v1::TextContent::new(
                                "start the next prompt",
                            ),
                        )],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(response.stop_reason, StopReason::EndTurn);
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "ACP load failed: {client:?}");
        assert_eq!(provider_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        let notifications = std::iter::from_fn(|| updates_rx.try_recv().ok()).collect::<Vec<_>>();
        let updates = notifications
            .iter()
            .map(|notification| &notification.update)
            .collect::<Vec<_>>();
        let hex = |value: &str| {
            value
                .bytes()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let first_root_id = format!(
            "pluto:root:{}:{}",
            first_issuer.as_i64(),
            hex("reused-provider-id")
        );
        let second_root_id = format!(
            "pluto:root:{}:{}",
            second_issuer.as_i64(),
            hex("reused-provider-id")
        );
        let delegate_root_id = format!(
            "pluto:root:{}:{}",
            delegate_issuer.as_i64(),
            hex("delegate-provider-id")
        );
        assert_ne!(first_root_id, second_root_id);
        let root_tool_ids = updates
            .iter()
            .filter_map(|update| match update {
                SessionUpdate::ToolCall(call) => Some(call.tool_call_id.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(root_tool_ids.contains(&first_root_id));
        assert!(root_tool_ids.contains(&second_root_id));
        assert!(root_tool_ids.contains(&delegate_root_id));
        let reused_result_ids = updates
            .iter()
            .filter_map(|update| match update {
                SessionUpdate::ToolCallUpdate(update)
                    if update.fields.raw_output == Some(serde_json::json!("first result"))
                        || update.fields.raw_output == Some(serde_json::json!("second result")) =>
                {
                    Some(update.tool_call_id.to_string())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reused_result_ids, vec![first_root_id, second_root_id]);
        let child_run_id = format!("pluto:subagent:{}:run", child_id.as_str());
        let child_run_call = updates
            .iter()
            .find_map(|update| match update {
                SessionUpdate::ToolCall(call) if call.tool_call_id.to_string() == child_run_id => {
                    Some(call)
                }
                _ => None,
            })
            .expect("durable child run is restored");
        let child_scope = child_run_call
            .meta
            .as_ref()
            .and_then(|meta| meta.get("pluto"))
            .expect("child run metadata has Pluto scope");
        assert_eq!(child_scope["subagentId"], child_id.to_string());
        assert_eq!(
            child_scope["childSessionId"],
            format!("subagent-{child_id}")
        );
        assert_eq!(child_scope["parent"]["messageId"], delegate_issuer.as_i64());
        assert_eq!(child_scope["parent"]["acpToolCallId"], delegate_root_id);
        let child_terminal = updates
            .iter()
            .find_map(|update| match update {
                SessionUpdate::ToolCallUpdate(update)
                    if update.tool_call_id.to_string() == child_run_id
                        && update.fields.status
                            == Some(
                                agent_client_protocol::schema::v1::ToolCallStatus::Completed,
                            ) =>
                {
                    Some(update)
                }
                _ => None,
            })
            .expect("durable child terminal report is replayed");
        assert_eq!(
            child_terminal
                .meta
                .as_ref()
                .and_then(|meta| meta.get("pluto"))
                .and_then(|scope| scope.get("parent"))
                .and_then(|parent| parent.get("toolCallId"))
                .and_then(serde_json::Value::as_str),
            Some("delegate-provider-id")
        );
        let child_report_leaked_to_root =
            notifications
                .iter()
                .any(|notification| match &notification.update {
                    SessionUpdate::AgentMessageChunk(chunk)
                    | SessionUpdate::AgentThoughtChunk(chunk) => match &chunk.content {
                        ContentBlock::Text(text) => text.text.contains("Saved child report"),
                        _ => false,
                    },
                    _ => false,
                });
        assert!(!child_report_leaked_to_root);
        assert!(updates.iter().any(|update| {
            match update {
                SessionUpdate::ToolCallUpdate(update)
                    if update.tool_call_id.to_string() == child_run_id =>
                {
                    update.fields.content.as_ref().is_some_and(|content| {
                        format!("{content:?}").contains("Saved child report")
                    })
                }
                _ => false,
            }
        }));
        assert!(server.await.expect("server task").is_ok());
    }

    #[tokio::test]
    async fn text_prompt_blocks_are_joined_with_a_stable_separator() {
        use agent_client_protocol::schema::v1::{ContentBlock, TextContent};

        let prompt = flatten_prompt(
            vec![
                ContentBlock::Text(TextContent::new("one")),
                ContentBlock::Text(TextContent::new("two")),
            ],
            None,
            None,
        )
        .await;
        let prompt = prompt.expect("text prompt");
        assert_eq!(prompt, "one\n\ntwo");
    }

    #[tokio::test]
    async fn non_text_prompt_blocks_are_rejected() {
        use agent_client_protocol::schema::v1::{ContentBlock, ImageContent};

        let error = flatten_prompt(
            vec![ContentBlock::Image(ImageContent::new(
                "encoded",
                "image/png",
            ))],
            None,
            None,
        )
        .await
        .expect_err("image input is outside the advertised baseline");
        assert_eq!(error.code, ErrorCode::InvalidParams);
    }

    #[tokio::test]
    async fn channel_rejects_relative_missing_and_file_additional_directories() {
        let workspace = tempfile::tempdir().expect("workspace");
        let file = tempfile::NamedTempFile::new().expect("file");
        let missing = workspace.path().join("missing-directory");
        let paths = [
            PathBuf::from("relative-directory"),
            missing.clone(),
            file.path().to_path_buf(),
        ];
        let (server_transport, client_transport) = Channel::duplex();
        let server =
            tokio::spawn(PlutoAcpAgent::new(test_options().await).connect_to(server_transport));
        let client = Client
            .builder()
            .connect_with(client_transport, async move |connection| {
                for path in paths {
                    let error = connection
                        .send_request(
                            NewSessionRequest::new(workspace.path())
                                .additional_directories(vec![path.clone()]),
                        )
                        .block_task()
                        .await
                        .expect_err("invalid additional directory must fail the request");
                    assert_eq!(error.code, ErrorCode::InvalidParams);
                    assert!(
                        format!("{error:?}").contains(&path.display().to_string()),
                        "{error:?}"
                    );
                }
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "client protocol run failed: {client:?}");
        assert!(server.await.expect("server task").is_ok());
    }

    #[tokio::test]
    async fn additional_directories_are_canonicalized_and_deduplicated() {
        let workspace = tempfile::tempdir().expect("workspace");
        let workspace_path = workspace
            .path()
            .canonicalize()
            .expect("canonical workspace");
        let additional = tempfile::tempdir().expect("additional directory");
        let additional = additional.path().to_path_buf();
        #[cfg(unix)]
        let alias = {
            let alias = workspace.path().join("additional-link");
            std::os::unix::fs::symlink(&additional, &alias).expect("directory alias");
            alias
        };
        #[cfg(not(unix))]
        let alias = additional.clone();

        let roots = convert_additional_directories(
            vec![
                workspace_path.clone(),
                additional.clone(),
                alias,
                additional.clone(),
            ],
            &workspace_path,
        )
        .await
        .expect("valid additional roots");
        assert_eq!(roots, [additional.canonicalize().expect("canonical root")]);
    }

    #[tokio::test]
    async fn channel_prompt_forwards_text_and_resource_links() {
        let workspace = tempfile::tempdir().expect("workspace");
        let additional = tempfile::tempdir().expect("additional directory");
        let attached_path = additional.path().join("acp.rs");
        std::fs::write(&attached_path, "disk file contents").expect("attached file");
        let expected_path = attached_path
            .canonicalize()
            .expect("canonical attached file");
        let attached_uri = url::Url::from_file_path(&attached_path)
            .expect("attached file URI")
            .to_string();
        let server = MockServer::start().await;
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello from the provider\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_string_contains("client supplied file contents"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream),
            )
            .mount(&server)
            .await;

        let config_path = tempfile::NamedTempFile::new().expect("config file");
        let config_text = format!(
            "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
            server.uri()
        );
        std::fs::write(config_path.path(), config_text).expect("write config");
        let config = EngineConfig::load(config_path.path()).expect("load config");
        let history = Arc::new(History::in_memory().await.expect("history"));
        let options = AcpServeOptions {
            config,
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history,
            active_agent: "build".to_string(),
            active_model: "lmstudio".to_string(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        };

        let (server_transport, client_transport) = Channel::duplex();
        let agent = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = Client
            .builder()
            .on_receive_request(
                async move |request: ReadTextFileRequest, responder, _connection| {
                    assert_eq!(request.path, expected_path);
                    responder.respond(ReadTextFileResponse::new("client supplied file contents"))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    updates_tx
                        .send(notification)
                        .map_err(|_| agent_client_protocol::Error::internal_error())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_transport, async move |connection| {
                connection
                    .send_request(
                        InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
                            ClientCapabilities::new()
                                .fs(FileSystemCapabilities::new().read_text_file(true)),
                        ),
                    )
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(
                        NewSessionRequest::new(workspace.path())
                            .additional_directories(vec![additional.path().to_path_buf()]),
                    )
                    .block_task()
                    .await?;
                let response = connection
                    .send_request(PromptRequest::new(
                        session.session_id,
                        vec![
                            ContentBlock::ResourceLink(ResourceLink::new("acp.rs", attached_uri)),
                            ContentBlock::Text(
                                agent_client_protocol::schema::v1::TextContent::new("say hello"),
                            ),
                        ],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(response.stop_reason, StopReason::EndTurn);
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "ACP prompt failed: {client:?}");

        let mut saw_text = false;
        while let Ok(notification) = updates_rx.try_recv() {
            if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
                && let agent_client_protocol::schema::v1::ContentBlock::Text(text) = chunk.content
                && text.text == "hello from the provider"
            {
                saw_text = true;
            }
        }
        assert!(saw_text, "provider text was not forwarded as an ACP update");
        assert!(agent.await.expect("agent task").is_ok());
    }

    #[derive(Debug, Clone, Copy)]
    enum ClientReads {
        Unsupported,
        Serves,
        /// Retargets the link into the protected root, then reports failure.
        RetargetsThenFails,
    }

    /// Prompts with one resource link in a workspace that has a protected
    /// `secret` directory. Returns the prompt error, the number of client read
    /// requests, and the bodies the provider received.
    #[cfg(unix)]
    async fn prompt_with_link(
        link: &str,
        client_reads: ClientReads,
    ) -> (Option<AcpError>, usize, Vec<String>) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let workspace = tempfile::tempdir().expect("workspace");
        let secret = workspace.path().join("secret");
        std::fs::create_dir(&secret).expect("protected directory");
        std::fs::write(secret.join("token"), "PROTECTED-SENTINEL").expect("protected file");
        std::fs::write(workspace.path().join("plain"), "ordinary contents").expect("plain file");
        std::os::unix::fs::symlink(secret.join("token"), workspace.path().join("alias"))
            .expect("alias into the protected directory");
        std::os::unix::fs::symlink(secret.join("absent"), workspace.path().join("dangling"))
            .expect("dangling link");
        std::fs::write(workspace.path().join("retargeted"), "ordinary contents")
            .expect("retargeted file");
        let link_path = workspace.path().join(link);
        let uri = url::Url::from_file_path(&link_path)
            .expect("file URI")
            .to_string();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(text_completion_stream("done")),
            )
            .mount(&server)
            .await;
        let config_path = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(
            config_path.path(),
            format!(
                "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
                server.uri()
            ),
        )
        .expect("write config");
        let mut options = test_options().await;
        options.config = EngineConfig::load(config_path.path()).expect("load config");
        options.active_model = "lmstudio".to_string();
        options.protected_roots = vec![secret.clone()];

        let reads = Arc::new(AtomicUsize::new(0));
        let seen_reads = Arc::clone(&reads);
        let retargeted = link_path.clone();
        let token = secret.join("token");
        let failure = Arc::new(std::sync::Mutex::new(None));
        let reported = Arc::clone(&failure);
        let cwd = workspace.path().to_path_buf();
        let (server_transport, client_transport) = Channel::duplex();
        let agent = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let client = Client
            .builder()
            .on_receive_request(
                async move |_request: ReadTextFileRequest, responder, _connection| {
                    seen_reads.fetch_add(1, Ordering::SeqCst);
                    match client_reads {
                        ClientReads::RetargetsThenFails => {
                            std::fs::remove_file(&retargeted).expect("remove link target");
                            std::os::unix::fs::symlink(&token, &retargeted).expect("retarget");
                            responder.respond_with_error(AcpError::internal_error())
                        }
                        ClientReads::Serves | ClientReads::Unsupported => {
                            responder.respond(ReadTextFileResponse::new("client contents"))
                        }
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |_notification: SessionNotification, _connection| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_transport, async move |connection| {
                let can_read = !matches!(client_reads, ClientReads::Unsupported);
                connection
                    .send_request(
                        InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
                            ClientCapabilities::new()
                                .fs(FileSystemCapabilities::new().read_text_file(can_read)),
                        ),
                    )
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                let response = connection
                    .send_request(PromptRequest::new(
                        session.session_id,
                        vec![ContentBlock::ResourceLink(ResourceLink::new("link", uri))],
                    ))
                    .block_task()
                    .await;
                *reported.lock().expect("error slot") = response.err();
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "ACP client failed: {client:?}");
        assert!(agent.await.expect("agent task").is_ok());

        let bodies = server
            .received_requests()
            .await
            .expect("recorded requests")
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect();
        let error = failure.lock().expect("error slot").take();
        (error, reads.load(Ordering::SeqCst), bodies)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resource_links_into_a_protected_directory_are_refused_before_any_read() {
        for client_reads in [ClientReads::Serves, ClientReads::Unsupported] {
            for link in ["secret/token", "alias"] {
                let (error, reads, bodies) = prompt_with_link(link, client_reads).await;

                let error = format!("{:?}", error.expect("the link must be refused"));
                assert!(error.contains("protected path"), "{link}: {error}");
                assert!(!error.contains("PROTECTED-SENTINEL"), "{error}");
                assert_eq!(reads, 0, "{link} {client_reads:?}");
                assert!(bodies.is_empty(), "{link} {client_reads:?}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_ordinary_resource_link_is_read_with_and_without_a_capable_client() {
        for (client_reads, content, expected_reads) in [
            (ClientReads::Serves, "client contents", 1),
            (ClientReads::Unsupported, "ordinary contents", 0),
        ] {
            let (error, reads, bodies) = prompt_with_link("plain", client_reads).await;

            assert!(error.is_none(), "{error:?}");
            assert_eq!(reads, expected_reads);
            assert!(bodies.iter().any(|body| body.contains(content)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dangling_symlink_is_refused_before_any_read() {
        for client_reads in [ClientReads::Serves, ClientReads::Unsupported] {
            let (error, reads, bodies) = prompt_with_link("dangling", client_reads).await;

            let error = format!("{:?}", error.expect("the link must be refused"));
            assert!(error.contains("does not resolve"), "{error}");
            assert_eq!(reads, 0, "{client_reads:?}");
            assert!(bodies.is_empty(), "{client_reads:?}");
        }
    }

    /// The client may hold an unsaved buffer for a file that is not on disk.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_file_is_still_requested_from_the_client() {
        let (error, reads, bodies) = prompt_with_link("unsaved", ClientReads::Serves).await;

        assert!(error.is_none(), "{error:?}");
        assert_eq!(reads, 1);
        assert!(bodies.iter().any(|body| body.contains("client contents")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_local_fallback_rechecks_a_link_retargeted_during_the_client_read() {
        let (error, reads, bodies) =
            prompt_with_link("retargeted", ClientReads::RetargetsThenFails).await;

        let error = format!("{:?}", error.expect("the retargeted link must be refused"));
        assert!(error.contains("protected path"), "{error}");
        assert_eq!(reads, 1);
        assert!(bodies.is_empty());
    }

    #[tokio::test]
    async fn channel_tool_approval_preserves_exact_arguments_and_runs_the_allowed_call() {
        let workspace = tempfile::tempdir().expect("workspace");
        let server = MockServer::start().await;
        let permission_call_id = Arc::new(std::sync::Mutex::new(None::<String>));
        let first_stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"printf acp-tool\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let second_stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tool finished\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                !String::from_utf8_lossy(&request.body).contains("\"role\":\"tool\"")
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(first_stream),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_string_contains("\"role\":\"tool\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(second_stream),
            )
            .mount(&server)
            .await;

        let config_path = tempfile::NamedTempFile::new().expect("config file");
        let config_text = format!(
            "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[tools]\nsandbox = \"off\"\n",
            server.uri()
        );
        std::fs::write(config_path.path(), config_text).expect("write config");
        let config = EngineConfig::load(config_path.path()).expect("load config");
        let history = Arc::new(History::in_memory().await.expect("history"));
        let options = AcpServeOptions {
            config,
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history: Arc::clone(&history),
            active_agent: "build".to_string(),
            active_model: "lmstudio".to_string(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        };

        let (server_transport, client_transport) = Channel::duplex();
        let agent = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = Client
            .builder()
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    updates_tx
                        .send(notification)
                        .map_err(|_| agent_client_protocol::Error::internal_error())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                {
                    let expected_permission_call_id = Arc::clone(&permission_call_id);
                    async move |request: RequestPermissionRequest, responder, _connection| {
                        let permission_call_id = Arc::clone(&expected_permission_call_id);
                        let call_id = request.tool_call.tool_call_id.to_string();
                        assert!(call_id.starts_with("pluto:root:"));
                        *permission_call_id.lock().expect("permission call id lock") =
                            Some(call_id);
                        assert!(request.tool_call.meta.as_ref().is_some_and(|meta| {
                            meta.get("pluto")
                                .and_then(serde_json::Value::as_object)
                                .and_then(|scope| scope.get("issuingMessageId"))
                                .and_then(serde_json::Value::as_i64)
                                .is_some()
                        }));
                        // The ids, not just the count: they are what the decision
                        // is decoded from on the way back, so a rename here is a
                        // client silently falling through to Deny.
                        assert_eq!(
                            request
                                .options
                                .iter()
                                .map(|option| option.option_id.to_string())
                                .collect::<Vec<_>>(),
                            vec!["allow_once", "allow_session", "allow_workspace", "deny"]
                        );
                        assert!(matches!(
                            request.options[0].kind,
                            PermissionOptionKind::AllowOnce
                        ));
                        assert_eq!(
                            request.tool_call.fields.raw_input,
                            Some(serde_json::json!({"command": "printf acp-tool"}))
                        );
                        // The title is the only place an ACP client learns *why*
                        // approval is needed, and it carries the same wording the
                        // TUI shows. Asserted against the engine's `Display` rather
                        // than a literal, so the two surfaces cannot drift into
                        // describing the same decision differently.
                        assert_eq!(
                            request.tool_call.fields.title.as_deref(),
                            Some(
                                format!(
                                    "bash ({})",
                                    pluto_engine::tools::ApprovalReason::SandboxUnavailable
                                )
                                .as_str()
                            ),
                            "the ACP title must name the tool and why it needs approval"
                        );
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                "allow_once",
                            )),
                        ))
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_transport, async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(workspace.path()))
                    .block_task()
                    .await?;
                let session_id = session.session_id.clone();
                let response = connection
                    .send_request(PromptRequest::new(
                        session_id.clone(),
                        vec![agent_client_protocol::schema::v1::ContentBlock::Text(
                            agent_client_protocol::schema::v1::TextContent::new("run the tool"),
                        )],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(response.stop_reason, StopReason::EndTurn);
                let entries = history
                    .load_entries(&session_id.to_string())
                    .await
                    .map_err(|error| {
                        agent_client_protocol::Error::internal_error().data(error.to_string())
                    })?;
                assert!(
                    entries
                        .iter()
                        .any(|entry| { entry.clone().into_message().content == "tool finished" })
                );
                Ok(())
            });
        // A liveness bound, not a performance assertion: it exists to fail a
        // hung approval round trip rather than hang the suite forever. It covers
        // session creation, a prompt, the mock provider, the approval hop and a
        // tool run, possibly while a compile saturates the machine, so it is
        // generous enough that only a real hang trips it.
        let client = tokio::time::timeout(std::time::Duration::from_secs(60), client)
            .await
            .expect("approval prompt timed out");
        assert!(client.is_ok(), "ACP approval prompt failed: {client:?}");

        let mut tool_announcements = 0;
        let mut completed_call_id = None;
        while let Ok(notification) = updates_rx.try_recv() {
            match notification.update {
                SessionUpdate::ToolCall(tool_call)
                    if tool_call_id_string(&tool_call.tool_call_id).starts_with("pluto:root:") =>
                {
                    tool_announcements += 1;
                }
                SessionUpdate::ToolCallUpdate(update)
                    if tool_call_id_string(&update.tool_call_id).starts_with("pluto:root:")
                        && update.fields.status
                            == Some(
                                agent_client_protocol::schema::v1::ToolCallStatus::Completed,
                            ) =>
                {
                    completed_call_id = Some(tool_call_id_string(&update.tool_call_id));
                }
                _ => {}
            }
        }
        assert_eq!(
            tool_announcements, 1,
            "tool call was announced more than once"
        );
        let expected_call_id = permission_call_id
            .lock()
            .expect("permission call id lock")
            .clone()
            .expect("permission request was sent");
        assert_eq!(
            completed_call_id.as_deref(),
            Some(expected_call_id.as_str())
        );
        assert!(agent.await.expect("agent task").is_ok());
    }

    #[tokio::test]
    async fn acp_runtime_omits_modes_and_rejects_legacy_detached_calls() {
        let workspace = tempfile::tempdir().expect("workspace");
        let server = MockServer::start().await;
        let delegate_stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"reused-call\",\"type\":\"function\",\"function\":{\"name\":\"delegate\",\"arguments\":\"{\\\"agent\\\":\\\"plan\\\",\\\"prompt\\\":\\\"inspect the change\\\",\\\"mode\\\":\\\"detached\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}] }\n\n",
            "data: [DONE]\n\n"
        );
        let final_stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"detached was rejected\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
                    return false;
                };
                if body["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| message["role"] == "tool")
                }) {
                    return false;
                }
                let Some(tools) = body["tools"].as_array() else {
                    return false;
                };
                tools.iter().any(|tool| {
                    tool["function"]["name"] == "delegate"
                        && tool["function"]["parameters"]["properties"]
                            .get("mode")
                            .is_none()
                })
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(delegate_stream),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_string_contains("\"role\":\"tool\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(final_stream),
            )
            .mount(&server)
            .await;

        let config_path = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(
            config_path.path(),
            format!(
                "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[tools]\nsandbox = \"off\"\n",
                server.uri()
            ),
        )
        .expect("write config");
        let options = AcpServeOptions {
            config: EngineConfig::load(config_path.path()).expect("load config"),
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history: Arc::new(History::in_memory().await.expect("history")),
            active_agent: "build".to_string(),
            active_model: "lmstudio".to_string(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        };

        let (server_transport, client_transport) = Channel::duplex();
        let agent = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = Client
            .builder()
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    updates_tx
                        .send(notification)
                        .map_err(|_| agent_client_protocol::Error::internal_error())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async |_: RequestPermissionRequest, responder, _connection| {
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            "allow_once",
                        )),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_transport, async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(workspace.path()))
                    .block_task()
                    .await?;
                let response = connection
                    .send_request(PromptRequest::new(
                        session.session_id,
                        vec![ContentBlock::Text(
                            agent_client_protocol::schema::v1::TextContent::new(
                                "delegate in detached mode",
                            ),
                        )],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(response.stop_reason, StopReason::EndTurn);
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "ACP delegated prompt failed: {client:?}");

        let mut rejected = false;
        let mut root_scoped_id = None;
        while let Ok(notification) = updates_rx.try_recv() {
            match notification.update {
                SessionUpdate::ToolCall(call) => {
                    let id = call.tool_call_id.to_string();
                    assert!(id.starts_with("pluto:root:"));
                    assert!(!id.contains("reused-call"));
                    root_scoped_id = Some(id);
                }
                SessionUpdate::ToolCallUpdate(update)
                    if update.fields.status
                        == Some(agent_client_protocol::schema::v1::ToolCallStatus::Failed) =>
                {
                    assert_eq!(
                        update.tool_call_id.to_string(),
                        root_scoped_id
                            .as_deref()
                            .expect("delegate tool was announced")
                    );
                    rejected = true;
                }
                _ => {}
            }
        }
        assert!(
            rejected,
            "unsupported detached invocation did not fail its tool call"
        );
        assert!(agent.await.expect("agent task").is_ok());
    }

    #[tokio::test]
    async fn spawned_child_wait_keeps_prompt_live_and_root_message_identity_stable() {
        let workspace = tempfile::tempdir().expect("workspace");
        let server = MockServer::start().await;
        let root_first = tool_calls_stream(vec![serde_json::json!({
            "index": 0,
            "id": "shared-provider-id",
            "type": "function",
            "function": {
                "name": "delegate",
                "arguments": "{\"agent\":\"build\",\"prompt\":\"run child commands\",\"mode\":\"spawn\"}"
            }
        })]);
        let child_first = tool_calls_stream(vec![
            serde_json::json!({
                "index": 0,
                "id": "shared-provider-id",
                "type": "function",
                "function": {
                    "name": "bash",
                    "arguments": "{\"command\":\"printf child-one\"}"
                }
            }),
            serde_json::json!({
                "index": 1,
                "id": "child-call-2",
                "type": "function",
                "function": {
                    "name": "bash",
                    "arguments": "{\"command\":\"printf child-two\"}"
                }
            }),
        ]);
        let child_final = text_completion_stream("child report streamed once");
        let root_preliminary = text_completion_chunks_stream(&[
            "Root answer is ready.",
            " Child checks are still running.",
        ]);
        let root_after_notice =
            text_completion_stream("Final answer after the spawned child report.");

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                request_has_delegate(request) && !request_has_tool_result(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(root_first),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                !request_has_delegate(request) && !request_has_tool_result(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(child_first),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                !request_has_delegate(request) && request_has_tool_result(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(child_final),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                request_has_delegate(request)
                    && request_has_tool_result(request)
                    && !request_has_spawn_notice(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(root_preliminary),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                request_has_delegate(request)
                    && request_has_tool_result(request)
                    && request_has_spawn_notice(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(root_after_notice),
            )
            .expect(1)
            .mount(&server)
            .await;

        let config_path = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(
            config_path.path(),
            format!(
                "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[tools]\nsandbox = \"off\"\n",
                server.uri()
            ),
        )
        .expect("write config");
        let options = AcpServeOptions {
            config: EngineConfig::load(config_path.path()).expect("load config"),
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history: Arc::new(History::in_memory().await.expect("history")),
            active_agent: "build".to_string(),
            active_model: "lmstudio".to_string(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        };

        let (server_transport, client_transport) = Channel::duplex();
        let agent = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let wait_started = Arc::new(tokio::sync::Notify::new());
        let (approval_gate_tx, approval_gate_rx) = tokio::sync::watch::channel(false);
        let child_terminal_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let child_terminal_notify = Arc::new(tokio::sync::Notify::new());
        let permission_requests = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let client = Client
            .builder()
            .on_receive_notification(
                {
                    let child_terminal_seen = Arc::clone(&child_terminal_seen);
                    let child_terminal_notify = Arc::clone(&child_terminal_notify);
                    let wait_started = Arc::clone(&wait_started);
                    async move |notification: SessionNotification, _connection| {
                        if let SessionUpdate::AgentMessageChunk(chunk) = &notification.update
                            && let ContentBlock::Text(text) = &chunk.content
                            && text.text.contains("[pluto] Waiting for subagents")
                        {
                            wait_started.notify_one();
                        }
                        if let SessionUpdate::ToolCallUpdate(update) = &notification.update
                            && update
                                .tool_call_id
                                .to_string()
                                .starts_with("pluto:subagent:")
                            && update.tool_call_id.to_string().ends_with(":run")
                            && matches!(
                                update.fields.status,
                                Some(
                                    agent_client_protocol::schema::v1::ToolCallStatus::Completed
                                        | agent_client_protocol::schema::v1::ToolCallStatus::Failed
                                )
                            )
                        {
                            child_terminal_seen.store(true, std::sync::atomic::Ordering::Release);
                            child_terminal_notify.notify_waiters();
                        }
                        updates_tx
                            .send(notification)
                            .map_err(|_| agent_client_protocol::Error::internal_error())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                {
                    let permission_requests = Arc::clone(&permission_requests);
                    let approval_gate = approval_gate_rx.clone();
                    async move |request: RequestPermissionRequest, responder, connection| {
                        permission_requests
                            .lock()
                            .expect("permission request lock")
                            .push(serde_json::json!({
                                "id": request.tool_call.tool_call_id.to_string(),
                                "input": request.tool_call.fields.raw_input,
                                "meta": request.tool_call.meta,
                            }));
                        // Callbacks block the client dispatch loop. Holding the
                        // gate here would starve the root's wait notice.
                        let mut approval_gate = approval_gate.clone();
                        connection.spawn(async move {
                            while !*approval_gate.borrow_and_update() {
                                approval_gate.changed().await.map_err(|_| {
                                    agent_client_protocol::Error::internal_error()
                                        .data("child approval gate closed before release")
                                })?;
                            }
                            responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                    "allow_once",
                                )),
                            ))
                        })
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_transport, async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(workspace.path()))
                    .block_task()
                    .await?;
                let session_id = session.session_id;
                let mut first_prompt = Box::pin(
                    connection
                        .send_request(PromptRequest::new(
                            session_id.clone(),
                            vec![ContentBlock::Text(
                                agent_client_protocol::schema::v1::TextContent::new(
                                    "have a child run both commands and report",
                                ),
                            )],
                        ))
                        .block_task(),
                );
                tokio::select! {
                    response = &mut first_prompt => {
                        return Err(agent_client_protocol::Error::internal_error().data(format!(
                            "root prompt ended before its child wait began: {response:?}"
                        )));
                    }
                    result = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        wait_started.notified(),
                    ) => {
                        result.map_err(|_| {
                            agent_client_protocol::Error::internal_error()
                                .data("root children-wait notice was not forwarded")
                        })?;
                    }
                }
                let second_prompt = connection
                    .send_request(PromptRequest::new(
                        session_id,
                        vec![ContentBlock::Text(
                            agent_client_protocol::schema::v1::TextContent::new(
                                "this prompt must be rejected while children are pending",
                            ),
                        )],
                    ))
                    .block_task()
                    .await;
                assert_eq!(
                    second_prompt
                        .expect_err("the active root prompt retains the session slot")
                        .code,
                    ErrorCode::InvalidParams
                );
                approval_gate_tx.send(true).map_err(|_| {
                    agent_client_protocol::Error::internal_error()
                        .data("child approval handlers stopped before release")
                })?;
                let response =
                    tokio::time::timeout(std::time::Duration::from_secs(30), &mut first_prompt)
                        .await
                        .map_err(|_| {
                            agent_client_protocol::Error::internal_error()
                                .data("root prompt did not finish after its child completed")
                        })??;
                assert_eq!(response.stop_reason, StopReason::EndTurn);
                if !child_terminal_seen.load(std::sync::atomic::Ordering::Acquire) {
                    tokio::time::timeout(std::time::Duration::from_secs(2), async {
                        loop {
                            let notified = child_terminal_notify.notified();
                            if child_terminal_seen.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await
                    .map_err(|_| {
                        agent_client_protocol::Error::internal_error()
                            .data("child terminal update did not reach ACP before disconnect")
                    })?;
                }
                Ok(())
            });
        let client = tokio::time::timeout(std::time::Duration::from_secs(60), client)
            .await
            .expect("child approval prompt timed out");
        assert!(client.is_ok(), "ACP child prompt failed: {client:?}");

        let requests = permission_requests
            .lock()
            .expect("permission request lock")
            .clone();
        assert_eq!(requests.len(), 2, "the whole child batch is approved");
        let mut child_id: Option<String> = None;
        let mut parent_call_id: Option<String> = None;
        let mut child_permission_ids = std::collections::HashSet::new();
        for request in &requests {
            let meta = request["meta"]
                .as_object()
                .expect("ACP permission metadata");
            let scope = meta["pluto"].as_object().expect("Pluto scope metadata");
            assert_eq!(scope["scope"], "subagent");
            assert!(scope["issuingMessageId"].as_i64().is_some());
            assert!(scope["childSessionId"].as_str().is_some());
            let current_child = scope["subagentId"].as_str().expect("child id");
            let parent = scope["parent"].as_object().expect("parent identity");
            assert_eq!(parent["toolCallId"], "shared-provider-id");
            let current_parent = parent["acpToolCallId"].as_str().expect("ACP parent id");
            assert!(current_parent.starts_with("pluto:root:"));
            assert!(!current_parent.contains("shared-provider-id"));
            assert_eq!(scope["acpParentToolCallId"], current_parent);
            if let Some(existing_child_id) = child_id.as_deref() {
                assert_eq!(existing_child_id, current_child);
            } else {
                child_id = Some(current_child.to_string());
            }
            if let Some(existing_parent_call_id) = parent_call_id.as_deref() {
                assert_eq!(existing_parent_call_id, current_parent);
            } else {
                parent_call_id = Some(current_parent.to_string());
            }
            let permission_id = request["id"].as_str().expect("permission call id");
            assert!(permission_id.starts_with("pluto:subagent:"));
            assert!(!permission_id.contains("shared-provider-id"));
            child_permission_ids.insert(permission_id.to_string());
        }
        assert_eq!(child_permission_ids.len(), 2);
        let mut inputs = requests
            .iter()
            .map(|request| request["input"].clone())
            .collect::<Vec<_>>();
        inputs.sort_by_key(|value| value.to_string());
        let mut expected_inputs = vec![
            serde_json::json!({"command": "printf child-one"}),
            serde_json::json!({"command": "printf child-two"}),
        ];
        expected_inputs.sort_by_key(|value| value.to_string());
        assert_eq!(inputs, expected_inputs,);

        let child_run_id = format!("pluto:subagent:{}:run", child_id.expect("spawned child"));
        let parent_call_id = parent_call_id.expect("parent tool call");
        let mut saw_nested_child_report = false;
        let mut saw_child_terminal = false;
        let mut saw_root_report = false;
        let mut saw_root_continuation = false;
        let mut saw_root_final_answer = false;
        let mut saw_wait_started = false;
        let mut saw_wait_ended = false;
        let mut root_message_ids = Vec::new();
        let mut saw_root_completed = false;
        let mut root_usage_updates = 0;
        let mut latest_child_run_text = Vec::new();
        let mut child_run_statuses = Vec::new();
        while let Ok(notification) = updates_rx.try_recv() {
            match notification.update {
                SessionUpdate::ToolCall(call) if call.title.contains("delegate") => {
                    assert_eq!(call.tool_call_id.to_string(), parent_call_id);
                }
                SessionUpdate::ToolCall(call) if call.tool_call_id.to_string() == child_run_id => {
                    let meta = call.meta.expect("child run has metadata");
                    let scope = meta["pluto"].as_object().expect("child scope");
                    assert_eq!(scope["acpParentToolCallId"], parent_call_id);
                }
                SessionUpdate::ToolCallUpdate(update)
                    if update.tool_call_id.to_string() == child_run_id =>
                {
                    child_run_statuses.push(update.fields.status);
                    saw_child_terminal |= update.fields.status
                        == Some(agent_client_protocol::schema::v1::ToolCallStatus::Completed);
                    latest_child_run_text = update
                        .fields
                        .content
                        .as_deref()
                        .into_iter()
                        .flatten()
                        .filter_map(|block| match block {
                            agent_client_protocol::schema::v1::ToolCallContent::Content(
                                content,
                            ) => match &content.content {
                                ContentBlock::Text(text) => Some(text.text.clone()),
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect();
                    saw_nested_child_report = latest_child_run_text
                        .iter()
                        .any(|text| text.contains("child report streamed once"));
                }
                SessionUpdate::ToolCallUpdate(update)
                    if update.tool_call_id.to_string() == parent_call_id
                        && update.fields.status
                            == Some(
                                agent_client_protocol::schema::v1::ToolCallStatus::Completed,
                            ) =>
                {
                    saw_root_completed = true;
                }
                SessionUpdate::AgentMessageChunk(chunk) => {
                    if let ContentBlock::Text(text) = chunk.content {
                        if text.text.contains("child report streamed once") {
                            panic!("child report leaked into the root transcript");
                        }
                        if text.text.contains("Root answer is ready.")
                            || text.text.contains("Child checks are still running.")
                            || text
                                .text
                                .contains("Final answer after the spawned child report.")
                            || text.text.contains("[pluto] Waiting for subagents")
                            || text.text.contains("[pluto] Finished waiting for subagents")
                        {
                            root_message_ids.push(chunk.message_id);
                        }
                        if text.text.contains("Root answer is ready.") {
                            saw_root_report = true;
                        }
                        if text.text.contains("Child checks are still running.") {
                            saw_root_continuation = true;
                        }
                        if text
                            .text
                            .contains("Final answer after the spawned child report.")
                        {
                            saw_root_final_answer = true;
                        }
                        saw_wait_started |= text.text.contains("[pluto] Waiting for subagents");
                        saw_wait_ended |=
                            text.text.contains("[pluto] Finished waiting for subagents");
                    }
                }
                SessionUpdate::UsageUpdate(_) => root_usage_updates += 1,
                _ => {}
            }
        }
        let terminal_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !saw_child_terminal {
            let notification =
                match tokio::time::timeout_at(terminal_deadline, updates_rx.recv()).await {
                    Ok(Some(notification)) => notification,
                    Ok(None) | Err(_) => break,
                };
            let SessionUpdate::ToolCallUpdate(update) = notification.update else {
                continue;
            };
            if update.tool_call_id.to_string() != child_run_id {
                continue;
            }
            child_run_statuses.push(update.fields.status);
            saw_child_terminal |= update.fields.status
                == Some(agent_client_protocol::schema::v1::ToolCallStatus::Completed);
            latest_child_run_text = update
                .fields
                .content
                .unwrap_or_default()
                .into_iter()
                .filter_map(|block| match block {
                    agent_client_protocol::schema::v1::ToolCallContent::Content(content) => {
                        match content.content {
                            ContentBlock::Text(text) => Some(text.text),
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .collect();
            saw_nested_child_report = latest_child_run_text
                .iter()
                .any(|text| text.contains("child report streamed once"));
        }
        assert!(
            saw_nested_child_report,
            "child report was not streamed in its run tool call"
        );
        assert!(
            saw_child_terminal,
            "child completion was not projected to its run tool call: {child_run_statuses:?}"
        );
        assert!(
            latest_child_run_text
                .iter()
                .any(|text| text.starts_with("Usage:")),
            "cumulative child usage belongs to the child run update"
        );
        assert_eq!(
            latest_child_run_text
                .iter()
                .filter(|text| text.contains("child report streamed once"))
                .count(),
            1,
            "the terminal replacement must not duplicate streamed child text"
        );
        assert!(
            saw_root_report,
            "the root's preliminary answer was not streamed before child completion"
        );
        assert!(
            saw_root_continuation,
            "the second root text chunk was not streamed before child completion"
        );
        assert!(
            saw_root_final_answer,
            "the root did not continue after the spawned child notice was delivered"
        );
        assert!(saw_wait_started, "the root child wait was not forwarded");
        assert!(
            saw_wait_ended,
            "the end of the root child wait was not forwarded"
        );
        let first_root_message_id = root_message_ids
            .first()
            .and_then(Option::as_ref)
            .expect("root answer and wait notices carry an ACP message id");
        assert!(
            root_message_ids
                .iter()
                .all(|message_id| message_id.as_ref() == Some(first_root_message_id)),
            "the same assistant message remains open across the child wait: {root_message_ids:?}"
        );
        assert!(
            saw_root_completed,
            "the root delegate tool call did not complete"
        );
        assert_eq!(
            root_usage_updates, 3,
            "the root's three model requests update root usage"
        );
        assert!(agent.await.expect("agent task").is_ok());
    }

    #[tokio::test]
    async fn child_cancellation_withdraws_pending_acp_permission_requests() {
        let workspace = tempfile::tempdir().expect("workspace");
        let server = MockServer::start().await;
        let root_first = tool_calls_stream(vec![serde_json::json!({
            "index": 0,
            "id": "delegate-call",
            "type": "function",
            "function": {
                "name": "delegate",
                "arguments": "{\"agent\":\"build\",\"prompt\":\"wait for approval\",\"mode\":\"spawn\"}"
            }
        })]);
        let child_first = tool_calls_stream(vec![serde_json::json!({
            "index": 0,
            "id": "pending-child-call",
            "type": "function",
            "function": {
                "name": "bash",
                "arguments": "{\"command\":\"printf never-run\"}"
            }
        })]);
        let root_after_spawn = text_completion_stream("The child has started.");
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                request_has_delegate(request) && !request_has_tool_result(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(root_first),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                !request_has_delegate(request) && !request_has_tool_result(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(child_first),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(|request: &wiremock::Request| {
                request_has_delegate(request) && request_has_tool_result(request)
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(root_after_spawn),
            )
            .mount(&server)
            .await;

        let config_path = tempfile::NamedTempFile::new().expect("config file");
        std::fs::write(
            config_path.path(),
            format!(
                "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n[tools]\nsandbox = \"off\"\n",
                server.uri()
            ),
        )
        .expect("write config");
        let options = AcpServeOptions {
            config: EngineConfig::load(config_path.path()).expect("load config"),
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history: Arc::new(
                History::connect(workspace.path().join("history.sqlite"))
                    .await
                    .expect("history"),
            ),
            active_agent: "build".to_string(),
            active_model: "lmstudio".to_string(),
            context_limit: Some(32_000),
            auto_approve: false,
            trust_project_mcp: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        };

        let (server_transport, client_transport) = Channel::duplex();
        let agent = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server_transport));
        let cancellation_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancellation_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let client = Client
            .builder()
            .on_receive_request(
                {
                    let cancellation_count = Arc::clone(&cancellation_count);
                    let cancellation_sent = Arc::clone(&cancellation_sent);
                    async move |request: RequestPermissionRequest, responder, connection| {
                        let cancellation_sent = Arc::clone(&cancellation_sent);
                        let task_cancellation_count = Arc::clone(&cancellation_count);
                        assert!(
                            request
                                .tool_call
                                .tool_call_id
                                .to_string()
                                .starts_with("pluto:subagent:")
                        );
                        let cancelled = responder.cancellation();
                        if !cancellation_sent.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            connection.send_notification(CancelNotification::new(
                                request.session_id.clone(),
                            ))?;
                        }
                        connection.spawn(async move {
                            tokio::time::timeout(
                                std::time::Duration::from_secs(10),
                                cancelled.cancelled(),
                            )
                            .await
                            .expect("child permission request was not withdrawn");
                            task_cancellation_count
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            responder.respond_with_error(
                                agent_client_protocol::Error::request_cancelled(),
                            )
                        })?;
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_transport, async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(workspace.path()))
                    .block_task()
                    .await?;
                let response = connection
                    .send_request(PromptRequest::new(
                        session.session_id.clone(),
                        vec![ContentBlock::Text(
                            agent_client_protocol::schema::v1::TextContent::new(
                                "start the child and cancel its pending approval",
                            ),
                        )],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(response.stop_reason, StopReason::Cancelled);
                Ok(())
            });
        let client = tokio::time::timeout(std::time::Duration::from_secs(60), client)
            .await
            .expect("cancelled child prompt timed out");
        assert!(
            client.is_ok(),
            "ACP cancelled child prompt failed: {client:?}"
        );
        assert!(
            cancellation_count.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "ACP child permission request was not cancelled after withdrawal"
        );
        assert!(agent.await.expect("agent task").is_ok());
        server.verify().await;
    }

    pub(super) fn tool_calls_stream(calls: Vec<serde_json::Value>) -> String {
        let event = serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": calls},
                "finish_reason": "tool_calls"
            }]
        });
        let usage = serde_json::json!({
            "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        });
        format!("data: {event}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
    }

    pub(super) fn text_completion_stream(text: &str) -> String {
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
        });
        let end = serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let usage = serde_json::json!({
            "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        });
        format!("data: {chunk}\n\ndata: {end}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
    }

    fn text_completion_chunks_stream(chunks: &[&str]) -> String {
        let mut stream = String::new();
        for text in chunks {
            let chunk = serde_json::json!({
                "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
            });
            stream.push_str(&format!("data: {chunk}\n\n"));
        }
        let end = serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let usage = serde_json::json!({
            "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        });
        stream.push_str(&format!("data: {end}\n\ndata: {usage}\n\ndata: [DONE]\n\n"));
        stream
    }

    fn request_has_delegate(request: &wiremock::Request) -> bool {
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return false;
        };
        body["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool["function"]["name"] == "delegate")
        })
    }

    fn request_has_tool_result(request: &wiremock::Request) -> bool {
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return false;
        };
        body["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"))
    }

    fn request_has_spawn_notice(request: &wiremock::Request) -> bool {
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return false;
        };
        body["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Spawned subagent "))
            })
        })
    }

    fn tool_call_id_string(id: &agent_client_protocol::schema::v1::ToolCallId) -> String {
        id.to_string()
    }
}
