//! What a host can tell the user about the servers of a session.

use super::{
    McpRuntime, McpServerFailure, McpServerSession, McpToolFailure, McpTransportKind, PartialList,
};

/// One configured server at the moment it was asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    /// In visible characters. It can break the grammar of a server name if the
    /// entry cannot be used.
    pub name: String,
    /// `None` if the entry does not say.
    pub transport: Option<McpTransportKind>,
    pub state: McpServerState,
    /// Its tools that the agents cannot use.
    pub skipped_tools: Vec<McpToolFailure>,
    /// Set if the server may offer tools that Pluto has not seen.
    pub partial: Option<PartialList>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerState {
    Connected {
        tools: usize,
    },
    /// It was connected, and the connection has ended since. Its tools are
    /// still offered to the model, but every call fails.
    Closed {
        tools: usize,
    },
    /// The last attempt to connect to it failed. Its next call tries again.
    Unreached {
        tools: usize,
    },
    Failed(McpServerFailure),
    Disabled,
    Untrusted,
}

impl McpRuntime {
    /// Every configured server, in the order of its name.
    pub fn status(&self) -> Vec<McpServerStatus> {
        let connected = self.servers.iter().map(McpServerSession::status);
        let failed = self.failures.iter().map(|failure| McpServerStatus {
            name: failure.server().to_string(),
            transport: failure.transport(),
            state: McpServerState::Failed(failure.clone()),
            skipped_tools: Vec::new(),
            partial: None,
        });
        let disabled = self.disabled.iter().map(|server| McpServerStatus {
            name: server.name.clone(),
            transport: server.transport,
            state: McpServerState::Disabled,
            skipped_tools: Vec::new(),
            partial: None,
        });
        let untrusted = self.untrusted.iter().map(|server| McpServerStatus {
            name: server.name.clone(),
            transport: Some(server.transport),
            state: McpServerState::Untrusted,
            skipped_tools: Vec::new(),
            partial: None,
        });
        let mut servers: Vec<_> = connected
            .chain(failed)
            .chain(disabled)
            .chain(untrusted)
            .collect();
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        servers
    }
}

impl McpServerSession {
    fn status(&self) -> McpServerStatus {
        let tools = self.registered;
        McpServerStatus {
            name: self.key.to_string(),
            transport: Some(self.transport),
            state: if self.session.connection.is_closed() {
                McpServerState::Closed { tools }
            } else if self.session.connection.last_connect_failed() {
                McpServerState::Unreached { tools }
            } else {
                McpServerState::Connected { tools }
            },
            skipped_tools: self.session.tools.failures.clone(),
            partial: self.session.tools.partial.clone(),
        }
    }
}
