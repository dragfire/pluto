//! Cost-free end-to-end harness: scripted model turns, real Pluto.
//!
//! Everything below the provider is production code — the HTTP client, the SSE
//! parser, the tool-call assembler, the agent loop, the tool registry, the
//! sandbox. Only the model is replaced, and it is replaced by a *server*, so
//! even the wire format is exercised. That is the difference between this and
//! `crate::mock`, which swaps out the driver and therefore tests none of it.
//!
//! ```no_run
//! let mock = MockLlm::serving(&[
//!     Turn::text("Checking.").calling("bash", "b1", json!({"command": "ls"})),
//!     Turn::text("Done."),
//! ]);
//! let run = Headless::new(&mock).run("look around");
//! assert_eq!(run.tool_status("bash"), Some("ok"));
//! ```
//!
//! Every run is hermetic: its own workspace, its own state directory, and its
//! own `HOME`. The last one matters more than it looks — headless Pluto reads
//! `$HOME/.pluto/config.toml`, so without it these tests would pass or fail
//! based on the developer's personal configuration.

#![allow(dead_code)] // Each test file uses a different slice of the harness.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};

const DEFAULT_TEXT_CHUNK_CHARS: usize = 24;

/// One scripted assistant turn.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Turn {
    content: String,
    text_chunk_chars: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    tool_calls: Vec<ScriptedCall>,
    /// Answer a context-summarization request rather than the conversation.
    summary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    finish: Option<String>,
    /// Serve this response when the latest user message contains this text.
    #[serde(skip_serializing_if = "Option::is_none")]
    match_user_text: Option<String>,
    /// Whether a matching conditional response is consumed for one
    /// conversation stream. The older matcher remains repeat-persistent.
    #[serde(skip_serializing_if = "is_false")]
    match_user_text_once: bool,
    usage: Option<ScriptedUsage>,
    omit_usage: bool,
    delay_ms: u64,
    wait_for_disconnect_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_release_gate: Option<FileReleaseGate>,
    http_status: Option<u16>,
    eof: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fault: Option<FaultSpec>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct FileReleaseGate {
    path: String,
    timeout_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ScriptedUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
}

/// How a request for a turn fails. Mirrors `mock-llm`'s `Fault`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fault {
    /// A 200 stream whose only frame is an upstream error: an OpenRouter
    /// provider failing after the response had begun.
    UpstreamErrorFrame,
    /// The turn's text, then an upstream error frame instead of the finish.
    TextThenErrorFrame,
    /// A plain HTTP failure.
    Status { code: u16 },
}

