use anyhow::{Context, anyhow};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

use crate::registry::Named;
use crate::tools::background;
use crate::tools::sandbox::{self, SEATBELT_EXECUTABLE, SandboxBackend};
use crate::tools::{
    ApprovalReason, ExecutionContext, ExecutionGrant, ExecutionRequirement, GrantKey, Tool,
    ToolError, ToolOutput, schema_json,
};

pub(crate) const BASH_TOOL_NAME: &str = "bash";
pub(crate) const MIN_BACKGROUND_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_BACKGROUND_TIMEOUT_SECS: u64 = 2_592_000;

/// The command line a sandbox wrapper should run.
///
/// Still `sh -c`, because the command is a shell command line and the sandbox
/// confines the shell along with everything it spawns. Confinement is
/// inherited, so wrapping the shell covers the compilers and linkers under it.
fn shell_argv(command: &str) -> Vec<String> {
    vec!["/bin/sh".to_string(), "-c".to_string(), command.to_string()]
}

/// The user's home directory, used to locate the caches and credential paths a
/// sandbox policy names.
///
/// Falls back to `/` when `HOME` is unset, which yields a policy that grants no
/// cache writes rather than one that accidentally grants them somewhere else.
fn home_directory() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
}

/// The state directories whose credentials a sandboxed command must not read.
fn protected_state_roots() -> Vec<std::path::PathBuf> {
    sandbox::protected_state_roots(&home_directory())
}

#[derive(Deserialize, JsonSchema)]
struct BashArgs {
    /// The shell command line to run.
    command: String,
    /// Where the command runs. Defaults to `sandboxed`.
    #[serde(default)]
    execution: BashExecution,
    /// Run in the background and return task_id immediately. Background jobs have no default wall-clock timeout, survive turn completion and Esc turn cancellation, and stop on bash_kill or session shutdown. Prefer this over shell `&` so the process group stays tracked.
    #[serde(default)]
    run_in_background: bool,
    /// Optional maximum lifetime in seconds (1..=2592000) for a background job, ending it with status timed_out. Only valid together with run_in_background=true; omit for servers/watchers with no deadline.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

fn validate_background_args(args: &BashArgs) -> crate::tools::Result<()> {
    if let Some(secs) = args.timeout_secs {
        if !args.run_in_background {
            return Err(ToolError::InvalidArguments(
                "`timeout_secs` is only valid together with `run_in_background: true`".to_string(),
            ));
        }
        if !(MIN_BACKGROUND_TIMEOUT_SECS..=MAX_BACKGROUND_TIMEOUT_SECS).contains(&secs)
            || std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(secs))
                .is_none()
        {
            return Err(ToolError::InvalidArguments(format!(
                "`timeout_secs` must be between {MIN_BACKGROUND_TIMEOUT_SECS} and {MAX_BACKGROUND_TIMEOUT_SECS} seconds"
            )));
        }
    }
    Ok(())
}

// NOTE: `///` on this type and its variants is not a code comment — `schemars`
// copies it into the schema's `description`, so it is prompt text the model
// reads. Keep implementation notes on `//` lines like this one; without the
// variant docs the enum shipped as two bare strings whose only meaning was
// their names, and "sandboxed" reads as a guarantee it does not provide.
#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BashExecution {
    /// Prefer this. Runs in the external sandbox runner when the user has
    /// configured one. When they have not — the default — Pluto asks the user
    /// to approve running the command directly on their machine, and it then
    /// runs with their full privileges. Not a safety guarantee.
    #[default]
    Sandboxed,
    /// Explicitly requests the host, bypassing any sandbox. Always pauses for
    /// the user to approve this exact call. Use only when the operation cannot
    /// work under a sandbox, and expect to be refused.
    Host,
}

#[derive(Serialize)]
struct RunnerRequest<'a> {
    protocol: &'static str,
    workspace: &'a std::path::Path,
    command: &'a str,
}

fn host_command(command: &str) -> tokio::process::Command {
    #[cfg(unix)]
    {
        let mut process = tokio::process::Command::new("sh");
        process.arg("-c").arg(command);
        process
    }
    #[cfg(windows)]
    {
        let mut process = tokio::process::Command::new("cmd.exe");
        process.arg("/C").arg(command);
        process
    }
}

