//! The MCP client on top of the `rmcp` crate. No other file names that crate.
//!
//! The text of an `rmcp` error holds what the server sent, so no error is passed
//! on: each one becomes an [`McpError`].

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ClientJsonRpcMessage,
    ClientRequest, ClientResult, ContentBlock, CustomResult, ErrorCode, ErrorData, Implementation,
    JsonRpcMessage, ListToolsRequest, PaginatedRequestParams, ProtocolVersion, ResourceContents,
    ServerJsonRpcMessage, ServerRequest, ServerResult, Tool,
};
use rmcp::service::{
    ClientInitializeError, Peer, PeerRequestOptions, RunningService, ServiceError, serve_client,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::{IntoTransport, Transport};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::discovery::{OfferedDefinition, OfferedTool, ToolCollector};
use super::secrets::KnownSecrets;
use super::{
    McpCallResult, McpConnection, McpError, McpResultBlock, McpServerConfig, McpServerError,
    McpSession, McpToolList, OmittedContent,
};
use crate::tools::canonicalize_json_keys;
use crate::visible::visible_excerpt;

/// The longest message that a server can send. A longer one is skipped without
/// being kept in memory, and its call fails, so this has to hold a large image
/// even though images are left out of the result.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MIME_TYPE_BYTES: usize = 128;

/// Whether a log event with this target comes from the MCP library. It logs
/// messages as the server sent them, which can hold a secret of the user, so a
/// host MUST NOT write these events anywhere, whatever log level is configured.
pub fn is_library_log(target: &str) -> bool {
    let path = target.strip_prefix("rmcp");
    path.is_some_and(|path| path.is_empty() || path.starts_with("::"))
}

/// Starts a session over a pair of streams and lists the tools of the server.
/// Both together get the startup timeout of the server.
///
/// No error of the server, now or later, holds one of the `secrets`.
pub(super) async fn connect_streams(
    server: &McpServerConfig,
    secrets: Arc<KnownSecrets>,
    reader: impl AsyncRead + Send + Unpin + 'static,
    writer: impl AsyncWrite + Send + Unpin + 'static,
) -> Result<McpSession, McpServerError> {
    let transport = AsyncRwTransport::new(reader, writer).with_max_line_length(MAX_MESSAGE_BYTES);
    connect(server, secrets, transport).await
}

async fn connect<T, E, A>(
    server: &McpServerConfig,
    secrets: Arc<KnownSecrets>,
    transport: T,
) -> Result<McpSession, McpServerError>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let started = Instant::now();
    let timeout = server.startup_timeout();
    let closed = Arc::new(AtomicBool::new(false));
    let transport = ToolsOnly {
        inner: transport.into_transport(),
        answer: JoinSet::new(),
        closed: Arc::clone(&closed),
    };
    let service = tokio::time::timeout(timeout, serve_client(client_config(), transport))
        .await
        .map_err(|_| McpError::TimedOut { after: timeout })
        .and_then(|started| started.map_err(|error| handshake_error(error, &secrets)))
        .map_err(McpServerError::Handshake)?;
    let tools = list_tools(service.peer(), server, &secrets, started)
        .await
        .map_err(McpServerError::ListTools)?;
    let connection = RmcpConnection {
        peer: service.peer().clone(),
        service: Mutex::new(service),
        closed,
        tool_timeout: server.tool_timeout(),
        secrets,
    };
    Ok(McpSession {
        connection: Arc::new(connection),
        tools,
    })
}

/// Announces no capability, so a server has no reason to send a request.
fn client_config() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("pluto", env!("CARGO_PKG_VERSION")),
    )
    // The default is a version without the `initialize` request.
    .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
}

/// Passes on only the answers of the server.
///
/// Requests from the server are refused here and not in a handler: `rmcp` runs
/// a task for each of them, so a server that sends many and reads none of the
/// answers would fill the memory. Here the next message is not read before the
/// last answer is written.
struct ToolsOnly<T> {
    inner: T,
    /// Holds at most one task. It runs on its own because the caller stops
    /// polling `receive` at any time, and a send that is not polled would keep
    /// the writer locked.
    answer: JoinSet<bool>,
    closed: Arc<AtomicBool>,
}

