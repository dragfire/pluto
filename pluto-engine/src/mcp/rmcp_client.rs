//! The MCP client on top of the `rmcp` crate. No other file names that crate.
//!
//! The text of an `rmcp` error holds what the server sent, so no error is passed
//! on: each one becomes an [`McpError`].

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{HeaderName, HeaderValue};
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
use rmcp::transport::common::client_side_sse::{BoxedSseResponse, FixedInterval};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use rmcp::transport::{
    DynamicTransportError, IntoTransport, StreamableHttpClientTransport, Transport,
};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::discovery::{OfferedDefinition, OfferedTool, ToolCollector};
use super::secrets::KnownSecrets;
use super::{
    McpCallResult, McpConnection, McpError, McpResultBlock, McpServerConfig, McpServerError,
    McpSession, McpToolList, OmittedContent, ServerUrl,
};
use crate::tools::canonicalize_json_keys;
use crate::visible::visible_excerpt;

/// The longest message that a server can send. A longer one is skipped or cut
/// off without being kept in memory, and its call fails, so this has to hold a
/// large image even though images are left out of the result.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MIME_TYPE_BYTES: usize = 128;
/// How long to wait before an answer over HTTP that broke off is asked for
/// again, and how often that may fail in a row.
const RESUME_DELAY: Duration = Duration::from_millis(500);
const RESUME_ATTEMPTS: usize = 3;
const EVENT_TOO_LARGE: &str = "SSE event exceeded the maximum size";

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
    connect(server, secrets, transport, Answers::InTurn, Arc::default()).await
}

/// [`connect_streams`] for a server at a URL, with the headers in every request.
pub(super) async fn connect_http(
    server: &McpServerConfig,
    url: &ServerUrl,
    client: reqwest::Client,
    headers: HashMap<HeaderName, HeaderValue>,
    secrets: Arc<KnownSecrets>,
) -> Result<McpSession, McpServerError> {
    let link = Arc::new(Link::default());
    let abandoned = CancellationToken::new();
    let if_the_start_fails = abandoned.clone().drop_guard();
    let client = HttpClient {
        client,
        abandoned,
        link: Arc::clone(&link),
    };
    let transport = http_transport(url.expose(), client, headers);
    let session = connect(server, secrets, transport, Answers::IfIdle, link).await?;
    if_the_start_fails.disarm();
    Ok(session)
}

/// The transport of the library, with its bounds.
fn http_transport(
    url: &str,
    client: HttpClient,
    headers: HashMap<HeaderName, HeaderValue>,
) -> StreamableHttpClientTransport<HttpClient> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers);
    // A new session would send the failed message a second time.
    config.reinit_on_expired_session = false;
    config.max_sse_event_size = MAX_MESSAGE_BYTES;
    config.max_json_response_size = MAX_MESSAGE_BYTES;
    // Each message that waits in a queue can be as large as that.
    config.channel_buffer_capacity = 1;
    let mut resume = FixedInterval::default();
    resume.max_times = Some(RESUME_ATTEMPTS);
    resume.duration = RESUME_DELAY;
    config.retry_config = Arc::new(resume);
    StreamableHttpClientTransport::with_client(client, config)
}

/// What the transport of one connection finds out about it.
#[derive(Debug, Default)]
struct Link {
    /// Set as soon as either side has ended the connection, or the server has
    /// forgotten the session. `RunningService::is_closed` does not report the
    /// latter.
    closed: AtomicBool,
    /// Whether the last request over HTTP that ended could not connect.
    connect_failed: AtomicBool,
    /// Events of a stream that were too large. Such a stream just ends, so this
    /// tells why its request got no answer.
    oversized_events: AtomicU64,
}

async fn connect<T, E, A>(
    server: &McpServerConfig,
    secrets: Arc<KnownSecrets>,
    transport: T,
    answers: Answers,
    link: Arc<Link>,
) -> Result<McpSession, McpServerError>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let started = Instant::now();
    let timeout = server.startup_timeout();
    let transport = ToolsOnly {
        inner: transport.into_transport(),
        answer: JoinSet::new(),
        answers,
        link: Arc::clone(&link),
    };
    let service = tokio::time::timeout(timeout, serve_client(client_config(), transport))
        .await
        .map_err(|_| McpError::TimedOut { after: timeout })
        .and_then(|started| started.map_err(|error| handshake_error(error, &secrets)))
        .map_err(McpServerError::Handshake)?;
    let tools = list_tools(service.peer(), server, &secrets, &link, started)
        .await
        .map_err(McpServerError::ListTools)?;
    let connection = RmcpConnection {
        peer: service.peer().clone(),
        service: Mutex::new(service),
        link,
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
/// answers would fill the memory. Here at most one answer is on its way.
struct ToolsOnly<T> {
    inner: T,
    /// Holds at most one task. It runs on its own because the caller stops
    /// polling `receive` at any time, and a send that is not polled would keep
    /// the writer locked.
    answer: JoinSet<bool>,
    answers: Answers,
    link: Arc<Link>,
}

/// What happens to further requests while an answer is on its way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answers {
    /// Nothing is read before the answer is written, so the server has to wait.
    /// A write that fails means that the pipe is broken.
    InTurn,
    /// They get no answer. Over HTTP the answer is sent by the same task that
    /// hands over what is read, so to stop reading could stop both for good,
    /// and one failed request says nothing about the next.
    IfIdle,
}