#[derive(Debug, Clone, serde::Serialize)]
struct FaultSpec {
    #[serde(flatten)]
    fault: Fault,
    times: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ScriptedCall {
    id: String,
    name: String,
    args: String,
}

impl Turn {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            text_chunk_chars: DEFAULT_TEXT_CHUNK_CHARS,
            reasoning: None,
            tool_calls: Vec::new(),
            summary: false,
            finish: None,
            match_user_text: None,
            match_user_text_once: false,
            usage: None,
            omit_usage: false,
            delay_ms: 0,
            wait_for_disconnect_ms: 0,
            file_release_gate: None,
            http_status: None,
            eof: false,
            fault: None,
        }
    }

    /// A turn served to context-summarization requests instead of the
    /// conversation. Summary turns form their own queue, so a test does not
    /// have to predict how many conversation requests precede a compaction.
    pub fn summary(content: impl Into<String>) -> Self {
        Self {
            summary: true,
            ..Self::text(content)
        }
    }

    /// Override `finish_reason`. `"length"` produces `StopReason::MaxTokens`,
    /// which is the only way to script a truncated response — it is a terminal
    /// result rather than an error, so nothing else provokes it.
    pub fn finishing(mut self, reason: impl Into<String>) -> Self {
        self.finish = Some(reason.into());
        self
    }

    /// Serve this response when the latest user message contains `text`.
    /// Conditional turns do not advance the ordinary scripted response queue.
    pub fn when_user_contains(mut self, text: impl Into<String>) -> Self {
        self.match_user_text = Some(text.into());
        self
    }

    /// Serve this conditional turn once per conversation stream, then advance
    /// to the next fixture turn with the same match text. The wire protocol has
    /// no session key, so the harness scopes these queues by first user text;
    /// tests using the same prompt for separate streams must use distinct text.
    pub fn when_user_contains_once(mut self, text: impl Into<String>) -> Self {
        self.match_user_text = Some(text.into());
        self.match_user_text_once = true;
        self
    }

    /// Set the maximum Unicode scalar values in each assistant text or
    /// reasoning SSE delta. Tool arguments retain their normal small chunks.
    pub fn text_chunk_chars(mut self, chars: usize) -> Self {
        self.text_chunk_chars = chars.max(1);
        self
    }

    /// Report chosen input/output totals on this streamed response.
    pub fn with_usage(mut self, input_tokens: u64, output_tokens: u64) -> Self {
        self.usage = Some(ScriptedUsage {
            prompt_tokens: input_tokens,
            completion_tokens: output_tokens,
            cached_tokens: 0,
        });
        self.omit_usage = false;
        self
    }

    /// Report input tokens of which `cached_tokens` came from the cache.
    pub fn with_cached_usage(mut self, input_tokens: u64, cached_tokens: u64) -> Self {
        self.usage = Some(ScriptedUsage {
            prompt_tokens: input_tokens,
            completion_tokens: 1,
            cached_tokens,
        });
        self.omit_usage = false;
        self
    }

    /// Simulate a provider that ends the response without usage metadata.
    pub fn without_usage(mut self) -> Self {
        self.omit_usage = true;
        self
    }

    /// Return a provider HTTP failure for this turn.
    pub fn http_error(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    /// Close the SSE stream before a finish reason and `[DONE]`.
    pub fn eof(mut self) -> Self {
        self.eof = true;
        self
    }

    /// Delay the response before its first event.
    pub fn delay_ms(mut self, millis: u64) -> Self {
        self.delay_ms = millis;
        self
    }

    /// Hold an in-flight response until Pluto cancels its provider request.
    pub fn wait_for_disconnect(mut self, timeout_ms: u64) -> Self {
        self.wait_for_disconnect_ms = timeout_ms;
        self
    }

    /// Hold the response until the test creates `path`, or the client closes
    /// the request. The bounded wait makes fixture mistakes fail visibly.
    pub fn hold_until_file_or_disconnect(
        mut self,
        path: impl AsRef<Path>,
        timeout_ms: u64,
    ) -> Self {
        self.file_release_gate = Some(FileReleaseGate {
            path: path.as_ref().to_string_lossy().into_owned(),
            timeout_ms,
        });
        self
    }

    /// Fail the first `times` requests for this turn with `fault`; later ones
    /// are served normally. A retry therefore shows up as a completed turn,
    /// and a wrongly withheld one as a failed run.
    pub fn failing(mut self, fault: Fault, times: usize) -> Self {
        self.fault = Some(FaultSpec { fault, times });
        self
    }

    pub fn thinking(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning = Some(reasoning.into());
        self
    }

    /// Add a tool call. Chainable, so a turn can request several at once —
    /// which is worth testing, since a real model batches them.
    /// Script a call whose arguments are a raw JSON string rather than a
    /// `Value`. `serde_json::Value` silently collapses duplicate keys, so a
    /// malformed object — the shape a confused model actually emits — cannot be
    /// expressed any other way. Fixture strings may use `{{last_subagent_id}}`
    /// inside a JSON string, `{{last_subagent_ids}}` as a comma-separated array
    /// fragment, `{{subagent_id:<delegate-call-id>}}` inside a JSON string, or
    /// `{{unknown_subagent_id}}` for a canonical ID derived from an actual
    /// returned ID that is absent from the fixture run. The server resolves
    /// these from actual tool-result messages in the provider request.
    pub fn calling_raw(
        mut self,
        name: impl Into<String>,
        id: impl Into<String>,
        args: impl Into<String>,
    ) -> Self {
        self.tool_calls.push(ScriptedCall {
            id: id.into(),
            name: name.into(),
            args: args.into(),
        });
        self
    }

    pub fn calling(
        mut self,
        name: impl Into<String>,
        id: impl Into<String>,
        args: serde_json::Value,
    ) -> Self {
        self.tool_calls.push(ScriptedCall {
            id: id.into(),
            name: name.into(),
            args: args.to_string(),
        });
        self
    }

    /// A `bash` call, which is the common case by far.
    pub fn running(self, id: impl Into<String>, command: impl Into<String>) -> Self {
        let command: String = command.into();
        self.calling("bash", id, serde_json::json!({"command": command}))
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// A running mock model server. Killed when dropped.
pub struct MockLlm {
    child: Child,
    port: u16,
    // Owns the fixture file for the server's lifetime.
    _directory: tempfile::TempDir,
    request_log: PathBuf,
    server_log: Arc<Mutex<String>>,
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl MockLlm {
    /// Serve `turns` verbatim.
    ///
    /// `--untamed`, because a test scripts its own commands and means them; the
    /// taming that protects a *replayed* session would silently rewrite the
    /// very thing under test.
    pub fn serving(turns: &[Turn]) -> Self {
        let directory = tempfile::tempdir().expect("tempdir");
        let fixture = directory.path().join("turns.json");
        std::fs::write(
            &fixture,
            serde_json::to_string_pretty(turns).expect("serialize turns"),
        )
        .expect("write fixture");

        Self::spawn_owning(&fixture, &["--port", "0", "--untamed"], directory)
    }

    /// Serve `turns` in arrival order rather than by assistant-message count.
    ///
    /// Required for anything that compacts: a checkpoint replaces assistant
    /// messages with one summary, so the stateless index goes *backwards* after
    /// a compaction and the server starts replaying turns the session already
    /// had.
    pub fn serving_in_order(turns: &[Turn]) -> Self {
        let directory = tempfile::tempdir().expect("tempdir");
        let fixture = directory.path().join("turns.json");
        std::fs::write(
            &fixture,
            serde_json::to_string_pretty(turns).expect("serialize turns"),
        )
        .expect("write fixture");

        Self::spawn_owning(
            &fixture,
            &["--port", "0", "--untamed", "--sequential"],
            directory,
        )
    }

    fn spawn(fixture: &std::path::Path, args: &[&str]) -> Self {
        Self::spawn_owning(fixture, args, tempfile::tempdir().expect("tempdir"))
    }

    /// `--port 0`: the server binds an OS-assigned port and reports it on
    /// stdout. Picking a free port here and passing it in would race: under
    /// parallel test load the port can be claimed between the check and the
    /// child's bind, after which requests reach a stranger and fail as a
    /// transport error.
    fn spawn_owning(
        fixture: &std::path::Path,
        args: &[&str],
        directory: tempfile::TempDir,
    ) -> Self {
        let request_log = directory.path().join("requests.jsonl");
        let server_log = Arc::new(Mutex::new(String::new()));
        let mut child = Command::new(env!("CARGO_BIN_EXE_mock-llm"))
            .args(args)
            .arg("--request-log")
            .arg(&request_log)
            .arg("--fixture")
            .arg(fixture)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn mock-llm");

        let stderr = child.stderr.take().expect("piped stderr");
        let captured_server_log = Arc::clone(&server_log);
        let stderr_reader = std::thread::spawn(move || {
            let mut stderr = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match stderr.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => captured_server_log
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_str(&line),
                    Err(error) => {
                        captured_server_log
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_str(&format!("mock-llm stderr read error: {error}\n"));
                        break;
                    }
                }
            }
        });

        // Reading the announcement *is* the readiness wait: the line is written
        // after `bind`, so there is nothing left to poll for.
        let stdout = child.stdout.take().expect("piped stdout");
        let mut announcement = String::new();
        BufReader::new(stdout)
            .read_line(&mut announcement)
            .expect("read the port announcement");
        let port = announcement
            .trim()
            .strip_prefix("listening 127.0.0.1:")
            .and_then(|port| port.parse::<u16>().ok())
            .unwrap_or_else(|| {
                let _ = child.kill();
                let _ = child.wait();
                stderr_reader.join().expect("join mock-llm stderr reader");
                let stderr = server_log
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                panic!("mock-llm did not announce a port; said {announcement:?}; stderr: {stderr}")
            });

        Self {
            child,
            port,
            _directory: directory,
            request_log,
            server_log,
        }
    }

    /// Serve a committed fixture, e.g. `tests/fixtures/recorded_session.json`.
    ///
    /// Tamed, unlike [`MockLlm::serving`]: a recorded fixture carries commands
    /// and edits from a real session, and a test must not re-run them against
    /// whatever tree it happens to be pointed at.
    pub fn replaying(fixture: &str) -> Self {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture);
        assert!(path.exists(), "missing fixture {}", path.display());
        Self::spawn(&path, &["--port", "0"])
    }

    /// The `--base-url` headless Pluto should dial.
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/chat/completions", self.port)
    }

    pub fn api_base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    /// Mock-server lifecycle output, captured incrementally for E2E diagnostics.
    pub fn server_log(&self) -> String {
        self.server_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The exact chat-completion request bodies Pluto sent, in arrival order.
    pub fn requests(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.request_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn summary_requests(&self) -> Vec<serde_json::Value> {
        self.requests()
            .into_iter()
            .filter(is_summary_request)
            .collect()
    }

    pub fn conversation_requests(&self) -> Vec<serde_json::Value> {
        self.requests()
            .into_iter()
            .filter(|request| !is_summary_request(request))
            .collect()
    }
}

fn is_summary_request(request: &serde_json::Value) -> bool {
    let marker = pluto_engine::agent::SUMMARY_SYSTEM_PROMPT
        .lines()
        .next()
        .unwrap_or_default();
    !marker.is_empty()
        && request["messages"]
            .as_array()
            .and_then(|messages| messages.first())
            .and_then(|message| message["content"].as_str())
            .is_some_and(|content| content.starts_with(marker))
}

/// A configured, not-yet-executed headless Pluto run.
pub struct Headless {
    base_url: String,
    home: tempfile::TempDir,
    workspace: tempfile::TempDir,
    output: tempfile::TempDir,
    extra_args: Vec<String>,
    environment: Vec<(String, String)>,
    /// File-creation mask for the child, when a test needs the permissive one
    /// that hides a missing chmod.
    umask: Option<u32>,
    max_model_requests: usize,
}

impl Headless {
    pub fn new(mock: &MockLlm) -> Self {
        Self::from_base_url(&mock.base_url())
    }

    /// Like [`Headless::new`], but against any OpenAI-compatible chat endpoint
    /// (for example an in-process test server that scripts replies from the
    /// live tool results in each request).
    pub fn from_base_url(base_url: &str) -> Self {
        let home = tempfile::tempdir().expect("home");
        // A `.pluto` directory with a credential file, so a test can assert the
        // sandbox denies exactly what it is meant to. Contents are fake.
        std::fs::create_dir_all(home.path().join(".pluto")).expect("pluto home");
        std::fs::write(
            home.path().join(".pluto/credentials.toml"),
            "[providers.example]\napi_key = \"SENTINEL-NOT-A-REAL-KEY\"\n",
        )
        .expect("write sentinel credentials");

        Self {
            base_url: base_url.to_owned(),
            home,
            workspace: tempfile::tempdir().expect("workspace"),
            output: tempfile::tempdir().expect("output"),
            extra_args: Vec::new(),
            environment: Vec::new(),
            umask: None,
            max_model_requests: 8,
        }
    }

    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// Move `HOME` to `<workspace>/home`. Call before writing home files.
    pub fn home_inside_workspace(mut self) -> Self {
        self.home = tempfile::Builder::new()
            .prefix("home")
            .rand_bytes(0)
            .tempdir_in(self.workspace.path())
            .expect("home inside the workspace");
        std::fs::create_dir_all(self.home.path().join(".pluto")).expect("pluto home");
        self
    }

    /// The JSONL event log. Each event is flushed as it is recorded, so a test
    /// may poll it while the run is still in progress.
    pub fn events_path(&self) -> PathBuf {
        self.output.path().join("events.jsonl")
    }

    /// The sentinel a sandbox test looks for. Readable outside the sandbox and
    /// unreadable inside it.
    pub fn credentials_path(&self) -> PathBuf {
        self.home.path().join(".pluto/credentials.toml")
    }

    /// Write a file into the run's isolated `~/.pluto`.
    pub fn with_home_file(self, relative: &str, contents: &str) -> Self {
        let path = self.home.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, contents).expect("write home file");
        self
    }

    pub fn with_file(self, relative: &str, contents: &str) -> Self {
        let path = self.workspace.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, contents).expect("write workspace file");
        self
    }

    /// Run the child under `mask`.
    ///
    /// The developer's own umask is usually 022 or 077, and 077 makes every
    /// directory owner-only whatever the code does — so a permissions test run
    /// under it passes for the wrong reason.
    pub fn umask(mut self, mask: u32) -> Self {
        self.umask = Some(mask);
        self
    }

    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.extra_args.push(argument.into());
        self
    }

    /// Set a variable for the run only.
    pub fn env(mut self, name: &str, value: &str) -> Self {
        self.environment.push((name.into(), value.into()));
        self
    }

    pub fn max_model_requests(mut self, limit: usize) -> Self {
        self.max_model_requests = limit;
        self
    }

    pub fn context_limit(self, tokens: u32) -> Self {
        self.arg("--context-limit").arg(tokens.to_string())
    }

    pub fn compaction_mode(self, mode: &str) -> Self {
        let config = format!("[context]\ncompaction = {mode:?}\n");
        self.with_home_file(".pluto/config.toml", &config)
    }

    pub fn max_total_tokens(self, limit: u64) -> Self {
        self.arg("--max-total-tokens").arg(limit.to_string())
    }

    pub fn max_model_silence_secs(self, limit: u64) -> Self {
        self.arg("--max-model-silence-secs").arg(limit.to_string())
    }

    pub fn max_output_bytes(self, limit: usize) -> Self {
        self.arg("--max-output-bytes").arg(limit.to_string())
    }

    /// Run `pluto run` to completion and collect what it recorded.
    pub fn run(self, prompt: &str) -> RunOutcome {
        let prompt_file = self.output.path().join("prompt.md");
        std::fs::write(&prompt_file, prompt).expect("write prompt");
        let events = self.events_path();

        let mut command = Command::new(env!("CARGO_BIN_EXE_pluto"));
        #[cfg(unix)]
        if let Some(mask) = self.umask {
            use std::os::unix::process::CommandExt;
            // SAFETY: runs in the forked child between fork and exec; `umask`
            // is async-signal-safe and touches only the child.
            unsafe {
                command.pre_exec(move || {
                    libc::umask(mask as libc::mode_t);
                    Ok(())
                })
            };
        }
        let output = command
            .arg("run")
            .args(["--prompt-file".into(), path(&prompt_file)])
            .args(["--workspace".into(), path(self.workspace.path())])
            .args([
                "--state-dir".into(),
                path(&self.output.path().join("state")),
            ])
            .args(["--events".into(), path(&events)])
            .args(["--model", "mock/replay"])
            .args(["--base-url", &self.base_url])
            .args(["--api-key-env", "PLUTO_MOCK_TEST_KEY"])
            .args([
                "--max-model-requests".into(),
                self.max_model_requests.to_string(),
            ])
            .args(&self.extra_args)
            .envs(self.environment)
            // The key is never used by the mock, but headless requires the
            // variable to exist.
            .env("PLUTO_MOCK_TEST_KEY", "unused")
            // Hermetic: no reading of the developer's real config, and the
            // sandbox's HOME-relative denials point at this temp home.
            .env("HOME", self.home.path())
            // Hermetic: the run must not depend on whatever directory the test
            // binary happened to be launched from.
            .current_dir(self.workspace.path())
            .env_remove("PLUTO_UI_EXPERIMENTS")
            .output()
            .expect("run pluto");

        let recorded = std::fs::read_to_string(&events).unwrap_or_default();
        RunOutcome {
            events: recorded
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            exit_code: output.status.code().unwrap_or(-1),
            _home: self.home,
            workspace: self.workspace,
            _output: self.output,
        }
    }
}