impl<T: Transport<RoleClient>> ToolsOnly<T> {
    async fn next_answer(&mut self) -> Option<ServerJsonRpcMessage> {
        loop {
            while let Some(sent) = self.answer.join_next().await {
                if !sent.unwrap_or(false) {
                    return None;
                }
            }
            match self.inner.receive().await? {
                JsonRpcMessage::Request(request) => {
                    let answer = match request.request {
                        ServerRequest::PingRequest(_) => {
                            ClientJsonRpcMessage::response(ClientResult::empty(()), request.id)
                        }
                        _ => ClientJsonRpcMessage::error(
                            ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "not supported", None),
                            Some(request.id),
                        ),
                    };
                    let send = self.inner.send(answer);
                    self.answer.spawn(async move { send.await.is_ok() });
                }
                JsonRpcMessage::Notification(_) => {}
                answer @ (JsonRpcMessage::Response(_) | JsonRpcMessage::Error(_)) => {
                    return Some(answer);
                }
            }
        }
    }
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for ToolsOnly<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let answer = self.next_answer().await;
        if answer.is_none() {
            self.closed.store(true, Ordering::Release);
        }
        answer
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.answer.shutdown().await;
        self.inner.close().await
    }
}

async fn list_tools(
    peer: &Peer<RoleClient>,
    server: &McpServerConfig,
    secrets: &KnownSecrets,
    started: Instant,
) -> Result<McpToolList, McpError> {
    let timeout = server.startup_timeout();
    let mut collector = ToolCollector::new(server, secrets);
    let mut cursor = None;
    loop {
        let is_first = cursor.is_none();
        let remaining = timeout.saturating_sub(started.elapsed());
        let (tools, next_cursor) = match request_page(peer, secrets, cursor, remaining).await {
            Ok(page) => page,
            Err(error) => {
                let error = match error {
                    McpError::TimedOut { .. } => McpError::TimedOut { after: timeout },
                    error => error,
                };
                if is_first || error == McpError::ConnectionClosed {
                    return Err(error);
                }
                return Ok(collector.interrupted(error));
            }
        };
        cursor = collector.add_page(tools, next_cursor);
        if cursor.is_none() {
            return Ok(collector.finish());
        }
    }
}

/// Not `Peer::list_tools`: that fails for the whole page if one tool is
/// malformed, and keeps pages in a cache for as long as the server says.
async fn request_page(
    peer: &Peer<RoleClient>,
    secrets: &KnownSecrets,
    cursor: Option<String>,
    timeout: Duration,
) -> Result<(Vec<OfferedTool>, Option<String>), McpError> {
    let params = PaginatedRequestParams::default().with_cursor(cursor);
    let request = ClientRequest::ListToolsRequest(ListToolsRequest::with_param(params));
    let result = peer
        .send_request_with_option(request, PeerRequestOptions::with_timeout(timeout))
        .await
        .map_err(|error| service_error(error, secrets))?
        .await_response()
        .await
        .map_err(|error| service_error(error, secrets))?;
    match result {
        ServerResult::ListToolsResult(page) => Ok((
            page.tools.into_iter().map(OfferedTool::from).collect(),
            page.next_cursor,
        )),
        ServerResult::CustomResult(CustomResult(Value::Object(mut page))) => {
            let Some(Value::Array(tools)) = page.remove("tools") else {
                return Err(McpError::UnexpectedResponse);
            };
            let next_cursor = match page.remove("nextCursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(cursor)) => Some(cursor),
                Some(_) => return Err(McpError::UnexpectedResponse),
            };
            Ok((
                tools.into_iter().map(OfferedTool::from).collect(),
                next_cursor,
            ))
        }
        _ => Err(McpError::UnexpectedResponse),
    }
}

impl From<Tool> for OfferedTool {
    fn from(tool: Tool) -> Self {
        Self {
            name: tool.name.into_owned(),
            definition: Some(OfferedDefinition {
                description: tool.description.map(|text| text.into_owned()),
                input_schema: Value::Object(Arc::unwrap_or_clone(tool.input_schema)),
            }),
        }
    }
}

/// Reads an entry of a page in which at least one is malformed.
impl From<Value> for OfferedTool {
    fn from(entry: Value) -> Self {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        serde_json::from_value::<Tool>(entry).map_or(
            Self {
                name,
                definition: None,
            },
            Self::from,
        )
    }
}

struct RmcpConnection {
    /// For the calls, so that they do not wait for the lock.
    peer: Peer<RoleClient>,
    /// Dropping it closes the connection.
    service: Mutex<RunningService<RoleClient, ClientConfig>>,
    /// Set as soon as either side has ended the connection.
    /// `RunningService::is_closed` does not report that the server is gone.
    closed: Arc<AtomicBool>,
    tool_timeout: Duration,
    secrets: Arc<KnownSecrets>,
}

