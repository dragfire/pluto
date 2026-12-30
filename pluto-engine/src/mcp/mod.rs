//! Tools from MCP servers.
//!
//! These types name no MCP library. The one in use is known only to
//! `rmcp_client`.

mod config;
mod discovery;
mod failure;
mod names;
mod rmcp_client;
#[cfg(test)]
mod session_tests;
mod sources;
mod value;

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};

pub use config::{
    HttpServer, McpConfig, McpConfigError, McpServerConfig, McpSettingsError, McpTransport,
    McpTransportKind, ServerUrl, StdioServer,
};
pub use discovery::{McpToolList, McpToolSpec, PartialList};
pub use failure::{
    McpError, McpServerError, McpServerFailure, McpToolError, McpToolFailure, SchemaError,
};
pub use names::{NamedMcpTool, exposed_tool_name, name_tools};
pub use rmcp_client::connect_streams;
pub use sources::{McpServerSet, McpServerSource, merge_sources};
pub use value::{EnvVarName, ValueError, ValueSource};

/// A server that has been connected and asked for its tools.
#[derive(Debug)]
pub struct McpSession {
    /// Dropping the last handle closes the connection.
    pub connection: Arc<dyn McpConnection>,
    pub tools: McpToolList,
}

/// Several calls can run at once on one connection.
#[async_trait]
pub trait McpConnection: fmt::Debug + Send + Sync {
    /// Runs a tool under its wire name, for at most the tool timeout of the
    /// server. Dropping the future cancels this call and no other.
    ///
    /// `Ok` includes an error that the tool itself reports.
    async fn call_tool(
        &self,
        wire_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<McpCallResult, McpError>;

    /// Whether the connection has ended. It does not come back: every later
    /// call fails at once.
    fn is_closed(&self) -> bool;
}

/// What a tool returned. All of it was chosen by the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallResult {
    /// The tool ran and reports a failure.
    pub is_error: bool,
    pub blocks: Vec<McpResultBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpResultBlock {
    Text(String),
    /// Content that is not text, without its data and its address.
    Omitted {
        kind: OmittedContent,
        /// In visible characters, at most 128 bytes.
        mime_type: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmittedContent {
    Image,
    Audio,
    BinaryResource,
    ResourceLink,
    /// A kind that this version of Pluto does not know.
    Unknown,
}
