//! Agent Client Protocol frontend for Pluto.
//!
//! This crate is a library, not a binary. `pluto-cli` owns process startup,
//! configuration discovery, and tracing; it builds [`AcpServeOptions`] and
//! calls [`serve`]. The transport is stdin/stdout and stdout is reserved
//! exclusively for ACP JSON-RPC frames.

mod event_map;
mod session;
mod state;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::schema::v1::{
    AgentCapabilities, CancelNotification, ContentBlock, Implementation, InitializeRequest,
    InitializeResponse, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
    NewSessionResponse, PromptRequest, PromptResponse, ResourceLink, SessionCapabilities,
    SessionId, SessionNotification,
};
use agent_client_protocol::{
    Agent, Client, ConnectTo, ConnectionTo, Error as AcpError, Result as AcpResult,
};
use pluto_engine::agent::AgentCatalog;
use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::credentials::Credentials;
use pluto_engine::history::History;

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
    /// The merged model catalog used to bind provider instances to model ids.
    /// The host owns loading the cache because the engine does not own paths.
    pub models: BTreeMap<String, ModelDescriptor>,
    /// Stored provider credentials supplied by the host without exposing paths
    /// or file-format concerns to the ACP library.
    pub credentials: Credentials,
}

/// Serve ACP over the process stdio transport until stdin closes.
///
/// Standard output is owned by the ACP transport. Callers must direct all
/// logging and diagnostics to stderr or files before invoking this function.
pub async fn serve(options: AcpServeOptions) -> anyhow::Result<()> {
    build_agent(Arc::new(AcpState::new(options)))
        .connect_to(agent_client_protocol::Stdio::new())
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
}

impl ConnectTo<Client> for PlutoAcpAgent {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> AcpResult<()> {
        build_agent(Arc::new(AcpState::new(self.options)))
            .connect_to(client)
            .await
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
    // version before this handler runs. Advertise only capabilities backed by
    // the current engine: durable `session/load`, baseline text/resource-link
    // prompt input, and no MCP/additional-root integration.
    let capabilities = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(SessionCapabilities::new());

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
    reject_unsupported_session_fields(request.mcp_servers, request.additional_directories)?;
    let session_id = uuid::Uuid::new_v4().to_string();

