#![cfg(unix)]
// Each test file uses a different slice of the harness; the conformance probe
// uses almost none of the session side, and vice versa.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(40);
static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

pub fn require_tmux(test_name: &str) -> bool {
    let available =
        matches!(Command::new("tmux").arg("-V").output(), Ok(output) if output.status.success());
    if available {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{test_name} requires tmux, but tmux is unavailable in CI"
    );
    eprintln!("skipping {test_name}: tmux is unavailable");
    false
}

#[derive(Debug, Clone)]
pub struct IsolatedHome {
    root: Arc<tempfile::TempDir>,
}

impl IsolatedHome {
    pub fn empty() -> Self {
        let root = tempfile::tempdir().expect("create isolated home");
        std::fs::create_dir_all(root.path().join(".pluto")).expect("create isolated ~/.pluto");
        Self {
            root: Arc::new(root),
        }
    }

    pub fn mock_playback() -> Self {
        Self::with_config(
            r#"default_model = "mock/mock"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 200000
supports_tools = true
model = "mock"
provider = "mock"

[models."mock/alternate"]
max_context_size = 200000
supports_tools = true
model = "alternate"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "http://localhost:1/v1"
model = "mock"
type = "openai"
"#,
        )
    }

    pub fn openai(base_url: &str) -> Self {
        Self::with_config(&format!(
            r#"default_model = "test/test-model"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active_provider = "test"

[models."test/test-model"]
max_context_size = 200000
supports_tools = true
model = "test-model"
provider = "test"

# A second selectable model on the same endpoint, so a switch can be
# *accepted* rather than rejected for want of a target. Mock playback cannot
# cover this: it builds no provider registry, so every switch there is
# rejected before scope is ever decided.
[models."test/other-model"]
max_context_size = 200000
supports_tools = true
model = "other-model"
provider = "test"

[providers.test]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{base_url}"
model = "test-model"
type = "openai"
"#
        ))
    }

    /// Like [`IsolatedHome::openai`], but the active agent runs under a
    /// one-model-request prompt turn budget.
    ///
    /// A custom `[[agents]]` entry rather than a flag: the budget is agent
    /// configuration, and driving it through the same TOML a user would write
    /// is what makes the test cover the real path.
    pub fn openai_with_model_request_budget(base_url: &str, max_model_requests: usize) -> Self {
        Self::with_config(&format!(
            r#"default_model = "test/test-model"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active = "capped"
active_provider = "test"

[[agents]]
name = "capped"
provider = ""
system_prompt = "You are a test agent."

[agents.budget]
max_model_requests = {max_model_requests}

[models."test/test-model"]
max_context_size = 200000
supports_tools = true
model = "test-model"
provider = "test"

[providers.test]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{base_url}"
model = "test-model"
type = "openai"
"#
        ))
    }

    /// A home whose only provider cannot be built: the section is declared and
    /// carries no `base_url`, so nothing is dialable.
    ///
    /// Distinct from [`IsolatedHome::empty`]: that is a first run with nothing
    /// configured, this is a configuration that is wrong. The two need
    /// different sentences, and the wrong one is worse than none.
    pub fn with_an_unusable_provider() -> Self {
        Self::with_config(
            r#"[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active = "build"
active_provider = ""

[providers.acme]
model = "acme-model"
api_key = "test-key"
"#,
        )
    }

    /// Like [`IsolatedHome::openai`], plus a second section that cannot be
    /// built. One bad section must not take the working one with it.
    pub fn openai_beside_a_broken_provider(base_url: &str) -> Self {
        let mut config =
            std::fs::read_to_string(Self::openai(base_url).path().join(".pluto/config.toml"))
                .expect("read the generated openai config");
        config.push_str("\n[providers.broken]\nmodel = \"nope\"\napi_key = \"test-key\"\n");
        Self::with_config(&config)
    }

