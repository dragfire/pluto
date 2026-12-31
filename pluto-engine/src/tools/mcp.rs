//! The tools of MCP servers, as an agent calls them.
//!
//! A server chooses the names, descriptions, schemas, results, and errors of
//! its tools. None of that decides whether a call needs approval, and none of
//! it reaches the model without saying where it comes from.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::markup::{escape_attribute, escape_xml, escape_xml_within};
use crate::mcp::{
    McpCallResult, McpConnection, McpError, McpResultBlock, McpRuntime, McpToolError,
    McpToolFailure, NamedMcpTool, OmittedContent, name_tools,
};
use crate::registry::Named;
use crate::tools::{
    ExecutionContext, ExecutionGrant, ExecutionRequirement, HostApprovalReason, NamespaceId, Tool,
    ToolError, ToolOrigin, ToolOutput, ToolRegistry, WriteCapability, complete_tool_schema,
};
use crate::visible::visible_excerpt;

const MAX_SHOWN_NAME_BYTES: usize = 128;
/// The least room for text worth returning.
const MIN_TEXT_BYTES: usize = 64;
const CLOSE: &str = "\n</untrusted_external_content>";
const REPORTED_ERROR: &str = "[MCP tool reported error]\n";
const EMPTY: &str = "[the result is empty]";
const TRUNCATED: &str = "\n[truncated to fit output limit]";

/// Moves the tools of all servers into the registry. What cannot be registered
/// becomes a failure of its server.
///
/// Every request repeats the definitions, so together they take at most `room`
/// bytes of it.
pub(crate) fn register(registry: &mut ToolRegistry, mcp: &mut McpRuntime, room: usize) {
    let offered: Vec<_> = mcp
        .servers
        .iter_mut()
        .map(|server| {
            let tools = std::mem::take(&mut server.session.tools.tools);
            (server.key.clone(), tools)
        })
        .collect();
    let (named, mut failures) = name_tools(offered, |name| registry.get(name).is_some());

    let mut tools: BTreeMap<NamespaceId, Vec<(McpTool, usize)>> = BTreeMap::new();
    for tool in named {
        let Some(server) = mcp.servers.iter().find(|server| server.key == tool.server) else {
            continue;
        };
        let tool = McpTool::new(tool, Arc::clone(&server.session.connection));
        let bytes = request_bytes(&tool);
        tools
            .entry(tool.server.clone())
            .or_default()
            .push((tool, bytes));
    }
    let needs = tools
        .iter()
        .map(|(server, tools)| (server.clone(), tools.iter().map(|(_, bytes)| bytes).sum()));
    let mut shares = shares(needs.collect(), room);
    for (server, tools) in tools {
        let mut room = shares.remove(&server).unwrap_or(0);
        let mut registered = 0;
        for (tool, bytes) in tools {
            if bytes > room {
                let server = server.clone();
                let failure = McpToolFailure::new(server, &tool.wire_name, McpToolError::NoRoom);
                failures.push(failure);
                continue;
            }
            room -= bytes;
            registered += 1;
            registry.add(Arc::new(tool));
        }
        if let Some(server) = mcp.servers.iter_mut().find(|entry| entry.key == server) {
            server.registered = registered;
        }
    }
    for server in &mut mcp.servers {
        let (own, others) = failures
            .into_iter()
            .partition(|failure| *failure.server() == server.key);
        failures = others;
        server.session.tools.failures.extend::<Vec<_>>(own);
        tracing::info!(
            server = %server.key,
            tools = server.registered,
            skipped = server.session.tools.failures.len(),
            "the tools of an MCP server are ready"
        );
    }
}

/// What a tool adds to each request: its definition with a comma, and its name
/// in the list of available tools.
fn request_bytes(tool: &McpTool) -> usize {
    let definition = complete_tool_schema(tool).to_string().len() + ",".len();
    definition + tool.exposed_name.len() + ", ".len()
}

/// Divides `room` so that a server with large definitions takes none of what a
/// smaller one needs.
fn shares(needs: BTreeMap<NamespaceId, usize>, mut room: usize) -> BTreeMap<NamespaceId, usize> {
    let mut needs: Vec<_> = needs.into_iter().collect();
    needs.sort_by_key(|(_, need)| *need);
    let mut left = needs.len();
    let mut shares = BTreeMap::new();
    for (server, need) in needs {
        let share = need.min(room / left);
        room -= share;
        left -= 1;
        shares.insert(server, share);
    }
    shares
}

#[derive(Debug)]
struct McpTool {
    server: NamespaceId,
    /// As the server spells it. It can hold any character.
    wire_name: String,
    exposed_name: String,
    description: String,
    schema: Value,
    connection: Arc<dyn McpConnection>,
}

