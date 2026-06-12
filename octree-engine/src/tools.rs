use std::fs;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::ToolsConfig;
use crate::registry::{Named, Registry};

#[async_trait]
pub trait Tool: Named + Send + Sync {
    fn description(&self) -> &'static str;
    fn schema(&self) -> serde_json::Value;
    async fn execute(&self, raw_args: &str) -> Result<String>;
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
}

#[derive(Deserialize, JsonSchema)]
struct ReadFileArgs {
    absolute_path: String,
}

pub struct ReadFileTool;

impl Named for ReadFileTool {
    fn name(&self) -> &'static str {
        "read_file"
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn description(&self) -> &'static str {
        "Reads the exact contents of a file from the local filesystem."
    }

    fn schema(&self) -> serde_json::Value {
        let schema = schemars::schema_for!(ReadFileArgs);
        serde_json::to_value(&schema).unwrap()
    }

    async fn execute(&self, raw_args: &str) -> Result<String> {
        let args: ReadFileArgs = serde_json::from_str(raw_args)?;
        fs::read_to_string(&args.absolute_path).context("Failed to read file")
    }
}

pub fn build_registry(config: &ToolsConfig) -> ToolRegistry {
    let mut reg: ToolRegistry = Registry::new();
    
    for tool_name in &config.enabled {
        match tool_name.as_str() {
            "read_file" => reg.add(Arc::new(ReadFileTool)),
            _ => tracing::warn!("Unknown tool requested in config: {}", tool_name),
        }
    }
    
    reg
}
