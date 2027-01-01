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
    let mut used_by: BTreeMap<NamespaceId, BTreeMap<McpServerSource, usize>> = BTreeMap::new();
    let mut display_names: BTreeMap<NamespaceId, BTreeSet<String>> = BTreeMap::new();
    for (source, (servers, failures)) in sources {
        for server in &servers {
            let key = server.key().clone();
            *used_by
                .entry(key.clone())
                .or_default()
                .entry(source)
                .or_default() += 1;
            display_names
                .entry(key)
                .or_default()
                .insert(server.display_name().to_string());
        }
        for failure in &failures {
            if let Some(key) = failure.key() {
                *used_by
                    .entry(key.clone())
                    .or_default()
                    .entry(source)
                    .or_default() += 1;
                display_names
                    .entry(key.clone())
                    .or_default()
                    .insert(failure.server().to_string());
            }
        }
        merged
            .servers
            .extend(servers.into_iter().map(|server| (source, server)));
        merged.failures.extend(failures);
    }
    used_by.retain(|_, sources| sources.values().sum::<usize>() > 1);
    let conflicts = used_by;

    merged
        .servers
        .retain(|(_, server)| !conflicts.contains_key(server.key()));
    merged
        .servers
        .sort_by(|(_, left), (_, right)| left.key().cmp(right.key()));
    merged
        .failures
        .retain(|failure| !failure.key().is_some_and(|key| conflicts.contains_key(key)));
    merged
        .failures
        .extend(conflicts.into_iter().map(|(key, sources)| {
            let name = display_names
                .get(&key)
                .and_then(|names| names.first())
                .cloned()
                .unwrap_or_else(|| key.to_string());
            McpServerFailure::new_for_key(
                &name,
                key,
                sources.into_keys(),
                McpServerError::DuplicateKey,
            )
        }));
    merged.failures.sort_by(|left, right| {
        (left.server(), left.sources()).cmp(&(right.server(), right.sources()))
    });
    merged
}

#[cfg(test)]
mod tests;
