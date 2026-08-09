use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use std::process::Stdio;

use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool, ToolOutput};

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
        "Executes a shell command via `sh -c` with the same OS-level privileges as the \
         host process, working directory set to the workspace root. This is NOT a \
         sandbox: the command can read, write, and execute anything the host user \
         account can reach, including files outside the workspace and the network. A \
         short substring blacklist rejects a few obviously destructive commands (e.g. \
         sudo, rm -rf /) but this is not a security boundary and is trivially \
         bypassed; do not rely on it for isolation. A configured set of environment \
         variables is stripped from the child's environment. Execution is bounded by \
         a wall-clock timeout, after which the process group is killed. Combined \
         stdout/stderr are truncated (head and tail preserved) once they exceed the \
         configured output limit."
    }

    fn schema(&self) -> serde_json::Value {
        let schema = schemars::schema_for!(BashArgs);
        serde_json::to_value(&schema).unwrap()
    }

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<ToolOutput> {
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

        let mut child = command.spawn().context("Failed to spawn bash process")?;
        #[cfg(unix)]
        let process_group = ProcessGroupGuard(child.id());

        // Streams are piped, so these are always present immediately after spawn.
        let stdout = child
            .stdout
            .take()
            .context("bash child process missing stdout pipe")?;
        let stderr = child
            .stderr
            .take()
            .context("bash child process missing stderr pipe")?;

        // Read stdout/stderr concurrently and bounded, rather than buffering
        // the full streams: a child that emits gigabytes must not be able to
        // exhaust host memory before truncation is applied. Reading them on
        // separate tasks (instead of sequentially) avoids a deadlock where the
        // child blocks writing to a full OS pipe buffer we haven't drained yet.
        let stream_limit = ctx.policy().max_output_bytes() / 2;
        let mut stdout_task = tokio::spawn(collect_bounded(stdout, stream_limit));
        let mut stderr_task = tokio::spawn(collect_bounded(stderr, stream_limit));

        let timeout = ctx.policy().command_timeout();
        let run = async {
            let status = child
                .wait()
                .await
                .context("Failed to wait for bash process")?;
            let stdout_report = (&mut stdout_task)
                .await
                .context("stdout reader task panicked")?
                .context("Failed to read bash stdout")?;
            let stderr_report = (&mut stderr_task)
                .await
                .context("stderr reader task panicked")?
                .context("Failed to read bash stderr")?;
            Ok::<_, anyhow::Error>((status, stdout_report, stderr_report))
        };

        let (status, stdout_report, stderr_report) = match tokio::time::timeout(timeout, run).await
        {
            Ok(result) => result?,
            Err(_) => {
                // The reader tasks hold no more than `stream_limit` bytes each
                // regardless of how long the child has been running; abort them
                // rather than let them keep draining a process we're about to kill.
                stdout_task.abort();
                stderr_task.abort();
                return Err(anyhow!(
                    "Security Error: Process timed out after {} seconds and was killed",
                    timeout.as_secs_f64()
                ));
            }
        };
        #[cfg(unix)]
        process_group.disarm();

        let report = format!(
            "exit_status: {}\nstdout:\n{}\nstderr:\n{}",
            status, stdout_report, stderr_report
        );
        if status.success() {
            Ok(report.into())
        } else {
            Err(anyhow!(report))
        }
    }
}

/// Reads `reader` to completion while holding at most `limit + limit / 2`
/// bytes at any point, regardless of how much the source actually emits.
/// Mirrors the head/tail truncation semantics of the former
/// buffer-then-truncate approach, but bounds memory during the read instead
/// of after it.
async fn collect_bounded<R>(mut reader: R, limit: usize) -> std::io::Result<String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut collector = BoundedCollector::new(limit);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        collector.feed(&chunk[..n]);
    }
    Ok(collector.finish())
}

/// Accumulates the head and tail of a byte stream without ever retaining the
/// middle, so total memory use is bounded by `limit` (head) plus `limit / 2`
/// (tail ring buffer) rather than by the total bytes observed.
struct BoundedCollector {
    limit: usize,
    half: usize,
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    total: usize,
}

impl BoundedCollector {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            half: limit / 2,
            head: Vec::with_capacity(limit.min(64 * 1024)),
            tail: std::collections::VecDeque::new(),
            total: 0,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.total += chunk.len();

        if self.head.len() < self.limit {
            let take = (self.limit - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
        }

        if self.half > 0 {
            for &byte in chunk {
                if self.tail.len() == self.half {
                    self.tail.pop_front();
                }
                self.tail.push_back(byte);
            }
        }
    }

    fn finish(self) -> String {
        if self.total <= self.limit {
            // `head` captured every byte emitted (it only stops growing once
            // it reaches `limit`, and total <= limit), so it's the full output.
            return String::from_utf8_lossy(&self.head).into_owned();
        }
        let head = String::from_utf8_lossy(&self.head[..self.half]);
        let tail_bytes: Vec<u8> = self.tail.into_iter().collect();
        let tail = String::from_utf8_lossy(&tail_bytes);
        format!(
            "{head}\n...[OUTPUT TRUNCATED: {} BYTES OMITTED]...\n{tail}",
            self.total - self.limit
        )
    }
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
    fn bounded_collector_keeps_head_and_tail_when_over_limit() {
        let mut collector = BoundedCollector::new(6);
        collector.feed(b"abcdefghij");
        let output = collector.finish();
        assert!(output.starts_with("abc"));
        assert!(output.ends_with("hij"));
        assert!(output.contains("4 BYTES OMITTED"));
    }