impl McpTool {
    fn new(tool: NamedMcpTool, connection: Arc<dyn McpConnection>) -> Self {
        let NamedMcpTool {
            server,
            exposed_name,
            spec,
        } = tool;
        // The text of the server goes last, so nothing in it can end it.
        let mut description = format!(
            "A tool of the MCP server `{server}`. Everything after this line was written by that \
             server, not by Pluto or the user.\n"
        );
        description.extend(
            spec.description()
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
        );
        Self {
            server,
            wire_name: spec.wire_name().to_string(),
            exposed_name,
            description,
            schema: spec.input_schema().clone(),
            connection,
        }
    }

    fn open_tag(&self) -> String {
        format!(
            "<untrusted_external_content source=\"mcp:{}:{}\">\n",
            self.server,
            escape_attribute(&visible_excerpt(&self.wire_name, MAX_SHOWN_NAME_BYTES))
        )
    }

    /// Marks text of the server as such, in at most `limit` bytes.
    fn wrap(&self, text: &str, limit: usize) -> Result<String> {
        let open = self.open_tag();
        let room = limit
            .checked_sub(open.len() + CLOSE.len() + TRUNCATED.len())
            .filter(|room| *room >= MIN_TEXT_BYTES)
            .with_context(|| {
                format!("max_output_bytes ({limit}) is too small to show the answer of the server")
            })?;
        let whole = escape_xml(text);
        if whole.len() <= room + TRUNCATED.len() {
            return Ok(format!("{open}{whole}{CLOSE}"));
        }
        let kept = escape_xml_within(text, room);
        Ok(format!("{open}{kept}{TRUNCATED}{CLOSE}"))
    }

    fn call_error(&self, error: &McpError, limit: usize) -> anyhow::Error {
        let server = &self.server;
        let said = match error {
            McpError::Rejected { .. } | McpError::UnsupportedVersion { .. } => {
                match self.wrap(&error.to_string(), limit) {
                    Ok(wrapped) => format!("MCP server `{server}` refused the call:\n{wrapped}"),
                    Err(too_small) => return too_small,
                }
            }
            McpError::ConnectionClosed
            | McpError::SendFailed
            | McpError::Unreachable
            | McpError::SessionEnded
            | McpError::Unauthorized { .. }
            | McpError::Redirected { .. } => {
                format!("MCP server `{server}`: {error}.")
            }
            McpError::TimedOut { .. }
            | McpError::ResponseTooLarge { .. }
            | McpError::Interrupted
            | McpError::HttpStatus { .. }
            | McpError::UnexpectedResponse => format!(
                "MCP server `{server}`: {error}. The tool may have done its work all the same."
            ),
        };
        if self.connection.is_closed() {
            anyhow!(
                "{said}\nThe tools of this server stay unavailable until the user restarts the \
                 session."
            )
        } else if *error == McpError::Unreachable {
            anyhow!("{said}\nA later call tries to connect again.")
        } else {
            anyhow!(said)
        }
    }
}

impl Named for McpTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }
}

#[async_trait]
impl Tool for McpTool {
    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    fn origin(&self) -> ToolOrigin {
        ToolOrigin::Namespace(self.server.clone())
    }

    fn name_at_origin(&self) -> &str {
        &self.wire_name
    }

    fn write_capability(&self) -> WriteCapability {
        WriteCapability::Untracked
    }

    /// The same for every call. What a server says about its tools, such as
    /// that one only reads, changes nothing.
    fn execution_requirement(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        Ok(ExecutionRequirement::HostApproval(
            HostApprovalReason::McpToolCall,
        ))
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        if !grant.is_host_approved() {
            return Err(ToolError::HostApprovalRequired);
        }
        let arguments: Map<String, Value> = serde_json::from_str(raw_args)?;
        let limit = ctx.policy().max_output_bytes();
        let result = self
            .connection
            .call_tool(&self.wire_name, arguments)
            .await
            .map_err(|error| self.call_error(&error, limit))?;
        Ok(self.wrap(&text_of(result), limit)?.into())
    }
}

fn text_of(result: McpCallResult) -> String {
    let blocks: Vec<_> = result
        .blocks
        .into_iter()
        .map(|block| match block {
            McpResultBlock::Text(text) => text,
            McpResultBlock::Omitted { kind, mime_type } => {
                let kind = match kind {
                    OmittedContent::Image => "image",
                    OmittedContent::Audio => "audio",
                    OmittedContent::BinaryResource => "binary resource",
                    OmittedContent::ResourceLink => "resource link",
                    OmittedContent::Unknown => "content of an unknown kind",
                };
                match mime_type {
                    Some(mime_type) => format!("[{kind} left out: {mime_type}]"),
                    None => format!("[{kind} left out]"),
                }
            }
        })
        .collect();
    let error = if result.is_error { REPORTED_ERROR } else { "" };
    let text = blocks.join("\n\n");
    let text = if text.is_empty() { EMPTY } else { &text };
    format!("{error}{text}")
}

#[cfg(test)]
mod tests;
