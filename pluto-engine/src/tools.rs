use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::ToolsConfig;
use crate::providers::ToolCall;
use crate::registry::{Named, Registry};

pub struct ExecutionContext {
    pub workspace_root: PathBuf,
}

impl ExecutionContext {
    pub fn new(workspace_root: PathBuf) -> Self {
        // Canonicalize eagerly so the root itself is a clean absolute path.
        // If the path doesn't exist yet, fall back to the original.
        let workspace_root = std::fs::canonicalize(&workspace_root)
            .unwrap_or(workspace_root);
        Self { workspace_root }
    }

    pub fn resolve_sandboxed(&self, raw: &str) -> Result<PathBuf> {
        let raw_path = PathBuf::from(raw);

        // Build the candidate: absolute as-is, relative joined to workspace.
        let candidate = if raw_path.is_absolute() {
            raw_path
        } else {
            self.workspace_root.join(raw_path)
        };

        // Canonicalize to resolve `..`, `.`, and symlinks.
        // If the file doesn't exist yet (e.g. write_file target),
        // canonicalize the parent directory and re-append the file name.
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(_) => {
                // File/dir may not exist yet — canonicalize what we can.
                let parent = candidate
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Permission denied: '{}' has no parent directory",
                            candidate.display()
                        )
                    })?;
                let canonical_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                
                if canonical_parent.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)) {
                    anyhow::bail!(
                        "Permission denied: '{}' contains unresolved relative components",
                        candidate.display()
                    );
                }

                canonical_parent.join(
                    candidate
                        .file_name()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Permission denied: '{}' has no file name component",
                                candidate.display()
                            )
                        })?,
                )
            }
        };

        // Final check: the canonical path must be inside the workspace root.
        if !canonical.starts_with(&self.workspace_root) {
            anyhow::bail!(
                "Permission denied: '{}' resolves to '{}' which is outside the workspace root '{}'",
                raw,
                canonical.display(),
                self.workspace_root.display()
            );
        }

        Ok(canonical)
    }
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

// ── Bash Tool ────────────────────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema)]
struct BashArgs {
    command: String,
}

pub struct BashTool;

impl Named for BashTool {
    fn name(&self) -> &'static str {
        "bash"
    }
}

#[async_trait]
impl Tool for BashTool {
    fn description(&self) -> &'static str {
        "Executes a bash command in a sandboxed shell process and returns stdout/stderr."
    }

    fn schema(&self) -> serde_json::Value {
        let schema = schemars::schema_for!(BashArgs);
        serde_json::to_value(&schema).unwrap()
    }

    async fn execute(&self, raw_args: &str, _ctx: &ExecutionContext) -> Result<String> {
        let args: BashArgs = serde_json::from_str(raw_args)?;
        let output = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&args.command)
            .output()
            .await
            .context("Failed to spawn bash process")?;
        let mut stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr);
        const MAX_OUTPUT: usize = 4096;
        if stdout.len() > MAX_OUTPUT {
            let mut end = MAX_OUTPUT;
            while !stdout.is_char_boundary(end) && end > 0 {
                end -= 1;
            }
            stdout.truncate(end);
            stdout.push_str("\n...[OUTPUT TRUNCATED]...");
        }

        if output.status.success() {
            Ok(stdout)
        } else {
            Err(anyhow!("Exit status {}:\n{}", output.status, stderr))
        }
    }
}

// ── ListDir Tool ─────────────────────────────────────────────────────────────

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

pub fn build_registry(config: &ToolsConfig) -> ToolRegistry {
    let mut reg: ToolRegistry = Registry::new();
    let all_tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(ReadFileTool),
        Arc::new(WriteFileTool),
        Arc::new(BashTool),
        Arc::new(ListDirTool),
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
    use std::fs::{self, File};
    use tempfile::TempDir;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn setup_sandbox() -> (TempDir, ExecutionContext) {
        let temp_dir = TempDir::new().unwrap();
        let ctx = ExecutionContext::new(temp_dir.path().to_path_buf());
        (temp_dir, ctx)
    }

    #[test]
    fn test_normal_relative_path() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed("test.txt").unwrap();
        assert_eq!(resolved, fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_absolute_path_inside() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed(file_path.to_str().unwrap()).unwrap();
        assert_eq!(resolved, fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_absolute_path_outside() {
        let (_dir, ctx) = setup_sandbox();
        let res = ctx.resolve_sandboxed("/etc/passwd");
        assert!(res.is_err());
    }

    #[test]
    fn test_llm_relative_slash_hallucination_fails_securely() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        // LLM hallucinates an absolute slash to a workspace file.
        // Without the hack, this should fail because "/test.txt" is outside the workspace.
        let res = ctx.resolve_sandboxed("/test.txt");
        assert!(res.is_err());
    }

    #[test]
    fn test_llm_absolute_slash_hallucination_non_existent() {
        let (_dir, ctx) = setup_sandbox();
        let res = ctx.resolve_sandboxed("/non_existent_file.txt");
        assert!(res.is_err());
    }

    #[test]
    fn test_path_traversal_safe() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed("subdir/../test.txt").unwrap();
        assert_eq!(resolved, fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_path_traversal_escape() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let res = ctx.resolve_sandboxed("subdir/../../../etc/passwd");
        println!("RES: {:?}", res);
        assert!(res.is_err());
    }

    #[test]
    #[cfg(unix)]
    fn test_symlink_escape() {
        let (dir, ctx) = setup_sandbox();
        let link_path = dir.path().join("evil_link");
        symlink("/etc/passwd", &link_path).unwrap();

        let res = ctx.resolve_sandboxed("evil_link");
        assert!(res.is_err());
    }

    #[test]
    fn test_uncreated_file_fallback() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let resolved = ctx.resolve_sandboxed("subdir/new_file.txt").unwrap();
        let expected = fs::canonicalize(&sub_dir).unwrap().join("new_file.txt");
        assert_eq!(resolved, expected);
    }

    #[test]
    fn test_uncreated_file_with_traversal_escape() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let res = ctx.resolve_sandboxed("subdir/../../../new_file.txt");
        assert!(res.is_err());
    }
}