    match state
        .create_session(session_id.clone(), cwd, connection)
        .await
    {
        Ok(session) => {
            tracing::info!(session_id = %session.session_id(), "created ACP session");
            responder.respond(NewSessionResponse::new(SessionId::new(session_id)))
        }
        Err(error) => responder.respond_with_error(error),
    }
}

async fn load_session(
    state: Arc<AcpState>,
    request: LoadSessionRequest,
    responder: agent_client_protocol::Responder<LoadSessionResponse>,
    connection: ConnectionTo<Client>,
) -> AcpResult<()> {
    let cwd = validate_workspace(&request.cwd)?;
    reject_unsupported_session_fields(request.mcp_servers, request.additional_directories)?;
    let session_id = request.session_id.to_string();

    match state
        .load_session(session_id.clone(), cwd, connection.clone())
        .await
    {
        Ok((session, resumed_entries)) => {
            for entry in resumed_entries {
                for update in event_map::history_entry_updates(entry) {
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

fn reject_unsupported_session_fields(
    mcp_servers: Vec<agent_client_protocol::schema::v1::McpServer>,
    additional_directories: Vec<PathBuf>,
) -> AcpResult<()> {
    if !mcp_servers.is_empty() {
        return Err(
            AcpError::invalid_params().data("mcpServers are not supported by this ACP version")
        );
    }
    if !additional_directories.is_empty() {
        return Err(AcpError::invalid_params()
            .data("additionalDirectories are not supported by this ACP version"));
    }
    Ok(())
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

    async fn test_options() -> AcpServeOptions {
        AcpServeOptions {
            config: EngineConfig::default(),
            catalog: Arc::new(AgentCatalog::builder().with_builtins().build()),
            history: Arc::new(History::in_memory().await.expect("in-memory history")),
            active_agent: "build".to_string(),
            active_model: String::new(),
            context_limit: Some(32_000),
            auto_approve: false,
            models: BTreeMap::new(),
            credentials: Credentials::default(),
        }
    }

    #[tokio::test]
    async fn channel_handshake_session_creation_and_unsupported_input_are_protocol_errors() {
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

                let session = connection
                    .send_request(NewSessionRequest::new(workspace.path()))
                    .block_task()
                    .await?;
                assert!(!session.session_id.to_string().is_empty());

                let unsupported =
                    NewSessionRequest::new(workspace.path()).mcp_servers(vec![McpServer::Stdio(
                        McpServerStdio::new("fixture", "/bin/true"),
                    )]);
                let error = connection
                    .send_request(unsupported)
                    .block_task()
                    .await
                    .expect_err("MCP must be rejected instead of silently ignored");
                assert_eq!(error.code, ErrorCode::InvalidParams);
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "client protocol run failed: {client:?}");
        assert!(server.await.expect("server task").is_ok());
    }

    #[tokio::test]
    async fn channel_load_replays_durable_history_without_starting_work() {
        let workspace = tempfile::tempdir().expect("workspace");
        let options = test_options().await;
        let runtime_parts = pluto_engine::runtime::build(
            &options.config,
            pluto_engine::runtime::RuntimeOptions::new(
                Arc::clone(&options.history),
                workspace.path(),
                Arc::clone(&options.catalog),
                options.active_agent.clone(),
                options.active_model.clone(),
            )
            .with_context_limit(options.context_limit),
        )
        .await
        .expect("runtime");
        runtime_parts
            .runner
            .record_prompt("resume-id", "persisted prompt")
            .await
            .expect("record prompt");
        drop(runtime_parts);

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
                Ok(())
            })
            .await;
        assert!(client.is_ok(), "ACP load failed: {client:?}");
        let notification = updates_rx.try_recv().expect("history update");
        match notification.update {
            SessionUpdate::UserMessageChunk(chunk) => match chunk.content {
                agent_client_protocol::schema::v1::ContentBlock::Text(text) => {
                    assert_eq!(text.text, "persisted prompt")
                }
                _ => panic!("history update was not text"),
            },
            other => panic!("unexpected history update: {other:?}"),
        }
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
    async fn channel_prompt_forwards_text_and_resource_links() {
        let workspace = tempfile::tempdir().expect("workspace");
        let attached_path = workspace.path().join("acp.rs");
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
            models: BTreeMap::new(),
            credentials: Credentials::default(),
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
                    .send_request(NewSessionRequest::new(workspace.path()))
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

    #[tokio::test]
    async fn channel_tool_approval_preserves_exact_arguments_and_runs_the_allowed_call() {
        let workspace = tempfile::tempdir().expect("workspace");
        let server = MockServer::start().await;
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
            "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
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
            models: BTreeMap::new(),
            credentials: Credentials::default(),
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
                async |request: RequestPermissionRequest, responder, _connection| {
                    assert_eq!(request.tool_call.tool_call_id.to_string(), "call-1");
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
        // hung approval round trip rather than hang the suite forever. Five
        // seconds was not enough of a margin — this covers session creation, a
        // prompt, the mock provider, the approval hop and a tool run, and it
        // flaked once under `cargo test --workspace` while a compile was still
        // saturating the machine. Generous enough that only a real hang trips it.
        let client = tokio::time::timeout(std::time::Duration::from_secs(60), client)
            .await
            .expect("approval prompt timed out");
        assert!(client.is_ok(), "ACP approval prompt failed: {client:?}");

        let mut tool_announcements = 0;
        let mut saw_completed = false;
        while let Ok(notification) = updates_rx.try_recv() {
            match notification.update {
                SessionUpdate::ToolCall(tool_call)
                    if tool_call.tool_call_id.to_string() == "call-1" =>
                {
                    tool_announcements += 1;
                }
                SessionUpdate::ToolCallUpdate(update)
                    if update.tool_call_id.to_string() == "call-1"
                        && update.fields.status
                            == Some(
                                agent_client_protocol::schema::v1::ToolCallStatus::Completed,
                            ) =>
                {
                    saw_completed = true;
                }
                _ => {}
            }
        }
        assert_eq!(
            tool_announcements, 1,
            "tool call was announced more than once"
        );
        assert!(saw_completed, "approved tool did not complete over ACP");
        assert!(agent.await.expect("agent task").is_ok());
    }
}
