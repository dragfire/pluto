use anyhow::{anyhow, Context, Result};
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