fn path(value: &Path) -> String {
    value.to_string_lossy().into_owned()
}

/// What a run recorded, with the queries assertions actually need.
pub struct RunOutcome {
    pub events: Vec<serde_json::Value>,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    // Held so the directories outlive the assertions that inspect them.
    _home: tempfile::TempDir,
    workspace: tempfile::TempDir,
    _output: tempfile::TempDir,
}

impl RunOutcome {
    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    /// The isolated `HOME` the run used, for assertions about `~/.pluto`.
    pub fn home(&self) -> &Path {
        self._home.path()
    }

    pub fn database_path(&self) -> PathBuf {
        self._output.path().join("state/pluto.db")
    }

    pub fn session_id(&self) -> Option<&str> {
        self.events
            .iter()
            .find_map(|event| event["session_id"].as_str())
    }

    pub fn kinds(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .collect()
    }

    pub fn has_kind(&self, kind: &str) -> bool {
        self.kinds().contains(&kind)
    }

    /// Every `tool_result`, in order.
    pub fn tool_results(&self) -> Vec<ToolResult<'_>> {
        self.events
            .iter()
            .filter(|event| event["kind"] == "tool_result")
            .map(|event| ToolResult {
                name: event["name"].as_str().unwrap_or_default(),
                status: event["status"].as_str().unwrap_or_default(),
                output: event["output"].as_str().unwrap_or_default(),
            })
            .collect()
    }

    /// The first result for `name`, which is what most assertions want.
    pub fn tool_result(&self, name: &str) -> Option<ToolResult<'_>> {
        self.tool_results()
            .into_iter()
            .find(|result| result.name == name)
    }

    /// Concatenated assistant text, as the user would have seen it.
    pub fn assistant_text(&self) -> String {
        self.events
            .iter()
            .filter(|event| event["kind"] == "assistant_delta")
            .filter_map(|event| event["content"].as_str())
            .collect()
    }

    /// Every `progress` message, in order. Retry notices are among them.
    pub fn progress_messages(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter(|event| event["kind"] == "progress")
            .filter_map(|event| event["message"].as_str())
            .collect()
    }

    /// The retry notices alone: one per retry that happened.
    pub fn retry_notices(&self) -> Vec<&str> {
        self.progress_messages()
            .into_iter()
            .filter(|message| message.contains("Retrying"))
            .collect()
    }

    pub fn terminal_status(&self) -> Option<&str> {
        self.events
            .iter()
            .rev()
            .find(|event| event["kind"] == "terminal")
            .and_then(|event| event["status"].as_str())
    }

    /// A readable dump for assertion failures. A bare "expected ok" is
    /// unactionable when the run failed three steps earlier.
    pub fn summary(&self) -> String {
        let mut lines = vec![format!("exit={} events:", self.exit_code)];
        let assistant_chunks = self
            .events
            .iter()
            .filter(|event| event["kind"] == "assistant_delta")
            .count();
        if assistant_chunks > 0 {
            lines.push(format!("  assistant text    {assistant_chunks} chunks"));
        }
        for event in &self.events {
            let kind = event["kind"].as_str().unwrap_or("?");
            if kind == "assistant_delta" {
                continue;
            }
            let detail = event["name"]
                .as_str()
                .or_else(|| event["status"].as_str())
                .or_else(|| event["message"].as_str())
                .unwrap_or("");
            let output = event["output"].as_str().unwrap_or("");
            lines.push(format!(
                "  {kind:<18} {detail:<14} {}",
                output
                    .replace('\n', " | ")
                    .chars()
                    .take(120)
                    .collect::<String>()
            ));
        }
        if !self.stderr.trim().is_empty() {
            lines.push(format!("stderr: {}", self.stderr.trim()));
        }
        lines.join("\n")
    }
}

#[derive(Debug)]
pub struct ToolResult<'a> {
    pub name: &'a str,
    pub status: &'a str,
    pub output: &'a str,
}
