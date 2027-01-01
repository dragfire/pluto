#![cfg(unix)]
// Each test file uses a different slice of the harness; the conformance probe
// uses almost none of the session side, and vice versa.
#![allow(dead_code)]

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

const POLL_INTERVAL: Duration = Duration::from_millis(40);
static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

/// Whether this environment can run the tmux suites at all.
///
/// `tmux -V` alone is not enough: in a nested sandbox or a locked-down
/// container tmux ships and answers `-V` while every `new-session` fails with
/// `fork failed: Operation not permitted`, which turns the gate red for a
/// reason that has nothing to do with the change under test. The probe is one
/// real detached session, created and then killed.
fn tmux_can_run_sessions() -> bool {
    use std::sync::OnceLock;

    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| {
        let available = matches!(
            Command::new("tmux").arg("-V").output(),
            Ok(output) if output.status.success()
        );
        if !available {
            return false;
        }
        // A dedicated socket, so the probe can never borrow a server that some
        // other tmux session started outside this environment's restrictions:
        // that server would fork the probe's window happily while every real
        // launch — which starts its own server under the same restrictions —
        // still failed.
        let socket = format!("pluto-capability-probe-{}", std::process::id());
        let marker = std::env::temp_dir().join(format!("pluto-tmux-probe-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let launched = Command::new("tmux")
            .args([
                "-L",
                &socket,
                "new-session",
                "-d",
                "-s",
                "probe",
                "sh",
                "-c",
            ])
            .arg(format!("printf ok > '{}'", marker.display()))
            .status();
        let created = matches!(launched, Ok(status) if status.success());
        // The pane command is what has to run. A tmux that reports a created
        // session but cannot fork its window proves nothing, and that is
        // exactly the failure this probe exists to catch.
        let mut ran = false;
        if created {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if marker.exists() {
                    ran = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        let _ = Command::new("tmux")
            .args(["-L", &socket, "kill-server"])
            .status();
        let _ = std::fs::remove_file(&marker);
        ran
    })
}

pub fn require_tmux(test_name: &str) -> bool {
    if tmux_can_run_sessions() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{test_name} requires tmux, but tmux is unavailable in CI"
    );
    eprintln!(
        "skipping {test_name}: tmux is unavailable or cannot create a session in this environment"
    );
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

    pub fn mock_playback_without_sandbox() -> Self {
        let home = Self::mock_playback();
        let config_path = home.path().join(".pluto/config.toml");
        let mut config =
            std::fs::read_to_string(&config_path).expect("read isolated mock playback config");
        config.push_str("\n[tools]\nsandbox = \"off\"\n");
        std::fs::write(config_path, config).expect("disable sandbox in isolated mock config");
        home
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
/// its author thought to assert, so an error line nobody predicted can sit on
/// screen while every assertion passes. This is the mechanical form of a person
/// noticing a red line.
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

/// A terminal snapshot split at tmux's native history boundary.
///
/// Rows keep internal whitespace and are padded only to the pane width, so
/// callers can compare placement as well as ordered transcript content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxAppState {
    pub history: Vec<String>,
    pub screen: Vec<String>,
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub history_size: usize,
    pub history_limit: usize,
    pub geometry: (u16, u16),
}

#[derive(Debug)]
enum CaptureStateError {
    Fatal(String),
    TransientInconsistency(String),
}

impl CaptureStateError {
    fn into_message(self) -> String {
        match self {
            Self::Fatal(message) | Self::TransientInconsistency(message) => message,
        }
    }
}

impl From<String> for CaptureStateError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

impl TmuxAppState {
    pub fn transcript_text(&self) -> String {
        self.history
            .iter()
            .chain(&self.screen)
            .map(|row| row.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn capture_stable_state<T>(
    timeout: Duration,
    poll_interval: Duration,
    mut capture: impl FnMut() -> Result<T, CaptureStateError>,
    ready: impl Fn(&T) -> bool,
) -> Result<T, String>
where
    T: Debug + PartialEq,
{
    const STABLE_POLLS: usize = 4;
    let deadline = Instant::now() + timeout;
    let mut last: Option<T> = None;
    let mut repeats = 0usize;
    loop {
        let state = match capture() {
            Ok(state) => state,
            Err(CaptureStateError::Fatal(message)) => return Err(message),
            Err(CaptureStateError::TransientInconsistency(message)) => {
                last = None;
                repeats = 0;
                if Instant::now() >= deadline {
                    return Err(format!(
                        "pane state never settled within {timeout:?} \
                         (latest capture inconsistent, identical captures={repeats}):\n{message}"
                    ));
                }
                std::thread::sleep(poll_interval);
                continue;
            }
        };
        let is_ready = ready(&state);
        if is_ready && last.as_ref() == Some(&state) {
            repeats += 1;
            if repeats >= STABLE_POLLS {
                return Ok(state);
            }
        } else {
            repeats = 0;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "pane state never settled within {timeout:?} \
                 (ready={is_ready}, identical captures={repeats}):\n{state:?}"
            ));
        }
        last = Some(state);
        std::thread::sleep(poll_interval);
    }
}

pub fn tmux_launch_command(
    home: &Path,
    spec: &LaunchSpec<'_>,
    ui_experiments: &str,
    status_path: &Path,
) -> String {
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
    // Renaming a complete receipt keeps polling readers from observing the
    // empty file created by shell redirection before printf runs.
    let pending_status_path = status_path.with_extension("pending");
    format!(
        "cd {} && HOME={} PLUTO_UI_EXPERIMENTS={} PLUTO_TEST_API_KEY=test-key {} {}; pluto_status=$?; printf '%s\\n' \"$pluto_status\" > {} && mv {} {}; {linger}exit $pluto_status",
        shell_quote_path(spec.workspace),
        shell_quote_path(home),
        shell_quote(ui_experiments),
        shell_quote_path(spec.binary),
        args,
        shell_quote_path(&pending_status_path),
        shell_quote_path(&pending_status_path),
        shell_quote_path(status_path),
    )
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
        Self::start_with_recording(home, spec, ui_experiments, None)
    }

    /// Attach tmux's raw output pipe before allowing Pluto to start.
    pub fn start_recording(
        home: IsolatedHome,
        spec: LaunchSpec<'_>,
        output: &Path,
    ) -> Result<Self, String> {
        Self::start_with_recording(home, spec, "", Some(output))
    }

    fn start_with_recording(
        home: IsolatedHome,
        spec: LaunchSpec<'_>,
        ui_experiments: &str,
        output: Option<&Path>,
    ) -> Result<Self, String> {
        let launch_id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
        let status_path = home.path().join(format!("pluto-exit-status-{launch_id}"));
        let command = tmux_launch_command(home.path(), &spec, ui_experiments, &status_path);
        let gate = format!("pluto-output-ready-{launch_id}");
        let command = if output.is_some() {
            format!("tmux wait-for {}; {command}", shell_quote(&gate))
        } else {
            command
        };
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
        if let Some(output) = output {
            session.run_checked(&[
                "pipe-pane",
                "-O",
                "-t",
                &session.pane,
                &format!("cat > {}", shell_quote_path(output)),
            ])?;
            session.run_checked(&["wait-for", "-S", &gate])?;
        }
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

    /// Capture native scrollback and the visible grid separately, along with
    /// the placement state needed for open/close restoration assertions.
    pub fn capture_state(&self) -> Result<TmuxAppState, String> {
        self.capture_state_inner()
            .map_err(CaptureStateError::into_message)
    }

    fn capture_state_inner(&self) -> Result<TmuxAppState, CaptureStateError> {
        let format = "#{history_size}|#{history_limit}|#{pane_width}|#{pane_height}|#{cursor_x}|#{cursor_y}|#{cursor_flag}";
        let output = self.run_checked(&["display-message", "-p", "-t", &self.pane, format])?;
        let output = String::from_utf8(output.stdout)
            .map_err(|error| format!("tmux pane metadata was not UTF-8: {error}"))?;
        let fields = output.trim_end().split('|').collect::<Vec<_>>();
        if fields.len() != 7 {
            return Err(format!("unexpected tmux pane metadata {output:?}").into());
        }
        let parse = |index: usize, name: &str| {
            fields[index]
                .parse::<u16>()
                .map_err(|error| format!("invalid {name} {:?}: {error}", fields[index]))
        };
        let history_size = fields[0]
            .parse::<usize>()
            .map_err(|error| format!("invalid history_size {:?}: {error}", fields[0]))?;
        let history_limit = fields[1]
            .parse::<usize>()
            .map_err(|error| format!("invalid history_limit {:?}: {error}", fields[1]))?;
        let geometry = (parse(2, "pane_width")?, parse(3, "pane_height")?);
        let cursor = (parse(4, "cursor_x")?, parse(5, "cursor_y")?);
        let cursor_visible = match fields[6] {
            "0" => false,
            "1" => true,
            value => return Err(format!("invalid tmux cursor flag {value:?}").into()),
        };
        let history = if history_size == 0 {
            Vec::new()
        } else {
            self.capture_rows(&format!("-{history_size}"), "-1", geometry.0)?
        };
        if history.len() != history_size {
            return Err(CaptureStateError::TransientInconsistency(format!(
                "capture-pane returned {} history rows while history_size is {history_size} at {}x{}",
                history.len(),
                geometry.0,
                geometry.1
            )));
        }
        let screen =
            self.capture_rows("0", &geometry.1.saturating_sub(1).to_string(), geometry.0)?;
        if screen.len() != geometry.1 as usize {
            return Err(CaptureStateError::TransientInconsistency(format!(
                "capture-pane returned {} visible rows for height {} at width {}",
                screen.len(),
                geometry.1,
                geometry.0
            )));
        }
        let captured_text = history
            .iter()
            .chain(&screen)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        self.reject_application_failure(&captured_text);
        Ok(TmuxAppState {
            history,
            screen,
            cursor,
            cursor_visible,
            history_size,
            history_limit,
            geometry,
        })
    }

    pub fn capture_state_until(
        &self,
        timeout: Duration,
        ready: impl Fn(&TmuxAppState) -> bool,
    ) -> Result<TmuxAppState, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let state = self.capture_state()?;
            if ready(&state) {
                return Ok(state);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "tmux application state did not reach the requested state within {timeout:?}:\n{state:?}"
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Wait until a structured state has reached `ready` and then remained
    /// identical for four polls at the shared tmux polling interval.
    pub fn capture_state_when_stable(
        &self,
        timeout: Duration,
        ready: impl Fn(&TmuxAppState) -> bool,
    ) -> Result<TmuxAppState, String> {
        capture_stable_state(timeout, POLL_INTERVAL, || self.capture_state_inner(), ready)
    }

    fn capture_rows(&self, start: &str, end: &str, width: u16) -> Result<Vec<String>, String> {
        let output = self.run_checked(&[
            "capture-pane",
            "-p",
            "-N",
            "-t",
            &self.pane,
            "-S",
            start,
            "-E",
            end,
        ])?;
        let output = String::from_utf8(output.stdout)
            .map_err(|error| format!("tmux capture-pane output was not UTF-8: {error}"))?;
        Ok(output
            .lines()
            .map(|row| {
                let mut row = row.strip_suffix('\r').unwrap_or(row).to_string();
                let columns = UnicodeWidthStr::width(row.as_str());
                row.extend(std::iter::repeat_n(
                    ' ',
                    (width as usize).saturating_sub(columns),
                ));
                row
            })
            .collect())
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

    /// Capture once a caller-selected view is stable, while returning the
    /// complete pane. Useful when a live spinner changes unrelated rows during
    /// an otherwise settled report.
    pub fn capture_when_stable_projected(
        &self,
        timeout: Duration,
        ready: impl Fn(&str) -> bool,
        project: impl Fn(&str) -> String,
    ) -> Result<String, String> {
        const STABLE_POLLS: usize = 4;
        let deadline = Instant::now() + timeout;
        let mut last_projection = None;
        let mut repeats = 0usize;
        loop {
            let capture = self.capture_pane(false);
            if ready(&capture) {
                let projection = project(&capture);
                if last_projection.as_ref() == Some(&projection) {
                    repeats += 1;
                    if repeats >= STABLE_POLLS {
                        return Ok(capture);
                    }
                } else {
                    last_projection = Some(projection);
                    repeats = 0;
                }
            } else {
                last_projection = None;
                repeats = 0;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "pane view never settled within {timeout:?} \
                     (ready={}, identical projections={repeats}):\n{capture}",
                    ready(&capture)
                ));
            }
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

    /// Answers the approval prompt that a capture has just shown. A prompt drops
    /// keys for its first half second, and nothing on the screen tells when
    /// that is over.
    pub fn answer_approval(&self, text: &str) -> Result<(), String> {
        self.wait_until_approval_takes_keys();
        self.send_text(text)
    }

    pub fn wait_until_approval_takes_keys(&self) {
        std::thread::sleep(Duration::from_millis(550));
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
    socket: PathBuf,
    pane: String,
    width: u16,
    height: u16,
    history_limit: usize,
    tmux_version: String,
    locale: &'static str,
    fed: bool,
    _root: tempfile::TempDir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxPaneState {
    pub history: Vec<String>,
    pub screen: Vec<String>,
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub history_size: usize,
    pub history_limit: usize,
    pub geometry: (u16, u16),
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TmuxPaneMetadata {
    history_size: usize,
    history_limit: usize,
    geometry: (u16, u16),
    cursor: (u16, u16),
    cursor_visible: bool,
    title: String,
}

impl TmuxProbe {
    /// A detached pane of exactly `width` by `height` cells.
    ///
    /// The geometry is read back and checked rather than assumed: a status line
    /// or a minimum size would otherwise silently shift every row the
    /// measurement is about.
    pub fn start(width: u16, height: u16) -> Result<Self, String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let locale = "C.UTF-8";
        let socket = root.path().join("tmux.sock");
        let version = Command::new("tmux")
            .env("LC_ALL", locale)
            .arg("-V")
            .output()
            .map_err(|error| error.to_string())?;
        if !version.status.success() {
            return Err(format!(
                "tmux -V failed: {}",
                String::from_utf8_lossy(&version.stderr)
            ));
        }
        let mut probe = Self {
            socket,
            pane: String::new(),
            width,
            height,
            history_limit: 10_000,
            tmux_version: String::from_utf8_lossy(&version.stdout).trim().to_string(),
            locale,
            fed: false,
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
        let initial_ids = probe.run_checked(&["list-panes", "-a", "-F", "#{pane_id}"])?;
        let initial_pane = String::from_utf8_lossy(&initial_ids.stdout)
            .trim()
            .to_string();
        if initial_pane.is_empty() {
            return Err("tmux reported no pane for the probe".to_string());
        }
        probe.pane = initial_pane.clone();
        probe.run_checked(&["set-option", "-g", "history-limit", "10000"])?;
        probe.run_checked(&["set-option", "-g", "default-terminal", "screen"])?;
        probe.run_checked(&["set-option", "-g", "status", "off"])?;
        let session = probe.run_checked(&[
            "display-message",
            "-p",
            "-t",
            &initial_pane,
            "#{session_id}",
        ])?;
        let session = String::from_utf8_lossy(&session.stdout).trim().to_string();
        let new_pane = probe.run_checked(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &session,
            "sleep",
            "600",
        ])?;
        probe.pane = String::from_utf8_lossy(&new_pane.stdout).trim().to_string();
        if probe.pane.is_empty() {
            return Err("tmux reported no pane for the conformance window".to_string());
        }
        probe.run_checked(&["kill-window", "-t", &initial_pane])?;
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
        let configured_history_limit = probe.metadata()?.history_limit;
        if configured_history_limit != probe.history_limit {
            return Err(format!(
                "tmux window history-limit is {configured_history_limit}, expected {}",
                probe.history_limit,
            ));
        }
        Ok(probe)
    }

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        Command::new("tmux")
            .env("LC_ALL", self.locale)
            .arg("-S")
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

    fn option(&self, name: &str) -> Result<String, String> {
        let output = self.run_checked(&["show-option", "-g", "-v", name])?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn metadata(&self) -> Result<TmuxPaneMetadata, String> {
        let format = "#{history_size}|#{history_limit}|#{pane_width}|#{pane_height}|#{cursor_x}|#{cursor_y}|#{cursor_flag}|#{pane_title}";
        let output = self.run_checked(&["display-message", "-p", "-t", &self.pane, format])?;
        let output = String::from_utf8(output.stdout)
            .map_err(|error| format!("tmux pane metadata was not UTF-8: {error}"))?;
        let fields = output.trim_end().splitn(8, '|').collect::<Vec<_>>();
        if fields.len() != 8 {
            return Err(format!("unexpected tmux pane metadata {output:?}"));
        }
        let history_size = fields[0]
            .parse::<usize>()
            .map_err(|error| format!("invalid history_size {:?}: {error}", fields[0]))?;
        let history_limit = fields[1]
            .parse::<usize>()
            .map_err(|error| format!("invalid history_limit {:?}: {error}", fields[1]))?;
        let width = fields[2]
            .parse::<u16>()
            .map_err(|error| format!("invalid pane_width {:?}: {error}", fields[2]))?;
        let height = fields[3]
            .parse::<u16>()
            .map_err(|error| format!("invalid pane_height {:?}: {error}", fields[3]))?;
        let cursor_x = fields[4]
            .parse::<u16>()
            .map_err(|error| format!("invalid cursor_x {:?}: {error}", fields[4]))?;
        let cursor_y = fields[5]
            .parse::<u16>()
            .map_err(|error| format!("invalid cursor_y {:?}: {error}", fields[5]))?;
        Ok(TmuxPaneMetadata {
            history_size,
            history_limit,
            geometry: (width, height),
            cursor: (cursor_x, cursor_y),
            cursor_visible: match fields[6] {
                "0" => false,
                "1" => true,
                value => return Err(format!("invalid tmux cursor flag {value:?}")),
            },
            title: fields[7].to_string(),
        })
    }

    fn pad_rows(&self, rows: Vec<String>) -> Vec<String> {
        rows.into_iter()
            .map(|mut row| {
                let columns = UnicodeWidthStr::width(row.as_str());
                row.extend(std::iter::repeat_n(
                    ' ',
                    (self.width as usize).saturating_sub(columns),
                ));
                row
            })
            .collect()
    }

    pub fn diagnostics(&self) -> Result<String, String> {
        let default_terminal = self.option("default-terminal")?;
        let status = self.option("status")?;
        let terminal_overrides = self.option("terminal-overrides")?;
        Ok(format!(
            "tmux={}, geometry={}x{}, history_limit={}, locale={}, default-terminal={default_terminal:?}, status={status:?}, terminal-overrides={terminal_overrides:?}",
            self.tmux_version, self.width, self.height, self.history_limit, self.locale
        ))
    }

    /// Deliver one sequence and wait until tmux parses its trailing OSC title marker.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.fed {
            return Err("a TmuxProbe accepts one sequence; start a fresh probe".to_string());
        }
        self.fed = true;
        let root = self._root.path();
        let token = format!(
            "pluto-probe-{}-{}",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        );
        let mut stream = bytes.to_vec();
        stream.extend_from_slice(format!("\x1b]2;{token}\x07").as_bytes());
        std::fs::write(root.join("bytes"), stream).map_err(|error| error.to_string())?;
        self.run_checked(&["respawn-pane", "-k", "-t", &self.pane, "sh", "-c", &{
            format!(
                "cat {}; exec sleep 600",
                shell_quote_path(&root.join("bytes"))
            )
        }])?;

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let metadata = self.metadata()?;
            if metadata.title == token {
                return Ok(());
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        let last_state = match self.read_state() {
            Ok(state) => format!("{state:?}"),
            Err(error) => format!("unavailable: {error}"),
        };
        Err(format!(
            "tmux did not parse completion marker {token:?}; {}; last state={:?}",
            self.diagnostics()?,
            last_state
        ))
    }

    pub fn state(&self) -> Result<TmuxPaneState, String> {
        self.read_state()
    }

    fn read_state(&self) -> Result<TmuxPaneState, String> {
        let metadata = self.metadata()?;
        if metadata.geometry != (self.width, self.height) {
            return Err(format!(
                "pane resized from {}x{} to {}x{}; {}",
                self.width,
                self.height,
                metadata.geometry.0,
                metadata.geometry.1,
                self.diagnostics()?
            ));
        }
        let history = if metadata.history_size == 0 {
            Vec::new()
        } else {
            self.capture(&format!("-{}", metadata.history_size), "-1")?
        };
        if history.len() != metadata.history_size {
            return Err(format!(
                "capture-pane returned {} history rows while history_size is {}; {}",
                history.len(),
                metadata.history_size,
                self.diagnostics()?
            ));
        }
        let screen = self.capture("0", &(self.height - 1).to_string())?;
        if screen.len() != self.height as usize {
            return Err(format!(
                "capture-pane returned {} visible rows for height {}; {}",
                screen.len(),
                self.height,
                self.diagnostics()?
            ));
        }
        Ok(TmuxPaneState {
            history: self.pad_rows(history),
            screen: self.pad_rows(screen),
            cursor: metadata.cursor,
            cursor_visible: metadata.cursor_visible,
            history_size: metadata.history_size,
            history_limit: metadata.history_limit,
            geometry: metadata.geometry,
            title: metadata.title,
        })
    }

    fn capture(&self, start: &str, end: &str) -> Result<Vec<String>, String> {
        let output = self.run_checked(&[
            "capture-pane",
            "-p",
            "-N",
            "-t",
            &self.pane,
            "-S",
            start,
            "-E",
            end,
        ])?;
        let output = String::from_utf8(output.stdout)
            .map_err(|error| format!("tmux capture-pane output was not UTF-8: {error}"))?;
        Ok(output
            .lines()
            .map(|row| row.strip_suffix('\r').unwrap_or(row).to_string())
            .collect())
    }
}

impl Drop for TmuxProbe {
    fn drop(&mut self) {
        if let Err(error) = self.run_checked(&["kill-server"]) {
            eprintln!(
                "failed to stop tmux probe server {}: {error}",
                self.socket.display()
            );
        }
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn shell_quote_path(path: &Path) -> String {
    shell_quote(&path.display().to_string())
}

#[cfg(test)]
mod stable_capture_tests {
    use super::{CaptureStateError, capture_stable_state};
    use std::collections::VecDeque;
    use std::time::Duration;

    #[test]
    fn transient_capture_restarts_the_stability_count() {
        let mut script = VecDeque::from([
            Ok(7),
            Ok(7),
            Ok(7),
            Ok(7),
            Err(CaptureStateError::TransientInconsistency(
                "capture-pane returned 11 history rows while history_size is 17".to_string(),
            )),
        ]);
        let mut captures = 0;
        let state = capture_stable_state(
            Duration::from_secs(1),
            Duration::ZERO,
            || {
                captures += 1;
                script.pop_front().unwrap_or(Ok(7))
            },
            |_| true,
        )
        .expect("a transient inconsistent capture should be retried");

        assert_eq!(state, 7);
        assert_eq!(
            captures, 10,
            "the post-error state needs four stable repeats"
        );
    }

    #[test]
    fn inconsistent_capture_at_deadline_fails_with_the_row_diagnostic() {
        let mut captures = 0;
        let error = capture_stable_state::<usize>(
            Duration::ZERO,
            Duration::ZERO,
            || {
                captures += 1;
                if captures == 1 {
                    Err(CaptureStateError::TransientInconsistency(
                        "capture-pane returned 11 history rows while history_size is 17 at 56x10"
                            .to_string(),
                    ))
                } else {
                    Err(CaptureStateError::Fatal(
                        "capture polling did not honor its deadline".to_string(),
                    ))
                }
            },
            |_| true,
        )
        .expect_err("row-count disagreement at the deadline should fail");

        assert_eq!(captures, 1, "zero timeout permits only the initial capture");
        assert!(error.contains("latest capture inconsistent"), "{error}");
        assert!(
            error.contains("11 history rows while history_size is 17"),
            "{error}"
        );
    }

    #[test]
    fn fatal_capture_errors_are_not_retried() {
        let mut captures = 0;
        let error = capture_stable_state::<usize>(
            Duration::from_secs(1),
            Duration::ZERO,
            || {
                captures += 1;
                Err(CaptureStateError::Fatal("tmux command failed".to_string()))
            },
            |_| true,
        )
        .expect_err("a fatal tmux command error should propagate");

        assert_eq!(captures, 1);
        assert_eq!(error, "tmux command failed");
    }
}
