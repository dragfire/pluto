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
//! based on the developer's personal configuration. A pre-existing test did
//! exactly that and broke the day a sandbox backend was added.

#![allow(dead_code)] // Each test file uses a different slice of the harness.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

/// One scripted assistant turn.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Turn {
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    tool_calls: Vec<ScriptedCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fault: Option<FaultSpec>,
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
            reasoning: None,
            tool_calls: Vec::new(),
            fault: None,
        }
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
    /// expressed any other way.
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

/// A running mock model server. Killed when dropped.
pub struct MockLlm {
    child: Child,
    port: u16,
    // Owns the fixture file for the server's lifetime.
    _directory: tempfile::TempDir,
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

        Self::spawn_owning(
            &fixture,
            &["--port", "0", "--untamed", "--fixture"],
            directory,
        )
    }

    fn spawn(fixture: &std::path::Path, args: &[&str]) -> Self {
        Self::spawn_owning(fixture, args, tempfile::tempdir().expect("tempdir"))
    }

    /// `--port 0`: the server binds an OS-assigned port and reports it on
    /// stdout. Picking a free port here and passing it in was a race — under
    /// parallel test load the port could be claimed between the check and the
    /// child's bind, after which requests reached a stranger and failed as a
    /// transport error.
    fn spawn_owning(
        fixture: &std::path::Path,
        args: &[&str],
        directory: tempfile::TempDir,
    ) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_mock-llm"))
            .args(args)
            .arg(fixture)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn mock-llm");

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
                panic!("mock-llm did not announce a port; said {announcement:?}")
            });

        Self {
            child,
            port,
            _directory: directory,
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
        Self::spawn(&path, &["--port", "0", "--fixture"])
    }

    /// The `--base-url` headless Pluto should dial.
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/chat/completions", self.port)
    }
}

/// A configured, not-yet-executed headless Pluto run.
pub struct Headless {
    base_url: String,
    home: tempfile::TempDir,
    workspace: tempfile::TempDir,
    output: tempfile::TempDir,
    extra_args: Vec<String>,
    /// File-creation mask for the child, when a test needs the permissive one
    /// that hides a missing chmod.
    umask: Option<u32>,
    max_model_requests: usize,
}

impl Headless {
    pub fn new(mock: &MockLlm) -> Self {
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
            base_url: mock.base_url(),
            home,
            workspace: tempfile::tempdir().expect("workspace"),
            output: tempfile::tempdir().expect("output"),
            extra_args: Vec::new(),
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

    pub fn max_model_requests(mut self, limit: usize) -> Self {
        self.max_model_requests = limit;
        self
    }

    /// Run `pluto run` to completion and collect what it recorded.
    pub fn run(self, prompt: &str) -> RunOutcome {
        let prompt_file = self.output.path().join("prompt.md");
        std::fs::write(&prompt_file, prompt).expect("write prompt");
        let events = self.output.path().join("events.jsonl");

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
        for event in &self.events {
            let kind = event["kind"].as_str().unwrap_or("?");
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
