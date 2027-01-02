//! The text of `/mcp`.

use pluto_engine::mcp::{McpServerState, McpServerStatus, McpToolLoadingDecision};

const MAX_SERVERS: usize = 50;
const MAX_SKIPPED_TOOLS: usize = 10;

/// Names and reasons are in visible characters and bounded by the engine.
pub(crate) fn mcp_report(
    servers: &[McpServerStatus],
    tool_loading: McpToolLoadingDecision,
) -> String {
    if servers.is_empty() {
        return "No MCP servers are configured. Add them to ~/.pluto/config.toml as \
                [mcp.servers.<name>]."
            .to_string();
    }
    let heading = match tool_loading {
        McpToolLoadingDecision::Direct => "MCP servers:",
        McpToolLoadingDecision::OnDemand => "MCP servers (tool definitions are loaded on demand):",
    };
    let mut lines = vec![heading.to_string()];
    for server in servers.iter().take(MAX_SERVERS) {
        lines.push(state_line(server));
        if let Some(reason) = &server.partial {
            lines.push(format!("    not all of its tools are known: {reason}"));
        }
        for failure in server.skipped_tools.iter().take(MAX_SKIPPED_TOOLS) {
            lines.push(format!(
                "    skipped tool `{}`: {}",
                failure.tool(),
                failure.reason()
            ));
        }
        push_rest(
            &mut lines,
            "    ",
            server.skipped_tools.len(),
            MAX_SKIPPED_TOOLS,
        );
    }
    push_rest(&mut lines, "  ", servers.len(), MAX_SERVERS);
    lines.join("\n")
}

fn state_line(server: &McpServerStatus) -> String {
    let transport = match server.transport {
        Some(transport) => format!(" ({transport})"),
        None => String::new(),
    };
    let state = match &server.state {
        McpServerState::Connected { tools } => format!("connected, {}", tool_count(*tools)),
        McpServerState::Closed { tools } => format!(
            "connection closed, {} unavailable until the session is restarted",
            tool_count(*tools)
        ),
        McpServerState::Unreached { tools } => format!(
            "could not be reached at the last attempt, {}; the next call tries again",
            tool_count(*tools)
        ),
        McpServerState::Failed(failure)
            if matches!(
                failure.reason(),
                pluto_engine::mcp::McpServerError::ProjectFile(_)
            ) =>
        {
            return format!("  {failure}");
        }
        McpServerState::Failed(failure) => format!("failed: {}", failure.reason()),
        McpServerState::Disabled => "disabled".to_string(),
        McpServerState::Untrusted => "not approved from .mcp.json".to_string(),
    };
    format!("  {}{transport}: {state}", server.name)
}

fn tool_count(tools: usize) -> String {
    match tools {
        1 => "1 tool".to_string(),
        tools => format!("{tools} tools"),
    }
}

fn push_rest(lines: &mut Vec<String>, indent: &str, count: usize, shown: usize) {
    if count > shown {
        lines.push(format!("{indent}and {} more", count - shown));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::mcp::{
        McpError, McpServerError, McpServerFailure, McpServerSource, McpTransportKind, PartialList,
    };

    fn server(name: &str, state: McpServerState) -> McpServerStatus {
        McpServerStatus {
            name: name.to_string(),
            transport: Some(McpTransportKind::Stdio),
            state,
            skipped_tools: Vec::new(),
            partial: None,
        }
    }

    #[test]
    fn every_state_has_its_own_words() {
        let reason = McpServerError::Handshake(McpError::Unreachable);
        let failure = McpServerFailure::new("web", [McpServerSource::GlobalConfig], reason);
        let servers = [
            server("docs", McpServerState::Connected { tools: 1 }),
            McpServerStatus {
                partial: Some(PartialList::RepeatedCursor),
                ..server("gone", McpServerState::Closed { tools: 2 })
            },
            McpServerStatus {
                transport: None,
                ..server("old", McpServerState::Disabled)
            },
            McpServerStatus {
                transport: Some(McpTransportKind::StreamHttp),
                ..server("web", McpServerState::Failed(failure))
            },
            McpServerStatus {
                transport: Some(McpTransportKind::StreamHttp),
                ..server("zed", McpServerState::Unreached { tools: 2 })
            },
            server("project", McpServerState::Untrusted),
        ];
        assert_eq!(
            mcp_report(&servers, McpToolLoadingDecision::Direct),
            "MCP servers:\n  \
             docs (stdio): connected, 1 tool\n  \
             gone (stdio): connection closed, 2 tools unavailable until the session is restarted\n    \
             not all of its tools are known: the server lists the same page again\n  \
             old: disabled\n  \
             web (http): failed: the session could not be started: the server cannot be reached\n  \
             zed (http): could not be reached at the last attempt, 2 tools; the next call tries \
             again\n  project (stdio): not approved from .mcp.json"
        );
        assert!(
            mcp_report(&[], McpToolLoadingDecision::Direct)
                .starts_with("No MCP servers are configured.")
        );
    }

    #[test]
    fn a_long_list_of_servers_is_counted() {
        let servers = vec![server("a", McpServerState::Disabled); MAX_SERVERS + 3];
        let report = mcp_report(&servers, McpToolLoadingDecision::Direct);
        assert_eq!(report.lines().count(), MAX_SERVERS + 2);
        assert_eq!(report.lines().last(), Some("  and 3 more"));
        let report = mcp_report(&servers[..MAX_SERVERS], McpToolLoadingDecision::Direct);
        assert_eq!(report.lines().last(), Some("  a (stdio): disabled"));
    }

    #[test]
    fn a_project_file_failure_names_the_file_once() {
        let failure = McpServerFailure::new(
            ".mcp.json",
            [McpServerSource::ProjectFile],
            McpServerError::ProjectFile("must have an object at its root"),
        );
        let report = mcp_report(
            &[server(".mcp.json", McpServerState::Failed(failure))],
            McpToolLoadingDecision::Direct,
        );
        assert_eq!(
            report,
            "MCP servers:\n  project .mcp.json must have an object at its root"
        );
        assert_eq!(report.matches(".mcp.json").count(), 1);
        assert!(!report.contains("MCP server `.mcp.json`"));
    }

    #[test]
    fn on_demand_loading_is_said_once() {
        let servers = [server("docs", McpServerState::Disabled)];
        assert_eq!(
            mcp_report(&servers, McpToolLoadingDecision::OnDemand),
            "MCP servers (tool definitions are loaded on demand):\n  docs (stdio): disabled"
        );
    }
}
