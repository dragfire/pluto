//! Project MCP entries, read from the workspace root and checked independently.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use serde_json::Value;

use super::config::McpConfig;
use super::{
    McpConfigError, McpServerConfig, McpServerError, McpServerFailure, McpServerSource,
    merge_sources,
};
use crate::bounded_file::{ReadError, read_prefix};

const PROJECT_FILE: &str = ".mcp.json";
const MAX_PROJECT_FILE_BYTES: usize = 1024 * 1024;

/// The checked entries and isolated failures from one workspace's `.mcp.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpProjectConfig {
    servers: Vec<McpServerConfig>,
    failures: Vec<McpServerFailure>,
}

impl McpProjectConfig {
    /// Reads only `workspace/.mcp.json`. The file and its entries fail closed.
    pub fn read(workspace: &Path, defaults: &McpConfig) -> Self {
        let path = workspace.join(PROJECT_FILE);
        let bytes = match read_prefix(&path, MAX_PROJECT_FILE_BYTES) {
            Ok(bytes) if bytes.len() <= MAX_PROJECT_FILE_BYTES => bytes,
            Ok(_) => return Self::file_failure("is larger than 1 MiB"),
            Err(ReadError::Io(ErrorKind::NotFound)) => return Self::default(),
            Err(ReadError::NotRegularFile) => {
                return Self::file_failure("is not a regular file");
            }
            Err(ReadError::Io(_)) => return Self::file_failure("could not be read"),
        };
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(_) => return Self::file_failure("is not UTF-8"),
        };
        let root: Value = match serde_json::from_str(text) {
            Ok(root) => root,
            Err(_) => return Self::file_failure("is not valid JSON"),
        };
        let Some(root) = root.as_object() else {
            return Self::file_failure("must have an object at its root");
        };
        let Some(servers) = root.get("mcpServers") else {
            return Self::default();
        };
        let Some(servers) = servers.as_object() else {
            return Self::file_failure("must have an object in `mcpServers`");
        };

        let mut checked = Self::default();
        let ordered: BTreeMap<_, _> = servers
            .iter()
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        for (name, server) in ordered {
            let fields = match server.as_object() {
                Some(fields) => fields
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                None => {
                    checked.failures.push(
                        McpServerFailure::new(
                            &name,
                            [McpServerSource::ProjectFile],
                            McpConfigError::NotATable,
                        )
                        .with_transport(project_transport(&server)),
                    );
                    continue;
                }
            };
            match defaults.project_server(&name, &fields) {
                Ok(server) => checked.servers.push(server),
                Err(reason) => checked.failures.push(
                    McpServerFailure::new(&name, [McpServerSource::ProjectFile], reason)
                        .with_transport(project_transport(&server)),
                ),
            }
        }
        checked
    }

    fn file_failure(reason: &'static str) -> Self {
        Self {
            servers: Vec::new(),
            failures: vec![McpServerFailure::new(
                PROJECT_FILE,
                [McpServerSource::ProjectFile],
                super::McpServerError::ProjectFile(reason),
            )],
        }
    }

    pub fn servers(&self) -> &[McpServerConfig] {
        &self.servers
    }

    pub fn failures(&self) -> &[McpServerFailure] {
        &self.failures
    }

    /// Entries a host may ask the user to trust. Disabled entries and names
    /// that conflict with any `config.toml` entry are not candidates.
    pub fn trust_candidates<'a>(
        &'a self,
        config: &McpConfig,
    ) -> impl Iterator<Item = &'a McpServerConfig> + 'a {
        let enabled = config.enabled;
        let (global_servers, global_failures) = config.servers();
        let merged = merge_sources([
            (
                McpServerSource::GlobalConfig,
                (global_servers, global_failures),
            ),
            (
                McpServerSource::ProjectFile,
                (self.servers.clone(), self.failures.clone()),
            ),
        ]);
        let duplicates: std::collections::BTreeSet<_> = merged
            .failures
            .into_iter()
            .filter(|failure| matches!(failure.reason(), McpServerError::DuplicateKey))
            .map(|failure| failure.server().to_string())
            .collect();
        self.servers.iter().filter(move |server| {
            enabled && server.enabled() && !duplicates.contains(server.key().as_str())
        })
    }
}

fn project_transport(server: &Value) -> Option<super::McpTransportKind> {
    let fields = server.as_object()?;
    match fields.get("type").and_then(Value::as_str) {
        Some(name) => name.parse().ok(),
        None if fields.contains_key("command") && !fields.contains_key("url") => {
            Some(super::McpTransportKind::Stdio)
        }
        None if fields.contains_key("url") && !fields.contains_key("command") => {
            Some(super::McpTransportKind::StreamHttp)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
