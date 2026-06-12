use std::fs;

use anyhow::{Context, Result};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool};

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

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: ReadFileArgs = serde_json::from_str(raw_args)?;
        let target = ctx.resolve_sandboxed(&args.absolute_path)?;
        fs::read_to_string(target).context("Failed to read file")
    }
}

#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    absolute_path: String,
    content: String,
}

pub struct WriteFileTool;

impl Named for WriteFileTool {
    fn name(&self) -> &'static str {
        "write_file"
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn description(&self) -> &'static str {
        "Creates or overwrites a file with the exact provided content."
    }

    fn schema(&self) -> serde_json::Value {
        let schema = schemars::schema_for!(WriteFileArgs);
        serde_json::to_value(&schema).unwrap()
    }

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: WriteFileArgs = serde_json::from_str(raw_args)?;
        let target = ctx.resolve_sandboxed(&args.absolute_path)?;

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, args.content)?;
        Ok(format!("Successfully wrote to {}", target.display()))
    }
}

#[derive(Deserialize, JsonSchema)]
struct ListDirArgs {
    absolute_path: String,
}

pub struct ListDirTool;

impl Named for ListDirTool {
    fn name(&self) -> &'static str {
        "list_dir"
    }
}

#[async_trait]
impl Tool for ListDirTool {
    fn description(&self) -> &'static str {
        "Lists the contents of a directory."
    }

    fn schema(&self) -> serde_json::Value {
        let schema = schemars::schema_for!(ListDirArgs);
        serde_json::to_value(&schema).unwrap()
    }

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: ListDirArgs = serde_json::from_str(raw_args)?;
        let target = ctx.resolve_sandboxed(&args.absolute_path)?;

        let mut entries = fs::read_dir(&target)
            .with_context(|| format!("Failed to read directory {}", target.display()))?
            .peekable();

        if entries.peek().is_none() {
            return Ok(format!("Directory '{}' is empty.", target.display()));
        }

        let mut names: Vec<String> = Vec::new();
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let prefix = if file_type.is_dir() {
                "[DIR] "
            } else if file_type.is_symlink() {
                "[LNK] "
            } else {
                "[FILE] "
            };
            names.push(format!("{}{}", prefix, entry.file_name().to_string_lossy()));
        }
        names.sort();
        Ok(names.join("\n"))
    }
}
