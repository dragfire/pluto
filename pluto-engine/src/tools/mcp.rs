//! The tools of MCP servers, as an agent calls them.
//!
//! A server chooses the names, descriptions, schemas, results, and errors of
//! its tools. None of that decides whether a call needs approval, and none of
//! it reaches the model without saying where it comes from.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::agent::ToolFilter;
use crate::context::ON_DEMAND_INSTRUCTION;
use crate::markup::{escape_attribute, escape_xml, escape_xml_within};
use crate::mcp::{
    McpCallResult, McpConnection, McpError, McpResultBlock, McpRuntime, McpToolError,
    McpToolFailure, McpToolLoading, McpToolLoadingDecision, NamedMcpTool, OmittedContent,
    name_tools,
};
use crate::providers::{ToolCall, ToolCallArgs};
use crate::registry::Named;
use crate::tools::{
    ExecutionContext, ExecutionGrant, ExecutionRequirement, HostApprovalReason, NamespaceId, Tool,
    ToolError, ToolInvocation, ToolOrigin, ToolOutput, ToolRegistry, WriteCapability,
    complete_tool_schema,
};
use crate::visible::visible_excerpt;

const MAX_SHOWN_NAME_BYTES: usize = 128;
/// The least room for text worth returning.
const MIN_TEXT_BYTES: usize = 64;
const CLOSE: &str = "\n</untrusted_external_content>";
const REPORTED_ERROR: &str = "[MCP tool reported error]\n";
const EMPTY: &str = "[the result is empty]";
const TRUNCATED: &str = "\n[truncated to fit output limit]";
/// The share of the window up to which `auto` sends all definitions.
const AUTO_DIRECT_PERCENT: usize = 10;
const FIND_MCP_TOOLS_NAME: &str = "find_mcp_tools";
const CALL_MCP_TOOL_NAME: &str = "call_mcp_tool";
/// How many definitions one search shows.
const MAX_FOUND: usize = 8;
/// Held back from the definitions for the names of other matches.
const OTHER_NAMES_ROOM: usize = 160;