impl<T: Transport<RoleClient>> ToolsOnly<T> {
    async fn next_answer(&mut self) -> Option<ServerJsonRpcMessage> {
        loop {
            match self.answers {
                Answers::InTurn => {
                    while let Some(sent) = self.answer.join_next().await {
                        if !sent.unwrap_or(false) {
                            return None;
                        }
                    }
                }
                Answers::IfIdle => while self.answer.try_join_next().is_some() {},
            }
            match self.inner.receive().await? {
                // Only with `IfIdle` can an answer still be on its way here.
                JsonRpcMessage::Request(_) if !self.answer.is_empty() => {}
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
            self.link.closed.store(true, Ordering::Release);
        }
        answer
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.answer.shutdown().await;
        self.inner.close().await
    }
}

/// The client of the library for one server, with what it sends by itself kept
/// within bounds and without the texts of the server in its errors.
#[derive(Clone)]
struct HttpClient {
    client: reqwest::Client,
    /// Cancelled if the start fails. The library waits for some requests and
    /// streams of the start without watching whether anyone still wants them.
    abandoned: CancellationToken,
    link: Arc<Link>,
}

type HttpError = StreamableHttpError<reqwest::Error>;

impl HttpClient {
    async fn unless_abandoned<T>(
        &self,
        request: impl Future<Output = Result<T, HttpError>>,
    ) -> Result<T, HttpError> {
        match self.abandoned.run_until_cancelled(request).await {
            Some(result) => self.observed(result),
            None => Err(StreamableHttpError::TransportChannelClosed),
        }
    }

    fn watched(&self, stream: BoxedSseResponse) -> BoxedSseResponse {
        let link = Arc::clone(&self.link);
        stream
            .inspect(move |event| {
                // The library keeps the type of this error to itself.
                if let Err(error) = event
                    && error.to_string().contains(EVENT_TOO_LARGE)
                {
                    link.oversized_events.fetch_add(1, Ordering::Release);
                }
            })
            .take_until(self.abandoned.clone().cancelled_owned())
            .boxed()
    }

    /// Notes what a request has shown about the server, and drops what the
    /// server wrote, which the library would log and carry along.
    fn observed<T>(&self, result: Result<T, HttpError>) -> Result<T, HttpError> {
        let connect_failed = matches!(
            &result,
            Err(StreamableHttpError::Client(error)) if error.is_connect()
        );
        self.link
            .connect_failed
            .store(connect_failed, Ordering::Release);
        if matches!(result, Err(StreamableHttpError::SessionExpired)) {
            self.link.closed.store(true, Ordering::Release);
        }
        result.map_err(Self::without_server_text)
    }

    fn without_server_text(error: HttpError) -> HttpError {
        let status = |status: u16| format!("HTTP {status}").into();
        match error {
            StreamableHttpError::UnexpectedServerResponse(text) => {
                StreamableHttpError::UnexpectedServerResponse(
                    status_in(&text).map_or_else(Default::default, status),
                )
            }
            StreamableHttpError::AuthRequired(_) => {
                StreamableHttpError::UnexpectedServerResponse(status(401))
            }
            StreamableHttpError::InsufficientScope(_) => {
                StreamableHttpError::UnexpectedServerResponse(status(403))
            }
            StreamableHttpError::UnexpectedContentType(_) => {
                StreamableHttpError::UnexpectedContentType(None)
            }
            error => error,
        }
    }
}

impl StreamableHttpClient for HttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let limits = StreamableHttpResponseLimits::default();
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits,
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let request = self.client.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits,
        );
        Ok(match self.unless_abandoned(request).await? {
            StreamableHttpPostResponse::Sse(stream, session_id) => {
                StreamableHttpPostResponse::Sse(self.watched(stream), session_id)
            }
            response => response,
        })
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        let request = self
            .client
            .delete_session(uri, session_id, auth_header, custom_headers);
        self.observed(request.await)
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, HttpError> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            MAX_MESSAGE_BYTES,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxedSseResponse, HttpError> {
        // Without an event to resume after, this is the stream on which a server
        // can send messages at any time. Pluto has no use for them.
        if last_event_id.is_none() {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        // The server says how long to wait, and it can say not at all.
        tokio::time::sleep(RESUME_DELAY).await;
        // The library drops this request with the stream that it resumes.
        let response = self
            .client
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await;
        Ok(self.watched(self.observed(response)?))
    }
}

/// The status of a response that the library describes as `HTTP 401 ...: body`.
fn status_in(text: &str) -> Option<u16> {
    text.strip_prefix("HTTP ")?.get(..3)?.parse().ok()
}