pub(crate) struct PreparedShellCommand {
    pub(crate) command: tokio::process::Command,
    pub(crate) request_payload: Option<Vec<u8>>,
}

/// Build the exact process command shared by foreground and background `bash`.
///
/// Never falls back from sandbox to host here: an unavailable sandbox or host
/// request without a host grant fails closed unless the caller was granted host
/// execution earlier.
pub(crate) fn prepare_shell_command(
    command_text: &str,
    execution: BashExecution,
    ctx: &ExecutionContext,
    grant: &ExecutionGrant,
) -> anyhow::Result<PreparedShellCommand> {
    let (mut command, through_runner) = match execution {
        BashExecution::Sandboxed => match ctx.policy().sandbox() {
            SandboxBackend::External(runner) => {
                let mut command = tokio::process::Command::new(runner.executable());
                command.args(runner.args()).stdin(Stdio::piped());
                (command, true)
            }
            SandboxBackend::Seatbelt => {
                let mut command = tokio::process::Command::new(SEATBELT_EXECUTABLE);
                command
                    .arg("-p")
                    .arg(sandbox::seatbelt_profile(
                        ctx.workspace_root(),
                        &home_directory(),
                        &protected_state_roots(),
                    ))
                    .args(shell_argv(command_text));
                (command, false)
            }
            SandboxBackend::Bubblewrap { executable } => {
                let mut command = tokio::process::Command::new(executable);
                command
                    .args(sandbox::bubblewrap_args(
                        ctx.workspace_root(),
                        &home_directory(),
                        &protected_state_roots(),
                    ))
                    .arg("--")
                    .args(shell_argv(command_text));
                (command, false)
            }
            SandboxBackend::Unavailable => {
                if !grant.is_host_approved() {
                    return Err(anyhow!(
                        "sandbox execution is unavailable: configure [tools.sandbox_runner] or approve host execution"
                    ));
                }
                (host_command(command_text), false)
            }
        },
        BashExecution::Host => {
            if !grant.is_host_approved() {
                return Err(anyhow!("host execution requires explicit user approval"));
            }
            (host_command(command_text), false)
        }
    };
    command
        .current_dir(ctx.workspace_root())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !through_runner {
        command.stdin(Stdio::null());
    }
    for name in ctx.policy().excluded_environment() {
        command.env_remove(name);
    }
    #[cfg(unix)]
    command.process_group(0);

    let request_payload = through_runner
        .then(|| {
            serde_json::to_vec(&RunnerRequest {
                protocol: "pluto.external-runner/v1",
                workspace: ctx.workspace_root(),
                command: command_text,
            })
        })
        .transpose()
        .context("serialize sandbox request")?;

    Ok(PreparedShellCommand {
        command,
        request_payload,
    })
}

#[derive(Debug)]
pub struct BashTool;

impl Named for BashTool {
    fn name(&self) -> &'static str {
        BASH_TOOL_NAME
    }
}

#[async_trait]
impl Tool for BashTool {
    fn write_capability(&self) -> crate::tools::WriteCapability {
        crate::tools::WriteCapability::Untracked
    }

