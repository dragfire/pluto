//! What can go wrong with a server or one of its tools.
//!
//! Every text that a server chose is in visible characters and bounded.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use thiserror::Error;

use super::{McpConfigError, McpServerSource, McpTransportKind, ValueError};
use crate::tools::NamespaceId;
use crate::visible::visible_excerpt;

const MAX_SHOWN_NAME_BYTES: usize = 128;
const MAX_SHOWN_MESSAGE_BYTES: usize = 1024;

/// Why a request to a server failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpError {
    #[error("the connection to the server is closed")]
    ConnectionClosed,
    #[error("the request could not be sent to the server")]
    SendFailed,
    #[error("the server did not answer within {} s", .after.as_secs_f64())]
    TimedOut { after: Duration },
    #[error("the server answered with error {code}: {message}")]
    Rejected { code: i32, message: String },
    #[error("the answer of the server is larger than {max_bytes} bytes")]
    ResponseTooLarge { max_bytes: usize },
    #[error("the server uses protocol version `{version}`, which is not supported")]
    UnsupportedVersion { version: String },
    #[error("the answer of the server does not follow the protocol")]
    UnexpectedResponse,
    #[error("the server cannot be reached")]
    Unreachable,
    #[error("the connection broke before the server had answered")]
    Interrupted,
    #[error("the server no longer knows this session")]
    SessionEnded,
    #[error("the server refused the credentials (HTTP {status})")]
    Unauthorized { status: u16 },
    #[error("the server redirects to another place (HTTP {status}), which is not followed")]
    Redirected { status: u16 },
    #[error("the server answered with HTTP status {status}")]
    HttpStatus { status: u16 },
}

impl McpError {
    pub(super) fn rejected(code: i32, message: &str) -> Self {
        Self::Rejected {
            code,
            message: visible_excerpt(message, MAX_SHOWN_MESSAGE_BYTES),
        }
    }

    pub(super) fn unsupported_version(version: &str) -> Self {
        Self::UnsupportedVersion {
            version: visible_excerpt(version, MAX_SHOWN_NAME_BYTES),
        }
    }
}

/// Why no tool of a server can be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpServerError {
    #[error(transparent)]
    Config(#[from] McpConfigError),
    #[error("{0}")]
    ProjectFile(&'static str),
    #[error("the name is used more than once, so none of these servers is started")]
    DuplicateKey,
    #[error("the `{0}` transport is not supported yet")]
    UnsupportedTransport(McpTransportKind),
    #[error(transparent)]
    Value(#[from] ValueError),
    /// `reason` comes from the operating system.
    #[error("its command could not be started: {reason}")]
    Spawn { reason: String },
    /// `reason` comes from the HTTP library.
    #[error("no HTTP client could be set up: {reason}")]
    HttpClient { reason: String },
    #[error("the session could not be started: {0}")]
    Handshake(McpError),
    #[error("the tools could not be listed: {0}")]
    ListTools(McpError),
}

/// A server that is left out. The others stay usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerFailure {
    server: String,
    key: Option<NamespaceId>,
    sources: BTreeSet<McpServerSource>,
    transport: Option<McpTransportKind>,
    reason: McpServerError,
}

impl McpServerFailure {
    /// `server` is the name as written, which may break the grammar of
    /// [`NamespaceId`].
    pub fn new(
        server: &str,
        sources: impl IntoIterator<Item = McpServerSource>,
        reason: impl Into<McpServerError>,
    ) -> Self {
        Self {
            server: visible_excerpt(server, MAX_SHOWN_NAME_BYTES),
            key: server.parse().ok(),
            sources: sources.into_iter().collect(),
            transport: None,
            reason: reason.into(),
        }
    }

    /// Keeps a visible client name while merging collisions by its checked key.
    pub(super) fn new_for_key(
        server: &str,
        key: NamespaceId,
        sources: impl IntoIterator<Item = McpServerSource>,
        reason: impl Into<McpServerError>,
    ) -> Self {
        Self {
            server: visible_excerpt(server, MAX_SHOWN_NAME_BYTES),
            key: Some(key),
            sources: sources.into_iter().collect(),
            transport: None,
            reason: reason.into(),
        }
    }

    pub(super) fn with_transport(mut self, transport: Option<McpTransportKind>) -> Self {
        self.transport = transport;
        self
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// The checked key of this entry, if it could be determined.
    pub(super) fn key(&self) -> Option<&NamespaceId> {
        self.key.as_ref()
    }

    /// `None` if the entry does not say, or if there is more than one entry.
    pub fn transport(&self) -> Option<McpTransportKind> {
        self.transport
    }

    /// Where the server is configured.
    pub fn sources(&self) -> &BTreeSet<McpServerSource> {
        &self.sources
    }

    pub fn reason(&self) -> &McpServerError {
        &self.reason
    }
}

impl fmt::Display for McpServerFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if matches!(&self.reason, McpServerError::ProjectFile(_)) {
            return write!(formatter, "project .mcp.json {}", self.reason);
        }
        write!(formatter, "MCP server `{}` (", self.server)?;
        for (index, source) in self.sources.iter().enumerate() {
            let separator = if index == 0 { "" } else { ", " };
            write!(formatter, "{separator}{source}")?;
        }
        write!(formatter, "): {}", self.reason)
    }
}

/// Why one tool of a server is left out.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpToolError {
    #[error("its definition does not follow the protocol")]
    Malformed,
    #[error("its name is longer than {max} bytes")]
    NameTooLong { max: usize },
    #[error("its input schema cannot be used: {0}")]
    Schema(#[from] SchemaError),
    #[error("the name `{exposed_name}` is already taken")]
    NameTaken { exposed_name: String },
    #[error("`enabled_tools` names it, but the server does not offer it")]
    NotOffered,
    #[error(
        "a request to the model has no room for it; name the tools you need in `enabled_tools`"
    )]
    NoRoom,
}

/// Why a model provider would reject an input schema.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SchemaError {
    #[error("its `type` is not `object`")]
    NotAnObject,
    #[error("`{0}` is not allowed at the top level")]
    TopLevelKeyword(&'static str),
    #[error("its `properties` is not an object")]
    InvalidProperties,
    #[error("it is larger than {max} bytes")]
    TooLarge { max: usize },
}

/// A tool that is left out. The others stay usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolFailure {
    server: NamespaceId,
    tool: String,
    reason: McpToolError,
}

impl McpToolFailure {
    pub(crate) fn new(
        server: NamespaceId,
        wire_name: &str,
        reason: impl Into<McpToolError>,
    ) -> Self {
        Self {
            server,
            tool: visible_excerpt(wire_name, MAX_SHOWN_NAME_BYTES),
            reason: reason.into(),
        }
    }

    pub fn server(&self) -> &NamespaceId {
        &self.server
    }

    /// The wire name, for display only.
    pub fn tool(&self) -> &str {
        &self.tool
    }

    pub fn reason(&self) -> &McpToolError {
        &self.reason
    }
}

impl fmt::Display for McpToolFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "tool `{}` of MCP server `{}`: {}",
            self.tool, self.server, self.reason
        )
    }
}