    /// A home with a usable provider and catalog but **no** `default_model`.
    ///
    /// The state `/provider add` leaves behind, and the state an install
    /// reaches after picking a model session-only: everything is dialable and
    /// nothing is selected. No server is needed — startup builds a client, it
    /// does not call one.
    pub fn without_a_selected_model() -> Self {
        Self::with_config(
            r#"[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active = "build"
active_provider = ""

[providers.test]
base_url = "http://localhost:1/v1"
api_key = "test-key"
model = ""
type = "openai"

[models."test/model-a"]
provider = "test"
model = "model-a"
max_context_size = 200000
supports_tools = true
"#,
        )
    }

    pub fn with_config(config: &str) -> Self {
        let root = tempfile::tempdir().expect("create isolated home");
        let pluto_home = root.path().join(".pluto");
        std::fs::create_dir_all(&pluto_home).expect("create isolated ~/.pluto");
        std::fs::write(pluto_home.join("config.toml"), config).expect("write isolated config");
        Self {
            root: Arc::new(root),
        }
    }

    /// Write a file under this home, creating parents. For tests that need
    /// something in `~/.pluto` beyond the config.
    pub fn with_home_file(self, relative: &str, contents: &str) -> Self {
        let path = self.root.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, contents).expect("write home file");
        self
    }

    pub fn path(&self) -> &Path {
        self.root.path()
    }
}

#[derive(Debug)]
pub struct LaunchSpec<'a> {
    pub binary: &'a Path,
    pub args: Vec<String>,
    pub workspace: &'a Path,
    pub width: u16,
    pub height: u16,
    pub linger_after_exit: bool,
}

/// Output that means *Pluto* failed, as distinct from a tool or a provider
/// reporting a domain failure the session then handles.
///
/// Checked on every capture rather than per assertion. A test only sees what
/// its author thought to assert, so an error line nobody predicted sat on
/// screen while every assertion passed: 48 of the 50 capture sites in these
/// suites checked for nothing of the sort, and the first run shipped opening
/// on `invalid agent configuration: unknown provider:` for exactly that
/// reason. This is the mechanical form of a person noticing a red line.
///
/// Deliberately narrow. `✗` is not here: it is also how a failed tool call
/// renders, which several tests legitimately produce. These five have no
/// legitimate appearance in a healthy session.
const APPLICATION_FAILURE_MARKERS: [&str; 5] = [
    "invalid agent configuration",
    "unknown provider",
    "panicked at",
    "RUST_BACKTRACE",
    "internal error",
];

#[derive(Debug)]
pub struct TmuxSession {
    socket: String,
    _home: IsolatedHome,
    status_path: PathBuf,
    pub window: String,
    pub pane: String,
    /// Failure markers this test has declared it expects. Behind a `Mutex`
    /// because capturing takes `&self`, and a test may permit a marker after
    /// the session is already running.
    permitted_failures: std::sync::Mutex<Vec<&'static str>>,
}

impl TmuxSession {
    /// The isolated `$HOME` this session runs against, for tests that assert
    /// on the files Pluto did — or did not — write.
    pub fn home(&self) -> &Path {
        self._home.path()
    }
}

impl TmuxSession {
    pub fn start(home: IsolatedHome, spec: LaunchSpec<'_>) -> Result<Self, String> {
        Self::start_with_ui_experiments(home, spec, "")
    }

