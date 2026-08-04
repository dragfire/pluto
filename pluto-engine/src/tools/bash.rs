use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use std::process::Stdio;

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

        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(&args.command)
            .current_dir(&ctx.workspace_root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in ctx.policy().excluded_environment() {
            command.env_remove(name);
        }
        #[cfg(unix)]
        command.process_group(0);

        let child = command.spawn().context("Failed to spawn bash process")?;
        #[cfg(unix)]
        let process_group = ProcessGroupGuard(child.id());
        let timeout = ctx.policy().command_timeout();
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .with_context(|| {
                format!(
                    "Security Error: Process timed out after {} seconds and was killed",
                    timeout.as_secs_f64()
                )
            })?
            .context("Failed to wait for bash process")?;
        #[cfg(unix)]
        process_group.disarm();

        let stream_limit = ctx.policy().max_output_bytes() / 2;
        let stdout = bounded_head_tail(&output.stdout, stream_limit);
        let stderr = bounded_head_tail(&output.stderr, stream_limit);
        let report = format!(
            "exit_status: {}\nstdout:\n{}\nstderr:\n{}",
            output.status, stdout, stderr
        );
        if output.status.success() {
            Ok(report)
        } else {
            Err(anyhow!(report))
        }
    }
}

fn bounded_head_tail(bytes: &[u8], limit: usize) -> String {
    if bytes.len() <= limit {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let half = limit / 2;
    let head = String::from_utf8_lossy(&bytes[..half]);
    let tail = String::from_utf8_lossy(&bytes[bytes.len() - half..]);
    format!(
        "{head}\n...[OUTPUT TRUNCATED: {} BYTES OMITTED]...\n{tail}",
        bytes.len() - limit
    )
}

#[cfg(unix)]
struct ProcessGroupGuard(Option<u32>);

#[cfg(unix)]
impl ProcessGroupGuard {
    fn disarm(mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: negative PID targets only the process group created for
            // this command. Failure means the group has already exited.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ExecutionPolicy;
    use std::time::Duration;

    #[test]
    fn bounded_output_keeps_head_and_tail() {
        let output = bounded_head_tail(b"abcdefghij", 6);
        assert!(output.starts_with("abc"));
        assert!(output.ends_with("hij"));
        assert!(output.contains("4 BYTES OMITTED"));
    }

    #[tokio::test]
    async fn command_inherits_task_environment_except_provider_secret() {
        let workspace = tempfile::tempdir().unwrap();
        let visible_name = "PLUTO_BASH_VISIBLE_TEST";
        let secret_name = "PLUTO_BASH_SECRET_TEST";
        // SAFETY: unique test-only names avoid interference with other tests.
        unsafe {
            std::env::set_var(visible_name, "visible");
            std::env::set_var(secret_name, "secret");
        }
        let context = ExecutionContext::with_policy(
            workspace.path().to_path_buf(),
            ExecutionPolicy::new(Duration::from_secs(2), 4_096, vec![secret_name.to_string()])
                .unwrap(),
        );
        let command = format!("printf '%s:%s' \"${visible_name}\" \"${{{secret_name}-unset}}\"");
        let output = BashTool
            .execute(
                &serde_json::json!({"command": command}).to_string(),
                &context,
            )
            .await
            .unwrap();
        assert!(output.contains("visible:"));
        assert!(!output.contains("secret"));
        unsafe {
            std::env::remove_var(visible_name);
            std::env::remove_var(secret_name);
        }
    }
}