impl fmt::Debug for RmcpConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RmcpConnection")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl McpConnection for RmcpConnection {
    async fn call_tool(
        &self,
        wire_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<McpCallResult, McpError> {
        if self.is_closed() {
            return Err(McpError::ConnectionClosed);
        }
        let request = CallToolRequestParams::new(wire_name.to_string()).with_arguments(arguments);
        // The method of the same name on the service calls the tool again if the
        // server asks for more input. If this future is dropped, it cancels the
        // request.
        let call = self.peer.call_tool(request);
        match tokio::time::timeout(self.tool_timeout, call).await {
            Ok(Ok(result)) => Ok(result.into()),
            Ok(Err(error)) => Err(service_error(error, &self.secrets)),
            Err(_) => Err(McpError::TimedOut {
                after: self.tool_timeout,
            }),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.peer.is_transport_closed()
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Err(error) = self.service.lock().await.close().await {
            // A panic message could quote the server.
            tracing::warn!(
                panicked = error.is_panic(),
                "the connection to an MCP server did not end cleanly"
            );
        }
    }
}

impl From<CallToolResult> for McpCallResult {
    fn from(result: CallToolResult) -> Self {
        let mut blocks: Vec<_> = result
            .content
            .into_iter()
            .map(McpResultBlock::from)
            .collect();
        let has_text = blocks
            .iter()
            .any(|block| matches!(block, McpResultBlock::Text(_)));
        if !has_text && let Some(structured) = result.structured_content {
            blocks.push(McpResultBlock::Text(
                canonicalize_json_keys(&structured).to_string(),
            ));
        }
        Self {
            is_error: result.is_error.unwrap_or(false),
            blocks,
        }
    }
}

impl From<ContentBlock> for McpResultBlock {
    fn from(block: ContentBlock) -> Self {
        let (kind, mime_type) = match block {
            ContentBlock::Text(content) => return Self::Text(content.text),
            ContentBlock::Image(content) => (OmittedContent::Image, Some(content.mime_type)),
            ContentBlock::Audio(content) => (OmittedContent::Audio, Some(content.mime_type)),
            ContentBlock::ResourceLink(link) => (OmittedContent::ResourceLink, link.mime_type),
            ContentBlock::Resource(content) => match content.resource {
                ResourceContents::TextResourceContents { text, .. } => return Self::Text(text),
                ResourceContents::BlobResourceContents { mime_type, .. } => {
                    (OmittedContent::BinaryResource, mime_type)
                }
                _ => (OmittedContent::Unknown, None),
            },
            _ => (OmittedContent::Unknown, None),
        };
        Self::Omitted {
            kind,
            mime_type: mime_type.map(|text| visible_excerpt(&text, MAX_MIME_TYPE_BYTES)),
        }
    }
}

fn service_error(error: ServiceError, secrets: &KnownSecrets) -> McpError {
    match error {
        ServiceError::McpError(error) => rejected(&error, secrets),
        ServiceError::TransportSend(_) => McpError::SendFailed,
        ServiceError::TransportClosed => McpError::ConnectionClosed,
        ServiceError::Timeout { timeout } => McpError::TimedOut { after: timeout },
        ServiceError::ResponseTooLarge { max_line_length } => McpError::ResponseTooLarge {
            max_bytes: max_line_length,
        },
        _ => McpError::UnexpectedResponse,
    }
}

fn handshake_error(error: ClientInitializeError, secrets: &KnownSecrets) -> McpError {
    match error {
        ClientInitializeError::JsonRpcError(error) => rejected(&error, secrets),
        ClientInitializeError::ConnectionClosed(_) => McpError::ConnectionClosed,
        ClientInitializeError::TransportError { .. } => McpError::SendFailed,
        ClientInitializeError::NoCompatibleProtocolVersion {
            server_supported, ..
        } => {
            let version = server_supported.first();
            let version = version.map_or("unknown", ProtocolVersion::as_str);
            McpError::unsupported_version(&secrets.hide(version))
        }
        _ => McpError::UnexpectedResponse,
    }
}

fn rejected(error: &ErrorData, secrets: &KnownSecrets) -> McpError {
    McpError::rejected(error.code.0, &secrets.hide(&error.message))
}

#[cfg(test)]
mod tests {
    use super::is_library_log;

    #[test]
    fn every_module_of_the_library_and_nothing_else_is_its_log() {
        for target in ["rmcp", "rmcp::service", "rmcp::transport::async_rw"] {
            assert!(is_library_log(target), "{target}");
        }
        for target in ["", "rmc", "rmcp_other", "rmcp:x", module_path!()] {
            assert!(!is_library_log(target), "{target}");
        }
    }
}
