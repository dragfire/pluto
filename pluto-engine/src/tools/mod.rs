pub mod bash;
pub mod context;
pub mod diff;
pub mod fs;
pub mod search;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use thiserror::Error;

use crate::config::ToolsConfig;
use crate::providers::ToolCall;
use crate::registry::{Named, Registry};

pub use context::{ExecutionContext, ExecutionPolicy};

/// Errors produced by the tool registry during `execute_call`.
///
/// Distinguishes "tool not found" from "tool ran but returned an error" so the
/// FSM can emit `ToolFailed` appropriately (D6).
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error(transparent)]
    Execution(#[from] anyhow::Error),
}

#[async_trait]
pub trait Tool: Named + Send + Sync {
    fn description(&self) -> &'static str;
    fn schema(&self) -> serde_json::Value;
    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String>;
}

pub type ToolRegistry = Registry<dyn Tool>;

impl ToolRegistry {
    pub fn schemas(&self) -> Vec<serde_json::Value> {
        self.items()
            .map(|(_, tool)| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.name(),
                        "description": tool.description(),
                        "parameters": tool.schema(),
                    }
                })
            })
            .collect()
    }

    /// Executes a single tool call, returning the tool's output string on
    /// success or a `ToolError` on failure (unknown tool or tool execution
    /// error). The caller (spawn_tool_task) maps `Err` to `AgentInput::ToolFailed`.
    pub async fn execute_call(
        &self,
        call: &ToolCall,
        ctx: &ExecutionContext,
    ) -> std::result::Result<String, ToolError> {
        match self.get(&call.name) {
            Some(tool) => tool.execute(&call.args, ctx).await.map_err(ToolError::from),
            None => Err(ToolError::UnknownTool(call.name.clone())),
        }
    }
}

pub fn build_registry(config: &ToolsConfig) -> ToolRegistry {
    let mut reg: ToolRegistry = Registry::new();
    let all_tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(fs::ReadFileTool),
        Arc::new(fs::ListDirectoryTool),
        Arc::new(fs::WriteFileTool),
        Arc::new(fs::EditFileTool),
        Arc::new(search::SearchFilesTool),
        Arc::new(bash::BashTool),
    ];

    for tool in all_tools {
        if config.enabled.contains(&tool.name().to_string()) {
            reg.add(tool);
        }
    }

    for configured_name in &config.enabled {
        if !reg.values().any(|t| t.name() == configured_name) {
            tracing::warn!("Unknown tool requested in config: {}", configured_name);
        }
    }

    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_exposes_edit_file_and_has_no_list_dir_compatibility_alias() {
        let registry = build_registry(&ToolsConfig {
            enabled: vec![
                "read_file".into(),
                "write_file".into(),
                "edit_file".into(),
                "bash".into(),
                "list_directory".into(),
                "list_dir".into(),
            ],
            ..ToolsConfig::default()
        });
        let names: Vec<_> = registry
            .schemas()
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_owned())
            .collect();
        assert!(names.iter().any(|name| name == "edit_file"));
        assert!(names.iter().any(|name| name == "list_directory"));
        // The tool the removed `list_dir` was replaced by is spelled in full;
        // the old name stays unknown rather than quietly aliasing to it.
        assert!(!names.iter().any(|name| name == "list_dir"));
    }
}