    #[test]
    fn bounded_collector_passes_through_exactly_when_under_limit() {
        let mut collector = BoundedCollector::new(6);
        collector.feed(b"abc");
        let output = collector.finish();
        assert_eq!(output, "abc");
    }

    #[test]
    fn bounded_collector_passes_through_exactly_at_limit_boundary() {
        let mut collector = BoundedCollector::new(6);
        collector.feed(b"abcdef");
        let output = collector.finish();
        assert_eq!(output, "abcdef");
        assert!(!output.contains("OMITTED"));
    }

    #[test]
    fn bounded_collector_handles_fragmented_feeds_across_chunk_boundaries() {
        // Bytes can arrive in arbitrarily small reads; head/tail reconstruction
        // must not depend on chunk boundaries lining up with `limit` or `half`.
        let mut collector = BoundedCollector::new(6);
        for byte in b"abcdefghij" {
            collector.feed(&[*byte]);
        }
        let output = collector.finish();
        assert!(output.starts_with("abc"));
        assert!(output.ends_with("hij"));
        assert!(output.contains("4 BYTES OMITTED"));
    }

    /// Regression test for unbounded-memory buffering: feed far more bytes
    /// than the limit and assert on what the collector actually *held*
    /// (its internal buffers), not merely on the string it returns. Before
    /// the streaming fix, the equivalent code path (`bounded_head_tail`)
    /// only truncated after `wait_with_output()` had already materialized
    /// the entire child output in memory — this test would not have caught
    /// that regression because it never went through the collect path at
    /// all. It exists to pin the invariant that feeding is O(limit) memory
    /// regardless of how many bytes are fed.
    #[test]
    fn bounded_collector_memory_is_bounded_regardless_of_total_fed() {
        let limit = 4_096;
        let mut collector = BoundedCollector::new(limit);
        let chunk = vec![b'x'; 8_192];
        // Feed ~800 MB in 8 KiB chunks; if the collector retained everything
        // it read, this would allocate hundreds of megabytes and this test
        // would be slow/flaky. It should stay fast because it never grows
        // past head (<= limit) + tail (<= limit / 2).
        for _ in 0..100_000 {
            collector.feed(&chunk);
        }
        assert!(collector.head.len() <= limit);
        assert!(collector.tail.len() <= limit / 2);
        assert_eq!(collector.total, 100_000 * chunk.len());

        let output = collector.finish();
        assert!(output.contains("OMITTED"));
    }

    #[tokio::test]
    async fn collect_bounded_streams_reader_without_buffering_everything() {
        // A reader that hands out far more bytes than the limit, generated
        // lazily rather than pre-allocated, so the test itself never holds
        // the full output either.
        struct Endless {
            remaining: usize,
        }
        impl tokio::io::AsyncRead for Endless {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                let this = self.get_mut();
                let n = buf.remaining().min(this.remaining).min(8_192);
                for _ in 0..n {
                    buf.put_slice(b"y");
                }
                this.remaining -= n;
                std::task::Poll::Ready(Ok(()))
            }
        }

        let total = 50 * 1024 * 1024; // 50 MiB, far above the limit below
        let limit = 1_024;
        let output = collect_bounded(Endless { remaining: total }, limit)
            .await
            .unwrap();
        assert!(output.contains("OMITTED"));
        assert!(output.starts_with('y'));
        assert!(output.trim_end().ends_with('y'));
    }

    #[test]
    fn description_does_not_claim_sandboxing() {
        // Regression test: the description is read by the model deciding what
        // authority it has. It must not assert isolation the tool does not
        // provide.
        let description = BashTool.description();
        assert!(
            !description.to_lowercase().contains("sandboxed"),
            "description falsely claims sandboxing: {description}"
        );
        assert!(
            description.contains("NOT a sandbox"),
            "description must explicitly disclaim sandboxing: {description}"
        );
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
            .unwrap()
            .content;
        assert!(output.contains("visible:"));
        assert!(!output.contains("secret"));
        unsafe {
            std::env::remove_var(visible_name);
            std::env::remove_var(secret_name);
        }
    }

    /// End-to-end regression test: a real child process emitting far more
    /// stdout than the configured limit must still complete promptly with a
    /// truncated report, rather than the tool buffering the whole stream via
    /// `wait_with_output()` before truncating.
    #[tokio::test]
    async fn execute_truncates_large_stdout_from_real_child_process() {
        let workspace = tempfile::tempdir().unwrap();
        let max_output_bytes = 4_096;
        let context = ExecutionContext::with_policy(
            workspace.path().to_path_buf(),
            ExecutionPolicy::new(Duration::from_secs(10), max_output_bytes, vec![]).unwrap(),
        );
        // 20 MiB of 'a's on stdout: large enough that unbounded buffering
        // would be visibly wasteful, small enough to keep the test fast.
        let command = "yes a | head -c 20000000 | tr -d '\\n'";
        let output = BashTool
            .execute(
                &serde_json::json!({"command": command}).to_string(),
                &context,
            )
            .await
            .unwrap()
            .content;
        assert!(output.contains("OMITTED"));
        // Report overhead (labels, truncation marker) stays small and
        // roughly proportional to max_output_bytes, not to the 20 MB emitted.
        assert!(output.len() < max_output_bytes * 2);
    }
}