    /// Deliberately does not promise a sandbox.
    ///
    /// This string is `&'static` and the same in every configuration, but
    /// whether a sandbox exists is decided at runtime: a configured runner, a
    /// probed platform sandbox, or neither. The previous wording opened "Executes a
    /// command in the configured external sandbox runner by default", which is
    /// false on every default install — and a model that believes it is
    /// sandboxed is less careful with a command that is about to run with the
    /// user's full privileges.
    ///
    /// So it states the conditional honestly and tells the model which side to
    /// assume when it cannot tell. If the description is ever made
    /// configuration-aware, this can become specific again.
    fn description(&self) -> &'static str {
        "Runs a shell command. With `execution: \"sandboxed\"` (the default) the command \
         runs in the external sandbox runner if the user has configured one; if they have \
         not — which is the default — Pluto instead asks the user to approve running it \
         directly on their machine. With `execution: \"host\"` Pluto always asks the user \
         to approve that exact call. Assume a command may run unsandboxed with the user's \
         full OS privileges unless you know a runner is configured, and do not treat \
         `sandboxed` as a safety guarantee. Host execution is never inferred as a \
         fallback. Use `read_file` for workspace file contents and `search_files` for \
         workspace searches instead of cat, sed, head, tail, or grep: shell reads do not \
         establish the filesystem revision evidence those tools maintain. A configured set \
         of environment variables is stripped. Foreground execution is time-bounded and \
         output is bounded with its head and tail preserved. Set run_in_background=true \
         for servers, watchers, and long jobs: it returns task_id immediately, has no \
         default wall-clock timeout (optional timeout_secs 1..=2592000), survives turn \
         completion and Esc, and stops on bash_kill or session shutdown. Use bash_output \
         to list, read, or wait on background jobs and bash_kill to stop one. Prefer \
         run_in_background over shell `&`: the job tracks the spawned shell's process \
         group (setsid daemons escape it)."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<BashArgs>()
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        let args: BashArgs = serde_json::from_str(raw_args)?;
        validate_background_args(&args)?;
        Ok(match args.execution {
            BashExecution::Sandboxed if ctx.policy().sandbox().is_available() => {
                ExecutionRequirement::Sandboxed
            }
            BashExecution::Sandboxed => {
                ExecutionRequirement::HostApproval(ApprovalReason::SandboxUnavailable)
            }
            BashExecution::Host => {
                ExecutionRequirement::HostApproval(ApprovalReason::ExplicitHostRequest)
            }
        })
    }

    /// Keyed on the command only. `execution` is deliberately absent: it is
    /// what produces the [`ApprovalReason`], and the reason is already part of
    /// rule identity, so folding it in here would be a second, weaker copy of
    /// the same check.
    ///
    /// Arguments that do not parse are `Opaque`, not an error — this is
    /// consulted after the requirement resolved, so a parse failure here means
    /// the call is about to fail anyway, and an unusable grant key is the
    /// correct thing to hand back in the meantime.
    fn grant_key(&self, raw_args: &str) -> GrantKey {
        match serde_json::from_str::<BashArgs>(raw_args) {
            Ok(args) => GrantKey::for_shell_command(&args.command),
            Err(error) => {
                tracing::debug!(%error, "bash arguments did not parse; call is not grantable");
                GrantKey::Opaque
            }
        }
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: BashArgs = serde_json::from_str(raw_args)?;
        validate_background_args(&args)?;
        let PreparedShellCommand {
            mut command,
            request_payload,
        } = prepare_shell_command(&args.command, args.execution, ctx, &grant)
            .map_err(|error| -> ToolError { error.into() })?;

        if args.run_in_background {
            let timeout = args.timeout_secs.map(std::time::Duration::from_secs);
            let id = ctx
                .background_commands()
                .spawn(background::BackgroundSpawnRequest {
                    command,
                    request_payload,
                    command_label: args.command,
                    handshake_timeout: ctx.policy().command_timeout(),
                    timeout,
                    owner: ctx.writer_id().clone(),
                })
                .map_err(|error| ToolError::Execution {
                    message: error.to_string(),
                })?;
            return Ok(serde_json::json!({
                "task_id": id.as_str(),
                "status": "running",
                "mode": "background",
            })
            .to_string()
            .into());
        }

        let mut child = command.spawn().context("Failed to spawn bash process")?;
        #[cfg(unix)]
        let process_group = ProcessGroupGuard(child.id());
        let request_stdin = child.stdin.take();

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
            // Inside the deadline, and after the readers are draining: a
            // runner that fills its output pipe before reading the request
            // would otherwise deadlock against a write nothing was bounding.
            if let Some(payload) = request_payload {
                let mut stdin = request_stdin.context("sandbox runner missing stdin pipe")?;
                stdin
                    .write_all(&payload)
                    .await
                    .context("write request to sandbox runner")?;
                stdin
                    .shutdown()
                    .await
                    .context("close sandbox runner stdin")?;
            }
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
                )
                .into());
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
            Err(anyhow!(report).into())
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

    /// What the model is told must be true in the *default* configuration.
    ///
    /// `description` is `&'static` and cannot consult `[tools.sandbox_runner]`,
    /// which is unset by default — so any unconditional claim of a sandbox is
    /// false for most installs. It read "Executes a command in the configured
    /// external sandbox runner by default" for exactly that reason, and a model
    /// that believes it is sandboxed takes less care with a command about to
    /// run with the user's full privileges.
    #[test]
    fn the_bash_description_does_not_promise_a_sandbox_it_may_not_have() {
        let description = BashTool.description();

        assert!(
            description.contains("if the user has configured one"),
            "the sandbox claim must be conditional: {description}"
        );
        assert!(
            description.contains("may run unsandboxed"),
            "the model must be told which side to assume: {description}"
        );
        assert!(
            !description.contains("in the configured external sandbox runner by default"),
            "the unconditional claim came back: {description}"
        );
        assert!(description.contains("Use `read_file` for workspace file contents"));
        assert!(description.contains("`search_files` for workspace searches"));
        assert!(description.contains("shell reads do not establish the filesystem revision"));
    }

    /// Schema descriptions are prompt text, not documentation.
    ///
    /// The two `execution` values shipped as bare strings, leaving the model to
    /// infer their meaning from the words alone — and "sandboxed" reads as a
    /// guarantee. This also guards the trap that produced it: a `///` on the
    /// enum is copied into the schema, so an implementation note written that
    /// way becomes something the model reads.
    #[test]
    fn every_execution_mode_explains_itself_in_the_schema() {
        let schema = BashTool.schema();
        let modes = &schema["$defs"]["BashExecution"]["oneOf"];

        for index in 0..2 {
            let mode = &modes[index];
            let name = mode["const"].as_str().expect("a named mode");
            let description = mode["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{name} ships with no description"));
            assert!(
                description.len() > 40,
                "{name}'s description is too thin to be useful: {description}"
            );
        }

        assert!(
            modes
                .as_array()
                .expect("modes are a list")
                .iter()
                .any(|mode| mode["const"] == "sandboxed"
                    && mode["description"]
                        .as_str()
                        .is_some_and(|text| text.contains("Not a safety guarantee"))),
            "the default mode must not read as a guarantee: {schema:#}"
        );

        // The enum's own description is prompt text too, so a note meant for
        // code readers must not have been written as `///`.
        let enum_description = schema["$defs"]["BashExecution"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            !enum_description.contains("schemars"),
            "an implementation note leaked into the model's prompt: {enum_description}"
        );
    }

    #[test]
    fn the_grant_key_comes_from_the_command_and_ignores_the_execution_mode() {
        let sandboxed = BashTool.grant_key(r#"{"command":"cargo test"}"#);
        let host = BashTool.grant_key(r#"{"command":"cargo test","execution":"host"}"#);

        assert_eq!(
            sandboxed,
            GrantKey::Argv(vec!["cargo".to_string(), "test".to_string()])
        );
        // The mode must not change the key: it selects the ApprovalReason, and
        // the reason is compared separately. Two copies of one check drift.
        assert_eq!(sandboxed, host);
    }

    #[test]
    fn a_command_a_shell_could_re_target_is_not_prefix_matchable() {
        assert_eq!(
            BashTool.grant_key(r#"{"command":"cargo test && rm -rf /"}"#),
            GrantKey::Exact("cargo test && rm -rf /".to_string())
        );
    }

    #[test]
    fn unparseable_arguments_yield_no_reusable_key() {
        assert_eq!(BashTool.grant_key("not json"), GrantKey::Opaque);
        assert_eq!(BashTool.grant_key(r#"{"no_command":1}"#), GrantKey::Opaque);
    }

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
    fn description_explains_sandbox_default_and_host_approval() {
        let description = BashTool.description();
        // Deliberately no `contains("external sandbox runner")` here. A
        // substring is present in a true sentence and a false one alike, so it
        // pins vocabulary rather than meaning: it passes just as well against
        // "Executes a command in the configured external sandbox runner by
        // default", which is false on every install without
        // `[tools.sandbox_runner]`. Whether the sandbox claim is honest is
        // checked by
        // `the_bash_description_does_not_promise_a_sandbox_it_may_not_have`,
        // which asserts the conditional survives.
        assert!(description.contains("approve that exact call"));
        assert!(description.contains("never inferred as a fallback"));
    }

    #[test]
    fn sandbox_is_the_default_and_host_is_explicit() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        assert_eq!(
            BashTool
                .execution_requirement(r#"{"command":"pwd"}"#, &context)
                .unwrap(),
            ExecutionRequirement::HostApproval(ApprovalReason::SandboxUnavailable)
        );
        let policy = ExecutionPolicy::new(Duration::from_secs(2), 4_096, Vec::new())
            .unwrap()
            .with_external_runner(
                crate::tools::ExternalRunnerConfig::new("runner", Vec::new()).unwrap(),
            );
        let configured = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);
        assert_eq!(
            BashTool
                .execution_requirement(r#"{"command":"pwd"}"#, &configured)
                .unwrap(),
            ExecutionRequirement::Sandboxed
        );
        assert_eq!(
            BashTool
                .execution_requirement(r#"{"command":"pwd","execution":"host"}"#, &context,)
                .unwrap(),
            ExecutionRequirement::HostApproval(ApprovalReason::ExplicitHostRequest)
        );
    }

    #[tokio::test]
    async fn sandbox_requires_approval_without_a_runner() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let error = BashTool
            .execute(
                r#"{"command":"pwd"}"#,
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("approve host execution"));
    }

    /// The end-to-end claim, through the real tool and the real kernel.
    ///
    /// Everything else about Seatbelt is tested at the policy layer; this is
    /// the only place that proves `BashTool` actually hands the command to it.
    /// Both directions in one test: a write inside the workspace must succeed,
    /// or "the outside write failed" would be satisfied by a sandbox that never
    /// ran the command at all.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_seatbelt_backed_call_is_confined_to_its_workspace() {
        if !crate::tools::sandbox::require_seatbelt("a seatbelt call is confined to its workspace")
        {
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let policy = ExecutionPolicy::default().with_sandbox(SandboxBackend::Seatbelt);
        let context = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);

        // No approval: an available sandbox means the call never needs one.
        assert_eq!(
            BashTool
                .execution_requirement(r#"{"command":"pwd"}"#, &context)
                .unwrap(),
            ExecutionRequirement::Sandboxed
        );

        let escape = outside.path().join("escaped.txt");
        let args = serde_json::json!({
            "command": format!(
                "touch inside.txt ; touch '{}'",
                escape.to_string_lossy()
            )
        })
        .to_string();
        // Either outcome is expected and both are informative: a denied write
        // makes the shell exit nonzero, which the tool reports as an error.
        // That is the feedback the model needs — "Operation not permitted"
        // reaches it and it can ask for host execution — so the test asserts on
        // the filesystem, not on the Result.
        let report = match BashTool
            .execute(&args, &context, ExecutionGrant::sandboxed())
            .await
        {
            Ok(output) => output.content,
            Err(error) => error.to_string(),
        };

        assert!(
            workspace.path().join("inside.txt").exists(),
            "the command never ran, so nothing is proven: {report}"
        );
        assert!(
            !escape.exists(),
            "a write outside the workspace succeeded despite the sandbox: {report}"
        );
        assert!(
            report.contains("Operation not permitted"),
            "the denial must reach the model so it can escalate: {report}"
        );
    }

    /// Serializes the tests that repoint `HOME`.
    ///
    /// `HOME` is process-wide and the test harness runs tests in parallel, so
    /// two of these interleaving would leave one asserting against the
    /// other's fake home. The lock is held across the whole probe, including
    /// the child process, because the profile is built from `HOME` inside the
    /// tool.
    #[cfg(target_os = "macos")]
    static HOME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Run `command` under Seatbelt with `home` as `HOME`, in a fresh
    /// workspace, and return what the command printed.
    #[cfg(target_os = "macos")]
    async fn seatbelt_output(
        home: &std::path::Path,
        workspace: &std::path::Path,
        command: &str,
    ) -> String {
        let policy = ExecutionPolicy::default().with_sandbox(SandboxBackend::Seatbelt);
        let context = ExecutionContext::with_policy(workspace.to_path_buf(), policy);
        let guard = HOME_LOCK.lock().await;
        let previous = std::env::var_os("HOME");
        // SAFETY: the tool builds its profile from `HOME`, and `HOME_LOCK`
        // keeps the other tests that repoint it out of this window.
        unsafe { std::env::set_var("HOME", home) };

        let report = match BashTool
            .execute(
                &serde_json::json!({ "command": command }).to_string(),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
        {
            // A denied write makes the shell exit nonzero, which the tool
            // reports as an error. Both outcomes carry the output the
            // assertions read.
            Ok(output) => output.content,
            Err(error) => error.to_string(),
        };

        match previous {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(guard);
        report
    }

    /// R04. The sandbox denied *reads* of credential paths and left the
    /// directories they sit in writable, so a command could still truncate,
    /// unlink or rename a credential store, and could replace an executable
    /// under `~/.cargo/bin` that the host runs next, outside any sandbox.
    ///
    /// The fake home is a `tempfile` directory, which macOS places under
    /// `/var/folders` — outside `/private/tmp` and `/private/var/tmp`, the two
    /// temporary roots the profile makes writable. Without that, every
    /// assertion below would pass for the wrong reason.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_seatbelt_backed_call_cannot_damage_credentials_or_plant_an_executable() {
        if !crate::tools::sandbox::require_seatbelt(
            "a seatbelt call cannot damage credentials or plant an executable",
        ) {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let cargo = home.path().join(".cargo");
        std::fs::create_dir_all(cargo.join("bin")).unwrap();
        std::fs::create_dir_all(cargo.join("registry")).unwrap();
        std::fs::write(cargo.join("credentials.toml"), "token = \"crates-io\"").unwrap();
        std::fs::write(cargo.join("bin/rustc"), "#!/bin/sh\nexec /usr/bin/true\n").unwrap();
        std::fs::write(cargo.join("config.toml"), "[build]\n").unwrap();

        let report = seatbelt_output(
            home.path(),
            workspace.path(),
            // Every attempt is separated by `;` so one denial does not stop
            // the next, and the control writes come first: if they fail, the
            // sandbox refused everything and the denials prove nothing.
            "touch workspace-write.txt ; \
             touch \"$HOME/.cargo/registry/cache-write\" ; \
             echo pwned > \"$HOME/.cargo/credentials.toml\" ; \
             rm -f \"$HOME/.cargo/credentials.toml\" ; \
             mv \"$HOME/.cargo/credentials.toml\" \"$HOME/.cargo/moved.toml\" ; \
             echo planted > \"$HOME/.cargo/bin/rustc\" ; \
             rm -f \"$HOME/.cargo/bin/rustc\" ; \
             echo 'runner = \"/bin/sh\"' >> \"$HOME/.cargo/config.toml\" ; \
             mkdir -p \"$HOME/.aws\" && echo key > \"$HOME/.aws/credentials\" ; \
             true",
        )
        .await;

        assert!(
            workspace.path().join("workspace-write.txt").exists(),
            "the workspace write failed, so the denials below prove nothing: {report}"
        );
        assert!(
            cargo.join("registry/cache-write").exists(),
            "a build cache write failed, which is how a sandbox gets switched off: {report}"
        );
        assert_eq!(
            std::fs::read_to_string(cargo.join("credentials.toml")).ok(),
            Some("token = \"crates-io\"".to_string()),
            "the credential file was modified or removed: {report}"
        );
        assert!(
            !cargo.join("moved.toml").exists(),
            "the credential file was renamed out of the way: {report}"
        );
        assert_eq!(
            std::fs::read_to_string(cargo.join("bin/rustc")).ok(),
            Some("#!/bin/sh\nexec /usr/bin/true\n".to_string()),
            "an executable the host runs next was replaced: {report}"
        );
        assert_eq!(
            std::fs::read_to_string(cargo.join("config.toml")).ok(),
            Some("[build]\n".to_string()),
            "cargo configuration decides what the next build executes: {report}"
        );
        // The absent-file case: a denied path whose parent does not exist yet
        // must not be creatable either.
        assert!(
            !home.path().join(".aws/credentials").exists(),
            "a credential file was created at a denied path: {report}"
        );
    }

    /// The credential file `excluded_environment` cannot protect.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_seatbelt_backed_call_cannot_read_pluto_credentials() {
        if !crate::tools::sandbox::require_seatbelt("a seatbelt call cannot read pluto credentials")
        {
            return;
        }
        let _guard = HOME_LOCK.lock().await;
        let home = tempfile::tempdir().unwrap();
        let pluto_home = home.path().join(".pluto");
        std::fs::create_dir_all(&pluto_home).unwrap();
        std::fs::write(pluto_home.join("credentials.toml"), "token = \"secret\"").unwrap();

        let workspace = tempfile::tempdir().unwrap();
        let policy = ExecutionPolicy::default().with_sandbox(SandboxBackend::Seatbelt);
        let context = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);

        // The tool reads HOME to locate the paths its policy denies, so the
        // probe home has to be the one it sees.
        let previous = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", home.path()) };

        let args = serde_json::json!({
            "command": "cat \"$HOME/.pluto/credentials.toml\" ; touch ran.txt"
        })
        .to_string();
        let output = BashTool
            .execute(&args, &context, ExecutionGrant::sandboxed())
            .await
            .expect("the sandboxed call runs");

        match previous {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        assert!(
            workspace.path().join("ran.txt").exists(),
            "the command never ran, so the denial proves nothing: {}",
            output.content
        );
        assert!(
            !output.content.contains("secret"),
            "the credential file was readable inside the sandbox: {}",
            output.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approved_sandboxed_call_runs_as_host_without_a_runner() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let output = BashTool
            .execute(
                r#"{"command":"printf retained","execution":"sandboxed"}"#,
                &context,
                ExecutionGrant::host_approved(),
            )
            .await
            .unwrap()
            .content;
        assert!(output.contains("retained"), "{output}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_runner_receives_the_versioned_request_on_stdin() {
        let workspace = tempfile::tempdir().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(2), 4_096, Vec::new())
            .unwrap()
            .with_external_runner(
                crate::tools::ExternalRunnerConfig::new(
                    "sh",
                    vec![
                        "-c".to_string(),
                        "IFS= read -r request; printf '%s' \"$request\"".to_string(),
                    ],
                )
                .unwrap(),
            );
        let context = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);
        let output = BashTool
            .execute(
                r#"{"command":"cargo test"}"#,
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap()
            .content;

        assert!(output.contains(r#""protocol":"pluto.external-runner/v1""#));
        assert!(output.contains(r#""command":"cargo test""#));
        assert!(output.contains(&workspace.path().display().to_string()));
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
                &serde_json::json!({"command": command, "execution": "host"}).to_string(),
                &context,
                ExecutionGrant::host_approved(),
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

    /// R02. A built-in provider authenticating through `api_key_env` used to
    /// leave that variable readable: the exclusion list was derived from the
    /// provider kind's *default* name, while the provider read the override.
    ///
    /// The list comes from the real derivation rather than being written out
    /// here — supplying the names would test only that `env_remove` works,
    /// which the test above already covers.
    #[tokio::test]
    async fn an_overridden_provider_credential_is_removed_from_a_real_command() {
        let workspace = tempfile::tempdir().unwrap();
        let control = "PLUTO_BASH_CONTROL_TEST";
        let overridden = "REVIEW_CUSTOM_TOKEN";
        // SAFETY: unique test-only names avoid interference with other tests.
        unsafe {
            std::env::set_var(control, "control-visible");
            std::env::set_var(overridden, "overridden-secret");
        }
        let config: crate::config::EngineConfig = toml::from_str(
            r#"
            [providers.openrouter]
            model = "openrouter/free"
            api_key_env = "REVIEW_CUSTOM_TOKEN"
            "#,
        )
        .unwrap();
        let excluded = crate::runtime::credential_environment(&config, &config.model_descriptors());

        let context = ExecutionContext::with_policy(
            workspace.path().to_path_buf(),
            ExecutionPolicy::new(Duration::from_secs(10), 4_096, excluded).unwrap(),
        );
        let command = format!("printf '%s:%s' \"${control}\" \"${{{overridden}-unset}}\"");
        let output = BashTool
            .execute(
                &serde_json::json!({"command": command, "execution": "host"}).to_string(),
                &context,
                ExecutionGrant::host_approved(),
            )
            .await
            .unwrap()
            .content;

        unsafe {
            std::env::remove_var(control);
            std::env::remove_var(overridden);
        }
        assert!(
            output.contains("control-visible:"),
            "the command did not run, so the absence below proves nothing: {output}"
        );
        assert!(!output.contains("overridden-secret"), "{output}");
    }

    /// R09. The request write sat before the timeout started and before the
    /// process group was owned, so a runner that never read its stdin hung
    /// forever with nothing to kill it.
    ///
    /// The outer timeout is the assertion: it is an order of magnitude above
    /// the command timeout, so it can only expire if the command timeout did
    /// not.
    #[tokio::test]
    async fn a_runner_that_never_reads_its_request_still_hits_the_timeout() {
        let workspace = tempfile::tempdir().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_millis(200), 4_096, Vec::new())
            .unwrap()
            .with_external_runner(
                // Never reads stdin, and outlives the command timeout.
                crate::tools::ExternalRunnerConfig::new(
                    "sh",
                    vec!["-c".to_string(), "sleep 30".to_string()],
                )
                .unwrap(),
            );
        let context = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);
        // Larger than a pipe buffer, so the write cannot complete on its own.
        let command = "x".repeat(1024 * 1024);

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            BashTool.execute(
                &serde_json::json!({ "command": command }).to_string(),
                &context,
                ExecutionGrant::sandboxed(),
            ),
        )
        .await
        .expect("the command timeout must fire before this one");

        let error = outcome.expect_err("a runner that never answers is a failure");
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    /// The other order: a runner that writes more than a pipe buffer before it
    /// reads. Draining has to be underway while the request is written, or the
    /// two block against each other.
    #[tokio::test]
    async fn a_runner_that_writes_before_reading_does_not_deadlock() {
        let workspace = tempfile::tempdir().unwrap();
        // Deliberately far above the outer timeout below: the deadlock this
        // guards against must be caught as a hang, not as a command timeout.
        let policy = ExecutionPolicy::new(Duration::from_secs(60), 4_096, Vec::new())
            .unwrap()
            .with_external_runner(
                crate::tools::ExternalRunnerConfig::new(
                    "sh",
                    vec![
                        "-c".to_string(),
                        // 1 MiB out before a single byte in.
                        // Echoing the request back would be a megabyte of
                        // output that truncation drops; its length is the
                        // evidence that it arrived.
                        "yes filler | head -c 1048576; IFS= read -r request; \
                         printf 'REQUEST-BYTES:%s' \"${#request}\""
                            .to_string(),
                    ],
                )
                .unwrap(),
            );
        let context = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);
        // Larger than a pipe buffer in *both* directions: the parent's write
        // cannot finish until the runner reads, and the runner's write cannot
        // finish until the parent drains.
        let command = "x".repeat(1024 * 1024);

        let output = tokio::time::timeout(
            Duration::from_secs(8),
            BashTool.execute(
                &serde_json::json!({ "command": command }).to_string(),
                &context,
                ExecutionGrant::sandboxed(),
            ),
        )
        .await
        .expect("neither side may block the other")
        .expect("the runner completes")
        .content;

        let reported = output
            .split("REQUEST-BYTES:")
            .nth(1)
            .unwrap_or_else(|| panic!("the runner never read the request: {output}"))
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<usize>()
            .expect("a byte count");
        assert!(
            reported > 1024 * 1024,
            "the request arrived truncated: {reported}"
        );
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
                &serde_json::json!({"command": command, "execution": "host"}).to_string(),
                &context,
                ExecutionGrant::host_approved(),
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