async fn list_tools(
    peer: &Peer<RoleClient>,
    server: &McpServerConfig,
    secrets: &KnownSecrets,
    link: &Link,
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
                    McpError::ConnectionClosed => unanswered(peer, link, 0),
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
    link: Arc<Link>,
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
        let oversized_before = self.link.oversized_events.load(Ordering::Acquire);
        match tokio::time::timeout(self.tool_timeout, call).await {
            Ok(Ok(result)) => Ok(result.into()),
            Ok(Err(error)) => Err(match service_error(error, &self.secrets) {
                McpError::ConnectionClosed => unanswered(&self.peer, &self.link, oversized_before),
                error => error,
            }),
            Err(_) => Err(McpError::TimedOut {
                after: self.tool_timeout,
            }),
        }
    }

    fn is_closed(&self) -> bool {
        self.link.closed.load(Ordering::Acquire) || self.peer.is_transport_closed()
    }

    fn last_connect_failed(&self) -> bool {
        self.link.connect_failed.load(Ordering::Acquire)
    }

    async fn close(&self) {
        self.link.closed.store(true, Ordering::Release);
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

/// Why a request got no answer. Over HTTP the answer to one request can end
/// while the connection stays usable.
fn unanswered(peer: &Peer<RoleClient>, link: &Link, oversized_before: u64) -> McpError {
    if link.closed.load(Ordering::Acquire) || peer.is_transport_closed() {
        McpError::ConnectionClosed
    } else if link.oversized_events.load(Ordering::Acquire) != oversized_before {
        McpError::ResponseTooLarge {
            max_bytes: MAX_MESSAGE_BYTES,
        }
    } else {
        McpError::Interrupted
    }
}

/// `None` for the transport over pipes, whose errors say nothing more than that
/// the write failed.
fn transport_error(error: &DynamicTransportError) -> Option<McpError> {
    let error = error.error.downcast_ref::<HttpError>()?;
    let status = |status| match status {
        401 | 403 => McpError::Unauthorized { status },
        300..=399 => McpError::Redirected { status },
        _ => McpError::HttpStatus { status },
    };
    Some(match error {
        StreamableHttpError::SessionExpired => McpError::SessionEnded,
        StreamableHttpError::Client(error) if error.is_connect() => McpError::Unreachable,
        StreamableHttpError::Client(error) if error.is_builder() => McpError::SendFailed,
        StreamableHttpError::Client(_) | StreamableHttpError::Io(_) => McpError::Interrupted,
        StreamableHttpError::HttpStatus(error) => status(error.status),
        StreamableHttpError::UnexpectedServerResponse(text) => {
            status_in(text).map_or(McpError::UnexpectedResponse, status)
        }
        StreamableHttpError::ResponseBodyTooLarge { max_size } => McpError::ResponseTooLarge {
            max_bytes: *max_size,
        },
        StreamableHttpError::TransportChannelClosed => McpError::ConnectionClosed,
        _ => McpError::UnexpectedResponse,
    })
}

fn service_error(error: ServiceError, secrets: &KnownSecrets) -> McpError {
    match error {
        ServiceError::McpError(error) => rejected(&error, secrets),
        ServiceError::TransportSend(error) => {
            transport_error(&error).unwrap_or(McpError::SendFailed)
        }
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
        ClientInitializeError::TransportError { error, .. } => {
            transport_error(&error).unwrap_or(McpError::SendFailed)
        }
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
    use super::*;

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_sends_faster_than_its_messages_are_read_is_held_back() {
        use crate::mcp_http::{HttpFixture, Server};
        use serde_json::json;

        const OFFERED: usize = 30;
        let (report, taken) = std::sync::mpsc::channel();
        let report = std::sync::Mutex::new(report);
        let fixture = HttpFixture::start(move |request, wire| {
            if request.rpc().as_deref() != Some("tools/call") {
                return Server::default().reply(request, wire);
            }
            let data = "x".repeat(4 * 1024 * 1024);
            let notification = json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": { "level": "info", "data": data },
            });
            wire.give_up_after(Duration::from_secs(1));
            wire.begin_events();
            let taken = (0..OFFERED)
                .take_while(|_| wire.event(&notification))
                .count();
            report.lock().unwrap().send(taken).unwrap();
        });
        let client = HttpClient {
            client: reqwest::Client::new(),
            abandoned: CancellationToken::new(),
            link: Arc::default(),
        };
        let mut transport = http_transport(&fixture.url(), client, HashMap::new());
        let client = json!({ "name": "test", "version": "1" });
        let params = json!({
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": client,
        });
        for message in [
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "t" } }),
        ] {
            let is_first = message["method"] == "initialize";
            let message = serde_json::from_value(message).unwrap();
            let limit = Duration::from_secs(10);
            let sent = tokio::time::timeout(limit, transport.send(message)).await;
            sent.expect("the message is sent").unwrap();
            // Nothing is read after this one.
            if is_first {
                let answer = tokio::time::timeout(limit, transport.receive()).await;
                answer.expect("an answer").unwrap();
            }
        }

        let taken =
            tokio::task::spawn_blocking(move || taken.recv_timeout(Duration::from_secs(30)));
        let taken = taken.await.unwrap().unwrap();

        // Those that the queues and the sockets hold.
        assert!(taken < OFFERED / 2, "{taken}");
        // Not closed: the library's `close` waits for its worker, which waits
        // for room in a queue here.
        drop(transport);
    }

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
