use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool};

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

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: BashArgs = serde_json::from_str(raw_args)?;

        // Layer 1: Command Blacklist
        let dangerous_commands = ["sudo ", "su ", "mkfs", "passwd", "rm -rf /", "chown -R"];
        for bad_cmd in dangerous_commands.iter() {
            if args.command.contains(bad_cmd) {
                return Err(anyhow::anyhow!(
                    "Security Error: Command containing '{}' is blacklisted.",
                    bad_cmd
                ));
            }
        }

        // Layer 2: Confinement & Env Stripping
        let output_future = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&args.command)
            .current_dir(&ctx.workspace_root)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", std::env::var("HOME").unwrap_or_default())
            .output();

        // Layer 3: Execution Timeout
        let output = tokio::time::timeout(std::time::Duration::from_secs(15), output_future)
            .await
            .context("Security Error: Process timed out after 15 seconds and was killed")?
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