    /// Start an isolated session with an explicit UI experiment set. The normal
    /// constructor clears the inherited environment so tests stay independent
    /// of a developer's shell; gated repaint cases opt in here instead.
    pub fn start_with_ui_experiments(
        home: IsolatedHome,
        spec: LaunchSpec<'_>,
        ui_experiments: &str,
    ) -> Result<Self, String> {
        let launch_id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
        let status_path = home.path().join(format!("pluto-exit-status-{launch_id}"));
        let args = spec
            .args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let linger = if spec.linger_after_exit {
            "sleep 3; "
        } else {
            ""
        };
        let command = format!(
            "cd {} && HOME={} PLUTO_UI_EXPERIMENTS={} PLUTO_TEST_API_KEY=test-key {} {}; pluto_status=$?; printf '%s\\n' \"$pluto_status\" > {}; {linger}exit $pluto_status",
            shell_quote_path(spec.workspace),
            shell_quote_path(home.path()),
            shell_quote(ui_experiments),
            shell_quote_path(spec.binary),
            args,
            shell_quote_path(&status_path),
        );
        let socket = format!("pluto-test-{}-{}", std::process::id(), launch_id);
        let mut session = Self {
            permitted_failures: std::sync::Mutex::new(Vec::new()),
            socket,
            _home: home,
            status_path,
            window: String::new(),
            pane: String::new(),
        };
        session.run_checked(&[
            "new-session",
            "-d",
            "-s",
            "pluto",
            "-x",
            &spec.width.to_string(),
            "-y",
            &spec.height.to_string(),
            &command,
        ])?;
        let ids = session
            .run_checked(&[
                "display-message",
                "-p",
                "-t",
                "pluto",
                "#{window_id} #{pane_id}",
            ])
            .map_err(|error| {
                let status = std::fs::read_to_string(&session.status_path)
                    .unwrap_or_else(|status_error| format!("unavailable ({status_error})"));
                format!("{error}; Pluto exit status: {status:?}")
            })?;
        let ids = String::from_utf8_lossy(&ids.stdout);
        let (window, pane) = ids
            .trim()
            .split_once(' ')
            .ok_or_else(|| format!("tmux reported no window/pane id: {ids:?}"))?;
        session.window = window.to_string();
        session.pane = pane.to_string();
        Ok(session)
    }

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .arg("-f")
            .arg("/dev/null")
            .args(args)
            .output()
    }

    pub fn run_checked(&self, args: &[&str]) -> Result<Output, String> {
        let output = self.run(args).map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "tmux {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(output)
    }

    pub fn capture_pane(&self, escapes: bool) -> String {
        let mut args = vec!["capture-pane", "-p"];
        if escapes {
            args.push("-e");
        }
        args.extend_from_slice(&["-t", &self.pane, "-S", "-10000"]);
        let capture = self
            .run_checked(&args)
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_else(|error| format!("<pane unavailable: {error}>"));
        self.reject_application_failure(&capture);
        capture
    }

    /// Fail the test if the pane shows Pluto itself failing.
    ///
    /// Panics rather than returning, so the failure is attributed to the
    /// capture that first saw it instead of to whatever assertion happened to
    /// run afterwards.
    fn reject_application_failure(&self, capture: &str) {
        let permitted = self
            .permitted_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(marker) = APPLICATION_FAILURE_MARKERS
            .iter()
            .find(|marker| capture.contains(**marker) && !permitted.contains(*marker))
        else {
            return;
        };
        panic!(
            "the pane shows Pluto failing ({marker:?}); if this test means to \
             produce it, call `permit_failure({marker:?})` first:\n{capture}"
        );
    }

    /// Allow one marker for the rest of this session, for a test whose subject
    /// *is* that failure.
    pub fn permit_failure(&self, marker: &'static str) {
        self.permitted_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(marker);
    }

    pub fn capture(&self) -> String {
        self.capture_pane(false)
    }

    pub fn capture_until(&self, timeout: Duration, settled: impl Fn(&str) -> bool) -> String {
        self.capture_pane_until(false, timeout, settled)
    }

    /// Capture once `ready` holds and the pane has then stopped changing.
    ///
    /// `ready` gates only on the transition having started; an unchanging pane
    /// is what stands in for its repaints having finished. That is a heuristic,
    /// not proof that scheduled work completed — it cannot distinguish "done"
    /// from "idle between two scheduled repaints", so it is a lower bound on
    /// settledness and nothing more. It is still preferable to waiting on the
    /// property under test, which accepts a wrong frame that is repainted
    /// correctly within the timeout.
    ///
    /// Errs rather than returning the last capture, so a run where the pane
    /// never settled fails instead of being asserted against.
    pub fn capture_when_stable(
        &self,
        timeout: Duration,
        ready: impl Fn(&str) -> bool,
    ) -> Result<String, String> {
        const STABLE_POLLS: usize = 4;
        let deadline = Instant::now() + timeout;
        let mut last = String::new();
        let mut repeats = 0usize;
        loop {
            let capture = self.capture_pane(false);
            if ready(&capture) && capture == last {
                repeats += 1;
                if repeats >= STABLE_POLLS {
                    return Ok(capture);
                }
            } else {
                repeats = 0;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "pane never settled within {timeout:?} \
                     (ready={}, identical captures={repeats}):\n{capture}",
                    ready(&capture)
                ));
            }
            last = capture;
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn capture_pane_until(
        &self,
        escapes: bool,
        timeout: Duration,
        settled: impl Fn(&str) -> bool,
    ) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let capture = self.capture_pane(escapes);
            if settled(&capture) || Instant::now() >= deadline {
                return capture;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn send_text(&self, text: &str) -> Result<(), String> {
        self.run_checked(&["send-keys", "-t", &self.pane, "-l", text])
            .map(|_| ())
    }
    pub fn send_enter(&self) -> Result<(), String> {
        self.send_key("Enter")
    }
    pub fn send_escape(&self) -> Result<(), String> {
        self.send_key("Escape")
    }
    pub fn send_up(&self) -> Result<(), String> {
        self.send_key("Up")
    }
    pub fn send_down(&self) -> Result<(), String> {
        self.send_key("Down")
    }
    pub fn send_ctrl_c(&self) -> Result<(), String> {
        self.send_key("C-c")
    }
    pub fn send_key(&self, key: &str) -> Result<(), String> {
        self.run_checked(&["send-keys", "-t", &self.pane, key])
            .map(|_| ())
    }

    pub fn resize(&self, width: u16, height: u16) -> Result<(), String> {
        let width = width.to_string();
        let height = height.to_string();
        self.run_checked(&[
            "resize-window",
            "-t",
            &self.window,
            "-x",
            &width,
            "-y",
            &height,
        ])?;
        self.run_checked(&["resize-pane", "-t", &self.pane, "-x", &width, "-y", &height])
            .map(|_| ())
    }

    /// Rows tmux currently gives the pane. A resize is asynchronous to the
    /// application, so this distinguishes "tmux applied it" from "Pluto has
    /// repainted for it".
    pub fn pane_height(&self) -> Option<u16> {
        let output = self
            .run_checked(&["display-message", "-p", "-t", &self.pane, "#{pane_height}"])
            .ok()?;
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    }

    pub fn child_running(&self) -> bool {
        !self.status_path.exists()
    }
    pub fn exit_status_exists(&self) -> bool {
        self.status_path.exists()
    }

    pub fn wait_for_exit(&self, timeout: Duration) -> Result<i32, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(status) = std::fs::read_to_string(&self.status_path) {
                return status
                    .trim()
                    .parse()
                    .map_err(|error| format!("invalid exit status {status:?}: {error}"));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "Pluto did not exit; child_running={}; pane:\n{}",
                    self.child_running(),
                    self.capture()
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for TmuxSession {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
    }
}

/// A bare tmux pane that renders a byte stream and nothing else.
///
/// Distinct from [`TmuxSession`], which launches Pluto: a conformance
/// measurement has to compare the terminal's state against a model's, so the
/// pane must contain exactly the bytes under test. There is no shell prompt and
/// no echo — the pane runs `cat` on a file directly, so what the emulator
/// receives is the production encoder's output and nothing besides.
#[derive(Debug)]
pub struct TmuxProbe {
    socket: String,
    pane: String,
    height: u16,
    _root: tempfile::TempDir,
}

impl TmuxProbe {
    /// A detached pane of exactly `width` by `height` cells.
    ///
    /// The geometry is read back and checked rather than assumed: a status line
    /// or a minimum size would otherwise silently shift every row the
    /// measurement is about.
    pub fn start(width: u16, height: u16) -> Result<Self, String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let socket = format!(
            "pluto-probe-{}-{}",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        );
        let mut probe = Self {
            socket,
            pane: String::new(),
            height,
            _root: root,
        };
        probe.run_checked(&[
            "new-session",
            "-d",
            "-x",
            &width.to_string(),
            "-y",
            &height.to_string(),
            "sleep",
            "600",
        ])?;
        // The status line belongs to the client, but a configured one can still
        // take a row from the window; turning it off makes the pane the window.
        probe.run_checked(&["set-option", "-g", "status", "off"])?;
        let ids = probe.run_checked(&["list-panes", "-a", "-F", "#{pane_id}"])?;
        let pane = String::from_utf8_lossy(&ids.stdout).trim().to_string();
        if pane.is_empty() {
            return Err("tmux reported no pane for the probe".to_string());
        }
        probe.pane = pane;
        let geometry = probe.run_checked(&[
            "display-message",
            "-p",
            "-t",
            &probe.pane,
            "#{pane_width} #{pane_height}",
        ])?;
        let geometry = String::from_utf8_lossy(&geometry.stdout).trim().to_string();
        let expected = format!("{width} {height}");
        if geometry != expected {
            return Err(format!(
                "probe pane is {geometry:?}, not the {expected:?} the measurement assumes"
            ));
        }
        Ok(probe)
    }

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .arg("-f")
            .arg("/dev/null")
            .args(args)
            .output()
    }

    fn run_checked(&self, args: &[&str]) -> Result<Output, String> {
        let output = self.run(args).map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "tmux {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(output)
    }

    /// Deliver `bytes` and wait for repeated identical pane snapshots.
    ///
    /// The marker confirms the writer finished; matching captures are a settling
    /// heuristic, not proof that all emulator work is complete. A timeout reports
    /// the last observed state.
    pub fn feed(&self, bytes: &[u8]) -> Result<(), String> {
        let root = self._root.path();
        // A marker from startup or a previous feed must not satisfy this writer.
        let done = root.join(format!(
            "done-{}",
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(root.join("bytes"), bytes).map_err(|error| error.to_string())?;
        self.run_checked(&["respawn-pane", "-k", "-t", &self.pane, "sh", "-c", &{
            format!(
                "cat {}; : > {}; exec sleep 600",
                shell_quote_path(&root.join("bytes")),
                shell_quote_path(&done)
            )
        }])?;

        let deadline = Instant::now() + Duration::from_secs(10);
        while !done.exists() {
            if Instant::now() >= deadline {
                return Err("the probe's writer never finished".to_string());
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        let mut last = None;
        while Instant::now() < deadline {
            let current = self.read_state()?;
            if last.as_ref() == Some(&current) {
                return Ok(());
            }
            last = Some(current);
            std::thread::sleep(POLL_INTERVAL);
        }
        Err(format!(
            "the probe's pane never settled; last read was {last:?}"
        ))
    }

    /// The pane's ordered history and its visible rows, each trailing-trimmed.
    ///
    /// The visible rows are padded to the pane height: tmux omits trailing blank
    /// rows from a capture, and a comparison against a model that always reports
    /// every row would otherwise fail on the padding rather than on the content.
    pub fn state(&self) -> Result<(Vec<String>, Vec<String>), String> {
        self.read_state()
    }

    fn read_state(&self) -> Result<(Vec<String>, Vec<String>), String> {
        let history = self.capture("-10000", "-1")?;
        let mut screen = self.capture("0", &(self.height.saturating_sub(1)).to_string())?;
        screen.resize(self.height as usize, String::new());
        Ok((history, screen))
    }

    fn capture(&self, start: &str, end: &str) -> Result<Vec<String>, String> {
        let output = self.run_checked(&[
            "capture-pane",
            "-p",
            "-t",
            &self.pane,
            "-S",
            start,
            "-E",
            end,
        ])?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|row| row.trim_end().to_string())
            .collect())
    }
}

impl Drop for TmuxProbe {
    fn drop(&mut self) {
        if let Err(error) = self.run_checked(&["kill-server"]) {
            eprintln!("failed to stop tmux probe server {}: {error}", self.socket);
        }
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn shell_quote_path(path: &Path) -> String {
    shell_quote(&path.display().to_string())
}
