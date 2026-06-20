pub mod bash;
pub mod context;
pub mod fs;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::config::ToolsConfig;
use crate::providers::openai_types::ToolCall;
use crate::registry::{Named, Registry};

pub use context::ExecutionContext;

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

    pub async fn execute_call(&self, call: &ToolCall, ctx: &ExecutionContext) -> String {
        match self.get(&call.name) {
            Some(tool) => match tool.execute(&call.args, ctx).await {
                Ok(output) => output,
                Err(e) => format!("Tool Error: {}", e),
            },
            None => format!("Error: Unknown tool '{}'", call.name),
        }
    }
}

pub fn build_registry(config: &ToolsConfig) -> ToolRegistry {
    let mut reg: ToolRegistry = Registry::new();
    let all_tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(fs::ReadFileTool),
        Arc::new(fs::WriteFileTool),
        Arc::new(bash::BashTool),
        Arc::new(fs::ListDirTool),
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