/// Moves the tools of all servers into the registry and decides how the model
/// gets their definitions. What cannot be registered becomes a failure of its
/// server.
///
/// Every request repeats the definitions, or on demand the names, so together
/// they take at most `room` bytes of it.
pub(crate) fn register(
    registry: &mut ToolRegistry,
    mcp: &mut McpRuntime,
    room: usize,
    window_bytes: usize,
) {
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
    let definitions = tools.values().flatten().map(|(_, bytes)| bytes).sum();
    let decision = decide(mcp.tool_loading, definitions, window_bytes);
    let room = match decision {
        McpToolLoadingDecision::Direct => room,
        McpToolLoadingDecision::OnDemand => {
            for (server, tools) in &mut tools {
                for (index, (tool, bytes)) in tools.iter_mut().enumerate() {
                    *bytes = name_bytes(server, tool, index == 0);
                }
            }
            room.saturating_sub(on_demand_overhead())
        }
    };
    let needs = tools
        .iter()
        .map(|(server, tools)| (server.clone(), tools.iter().map(|(_, bytes)| bytes).sum()));
    let mut shares = shares(needs.collect(), room);
    let mut searchable = Vec::new();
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
            let tool = Arc::new(tool);
            searchable.push(Arc::clone(&tool));
            registry.add(tool);
        }
        if let Some(server) = mcp.servers.iter_mut().find(|entry| entry.key == server) {
            server.registered = registered;
        }
    }
    mcp.tool_loading_decision = decision;
    if decision == McpToolLoadingDecision::OnDemand && !searchable.is_empty() {
        searchable.sort_by(|left, right| left.exposed_name.cmp(&right.exposed_name));
        let tools: Arc<[_]> = searchable.into();
        registry.add(Arc::new(FindMcpTools(Arc::clone(&tools))));
        registry.add(Arc::new(CallMcpTool(tools)));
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

fn decide(
    setting: McpToolLoading,
    definition_bytes: usize,
    window_bytes: usize,
) -> McpToolLoadingDecision {
    match setting {
        McpToolLoading::Direct => McpToolLoadingDecision::Direct,
        McpToolLoading::OnDemand => McpToolLoadingDecision::OnDemand,
        McpToolLoading::Auto => {
            if definition_bytes > window_bytes / 100 * AUTO_DIRECT_PERCENT {
                McpToolLoadingDecision::OnDemand
            } else {
                McpToolLoadingDecision::Direct
            }
        }
    }
}

/// What a tool adds to each request: its definition with a comma, and its name
/// in the list of available tools.
fn request_bytes(tool: &dyn Tool) -> usize {
    let definition = complete_tool_schema(tool).to_string().len() + ",".len();
    definition + tool.name().len() + ", ".len()
}

/// What the name of a tool adds to the system message.
fn name_bytes(server: &NamespaceId, tool: &McpTool, is_first: bool) -> usize {
    let before = if is_first {
        format!("\nMCP server `{server}`: ").len()
    } else {
        ", ".len()
    };
    before + tool.exposed_name.len()
}

/// What loading on demand adds to each request besides the names.
fn on_demand_overhead() -> usize {
    let none: Arc<[Arc<McpTool>]> = Arc::new([]);
    request_bytes(&FindMcpTools(Arc::clone(&none)))
        + request_bytes(&CallMcpTool(none))
        + "\n\n".len()
        + ON_DEMAND_INSTRUCTION.len()
}

/// Turns a call of `call_mcp_tool` into the call it stands for, so that the
/// filter, the approval and the history see the real tool. A call that stands
/// for none stays, and fails when it is run.
pub(crate) fn resolve_mcp_call(call: &mut ToolCall, registry: &ToolRegistry, filter: &ToolFilter) {
    if call.name != CALL_MCP_TOOL_NAME || registry.get(CALL_MCP_TOOL_NAME).is_none() {
        return;
    }
    let ToolCallArgs::Object(raw) = &call.args else {
        return;
    };
    let real = real_call(raw, |name| {
        registry.get(name).filter(|tool| {
            matches!(tool.origin(), ToolOrigin::Namespace(_)) && filter.admits(tool.as_ref())
        })
    });
    if let Ok((tool, arguments)) = real {
        call.name = tool.name().to_string();
        call.args = ToolCallArgs::from(Value::Object(arguments).to_string());
    }
}

type RealCall<T> = (Arc<T>, Map<String, Value>);

/// Why a call of `call_mcp_tool` stands for no other.
#[derive(Debug)]
enum NoRealCall<T: ?Sized> {
    Malformed(serde_json::Error),
    UnknownTool,
    Arguments(Arc<T>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallMcpToolArgs {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// `find` gives only the MCP tools that the agent may call.
fn real_call<T: Tool + ?Sized>(
    raw_args: &str,
    find: impl FnOnce(&str) -> Option<Arc<T>>,
) -> std::result::Result<RealCall<T>, NoRealCall<T>> {
    let args: CallMcpToolArgs = serde_json::from_str(raw_args).map_err(NoRealCall::Malformed)?;
    let tool = find(&args.name).ok_or(NoRealCall::UnknownTool)?;
    let Value::Object(arguments) = args.arguments else {
        return Err(NoRealCall::Arguments(tool));
    };
    let schema = tool.schema();
    let mut required = schema["required"].as_array().into_iter().flatten();
    if required.any(|key| key.as_str().is_some_and(|key| !arguments.contains_key(key))) {
        return Err(NoRealCall::Arguments(tool));
    }
    Ok((tool, arguments))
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FindMcpToolsArgs {
    query: String,
}

/// Searches the tools, which are in the order of their names.
#[derive(Debug)]
struct FindMcpTools(Arc<[Arc<McpTool>]>);

impl FindMcpTools {
    fn find(&self, query: &str, limit: usize, offered: &BTreeSet<String>) -> Result<String> {
        let tools = self
            .0
            .iter()
            .filter(|tool| offered.contains(&tool.exposed_name));
        let query = query.trim();
        let wanted = words(query);
        let mut found: Vec<_> = tools
            .clone()
            .map(|tool| {
                let text = format!("{} {}", tool.exposed_name, tool.server_description());
                let matching = wanted.intersection(&words(&text)).count();
                ((tool.exposed_name == query, matching), tool)
            })
            .filter(|(rank, _)| *rank > (false, 0))
            .collect();
        if found.is_empty() {
            let servers: BTreeSet<_> = tools.map(|tool| tool.server.to_string()).collect();
            let servers = servers.into_iter().collect::<Vec<_>>().join(", ");
            return Ok(format!("No MCP tool matches. The servers are: {servers}"));
        }
        found.sort_by_key(|(rank, _)| Reverse(*rank));

        let mut output = String::new();
        let mut shown = 0;
        let mut others = Vec::new();
        for (_, tool) in found {
            if shown < MAX_FOUND {
                let definition = tool.marked_definition();
                if output.len() + definition.len() + "\n".len() + OTHER_NAMES_ROOM <= limit {
                    output.push_str(&definition);
                    output.push('\n');
                    shown += 1;
                    continue;
                }
            }
            others.push(tool.exposed_name.as_str());
        }
        push_other_names(&mut output, &others, limit);
        ensure!(
            output.len() <= limit,
            "max_output_bytes ({limit}) is too small to show the tools found"
        );
        Ok(output)
    }
}

/// Names as many as fit and counts the rest.
fn push_other_names(output: &mut String, names: &[&str], limit: usize) {
    if names.is_empty() {
        return;
    }
    output.push_str("Other matches, without their definitions: ");
    for (index, name) in names.iter().enumerate() {
        let rest = format!("and {} more", names.len() - index);
        if output.len() + name.len() + ", ".len() + rest.len() > limit {
            output.push_str(&rest);
            return;
        }
        if index > 0 {
            output.push_str(", ");
        }
        output.push_str(name);
    }
}

fn words(text: &str) -> BTreeSet<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

impl Named for FindMcpTools {
    fn name(&self) -> &str {
        FIND_MCP_TOOLS_NAME
    }
}

#[async_trait]
impl Tool for FindMcpTools {
    fn description(&self) -> &str {
        "Searches the names and descriptions of the MCP tools you may call, and returns the \
         definitions of the best matches. Query by words or by an exact name."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"],
            "additionalProperties": false,
        })
    }

    fn origin(&self) -> ToolOrigin {
        ToolOrigin::McpToolLoadingHelper
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        self.execute_invocation(raw_args, ctx, grant, &ToolInvocation::default())
            .await
    }

    async fn execute_invocation(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: ExecutionGrant,
        invocation: &ToolInvocation,
    ) -> crate::tools::Result<ToolOutput> {
        let args: FindMcpToolsArgs = serde_json::from_str(raw_args)?;
        let offered = invocation.offered.clone().unwrap_or_default();
        let found = self.find(&args.query, ctx.policy().max_output_bytes(), &offered)?;
        Ok(found.into())
    }
}

/// Runs nothing: [`resolve_mcp_call`] has replaced every call that can run.
#[derive(Debug)]
struct CallMcpTool(Arc<[Arc<McpTool>]>);

impl CallMcpTool {
    fn refusal(&self, raw_args: &str, limit: usize, offered: &BTreeSet<String>) -> ToolError {
        let real = real_call(raw_args, |name| {
            let tool = self.0.iter().find(|tool| tool.exposed_name == name)?;
            offered.contains(name).then(|| Arc::clone(tool))
        });
        match real {
            Err(NoRealCall::Malformed(error)) => error.into(),
            Err(NoRealCall::Arguments(tool)) => match tool.wrap(&tool.definition(), limit) {
                Ok(definition) => ToolError::InvalidArguments(format!(
                    "`arguments` has to be an object with the required fields of the \
                     tool:\n{definition}"
                )),
                Err(too_small) => too_small.into(),
            },
            Err(NoRealCall::UnknownTool) | Ok(_) => {
                anyhow!("there is no such MCP tool, or this agent may not call it").into()
            }
        }
    }
}

impl Named for CallMcpTool {
    fn name(&self) -> &str {
        CALL_MCP_TOOL_NAME
    }
}

#[async_trait]
impl Tool for CallMcpTool {
    fn description(&self) -> &str {
        "Calls an MCP tool by its exact name, with the arguments that its definition asks for."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "arguments": {"type": "object"},
            },
            "required": ["name", "arguments"],
            "additionalProperties": false,
        })
    }

    fn origin(&self) -> ToolOrigin {
        ToolOrigin::McpToolLoadingHelper
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        self.execute_invocation(raw_args, ctx, grant, &ToolInvocation::default())
            .await
    }

    async fn execute_invocation(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: ExecutionGrant,
        invocation: &ToolInvocation,
    ) -> crate::tools::Result<ToolOutput> {
        let offered = invocation.offered.clone().unwrap_or_default();
        Err(self.refusal(raw_args, ctx.policy().max_output_bytes(), &offered))
    }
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

    /// What the server says about the tool, without our line before it.
    fn server_description(&self) -> &str {
        self.description
            .split_once('\n')
            .map_or("", |(_, said)| said)
    }

    fn definition(&self) -> String {
        json!({
            "name": self.exposed_name,
            "description": self.description,
            "schema": self.schema,
        })
        .to_string()
    }

    fn marked_definition(&self) -> String {
        format!(
            "{}{}{CLOSE}",
            self.open_tag(),
            escape_xml(&self.definition())
        )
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
