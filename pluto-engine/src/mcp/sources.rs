//! Servers from more than one place.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::{McpServerConfig, McpServerError, McpServerFailure};
use crate::tools::NamespaceId;

/// Where a server is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum McpServerSource {
    /// `[mcp.servers]` in the user's `config.toml`.
    GlobalConfig,
    /// `.mcp.json` in the workspace.
    ProjectFile,
    /// Sent by an ACP client for one session.
    AcpSession,
}

impl fmt::Display for McpServerSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::GlobalConfig => "config.toml",
            Self::ProjectFile => ".mcp.json",
            Self::AcpSession => "ACP client",
        })
    }
}

/// The usable servers, and the entries that are not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpServerSet {
    /// In the order of their keys, disabled ones included.
    pub servers: Vec<(McpServerSource, McpServerConfig)>,
    /// In the order of their names.
    pub failures: Vec<McpServerFailure>,
}

/// Puts the servers of all sources together. The order of the sources does not
/// matter.
///
/// A key that more than one source uses is rejected in all of them, because
/// neither source may decide what the other's server is. An entry counts even if
/// it is disabled or cannot be used.
pub fn merge_sources(
    sources: impl IntoIterator<
        Item = (
            McpServerSource,
            (Vec<McpServerConfig>, Vec<McpServerFailure>),
        ),
    >,
) -> McpServerSet {
    let mut merged = McpServerSet::default();
    let mut used_by: BTreeMap<NamespaceId, BTreeSet<McpServerSource>> = BTreeMap::new();
    for (source, (servers, failures)) in sources {
        let failed = failures
            .iter()
            .filter_map(|failure| failure.server().parse().ok());
        for key in servers
            .iter()
            .map(|server| server.key().clone())
            .chain(failed)
        {
            used_by.entry(key).or_default().insert(source);
        }
        merged
            .servers
            .extend(servers.into_iter().map(|server| (source, server)));
        merged.failures.extend(failures);
    }
    used_by.retain(|_, sources| sources.len() > 1);

    merged
        .servers
        .retain(|(_, server)| !used_by.contains_key(server.key()));
    merged
        .servers
        .sort_by(|(_, left), (_, right)| left.key().cmp(right.key()));
    merged
        .failures
        .extend(used_by.into_iter().map(|(key, sources)| {
            McpServerFailure::new(key.as_str(), sources, McpServerError::DuplicateKey)
        }));
    merged.failures.sort_by(|left, right| {
        (left.server(), left.sources()).cmp(&(right.server(), right.sources()))
    });
    merged
}

#[cfg(test)]
mod tests;
