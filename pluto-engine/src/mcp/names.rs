//! The names under which a model sees the tools of all servers.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use super::{McpToolError, McpToolFailure, McpToolSpec};
use crate::tools::{NAMESPACE_PREFIX, NamespaceId};

/// The longest tool name that model providers accept.
const MAX_EXPOSED_NAME_BYTES: usize = 64;
const DIGEST_CHARS: usize = 8;

/// A tool with the name it gets in the tool registry.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedMcpTool {
    pub server: NamespaceId,
    pub exposed_name: String,
    pub spec: McpToolSpec,
}

/// `mcp__<server>__<tool>`, in which each character of the tool name that
/// providers do not accept becomes `_`. A name that is too long is cut and ends
/// in a digest of the server and the tool.
///
/// Two tools can still get the same name; see [`name_tools`].
pub fn exposed_tool_name(server: &NamespaceId, wire_name: &str) -> String {
    let mut tool: String = wire_name
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect();
    if tool.is_empty() {
        tool.push_str("tool");
    }
    let mut name = format!("{NAMESPACE_PREFIX}{server}__{tool}");
    if name.len() > MAX_EXPOSED_NAME_BYTES {
        let digest = Sha256::digest(format!("{server}\0{wire_name}"));
        let digest = format!("{digest:x}");
        // Every character is ASCII here.
        name.truncate(MAX_EXPOSED_NAME_BYTES - DIGEST_CHARS - 1);
        name.push('-');
        name.push_str(&digest[..DIGEST_CHARS]);
    }
    name
}

/// Names the tools of all servers. The result is the same in whatever order the
/// servers come.
///
/// `is_taken` knows the names in use already, such as those of the built-in
/// tools. They stay as they are. After them a name goes to the first tool by
/// server and wire name, and every other tool that needs it is a failure.
pub fn name_tools(
    servers: impl IntoIterator<Item = (NamespaceId, Vec<McpToolSpec>)>,
    is_taken: impl Fn(&str) -> bool,
) -> (Vec<NamedMcpTool>, Vec<McpToolFailure>) {
    let mut offered: Vec<(NamespaceId, McpToolSpec)> = servers
        .into_iter()
        .flat_map(|(server, tools)| tools.into_iter().map(move |spec| (server.clone(), spec)))
        .collect();
    // Stable, so of two tools with one wire name the first listed comes first.
    offered.sort_by(|(left_server, left), (right_server, right)| {
        (left_server, left.wire_name()).cmp(&(right_server, right.wire_name()))
    });

    let mut assigned = HashSet::new();
    let mut named = Vec::new();
    let mut failures = Vec::new();
    for (server, spec) in offered {
        let exposed_name = exposed_tool_name(&server, spec.wire_name());
        if is_taken(&exposed_name) || !assigned.insert(exposed_name.clone()) {
            failures.push(McpToolFailure::new(
                server,
                spec.wire_name(),
                McpToolError::NameTaken { exposed_name },
            ));
            continue;
        }
        named.push(NamedMcpTool {
            server,
            exposed_name,
            spec,
        });
    }
    (named, failures)
}

#[cfg(test)]
mod tests;
