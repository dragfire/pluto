//! Native-history rebuild regressions, driven through a real terminal.
//!
//! Cemented transcript rows live in the terminal's own scrollback and are
//! emitted exactly once, so every rebuild — a resize reflow, a theme swap —
//! has to purge and replay them. Nothing below the driver can observe whether
//! that actually happened, which is why these tests run tmux.

#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

struct TmuxServer {
    socket: String,
    /// `@n`, the window's own id. Targets are taken from tmux rather than
    /// written as `pluto:0`, because a window's *index* depends on the
    /// `base-index` option — a developer with `base-index 1` set has no window
    /// 0, and every `-t pluto:0` here failed with "can't find window: 0".
    window: String,
    /// `%n`, the pane's own id, index-independent for the same reason
    /// (`pane-base-index`).
    pane: String,
}

impl TmuxServer {
    fn start(command: &str) -> Result<Self, String> {
        let socket = format!(
            "pluto-resize-{}-{}",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        );
        let mut server = Self {
            socket,
            window: String::new(),
            pane: String::new(),
        };
        server.run_checked(&[
            "new-session",
            "-d",
            "-s",
            "pluto",
            "-x",
            "100",
            "-y",
            "30",
            command,
        ])?;
        // Ids, not indices: see the field docs. Asked for once, after the
        // session exists, and used for every target from here on.
        let ids = server.run_checked(&[
            "display-message",
            "-p",
            "-t",
            "pluto",
            "#{window_id} #{pane_id}",
        ])?;
        let ids = String::from_utf8_lossy(&ids.stdout);
        let (window, pane) = ids
            .trim()
            .split_once(' ')
            .ok_or_else(|| format!("tmux reported no window/pane id: {ids:?}"))?;
        server.window = window.to_string();
        server.pane = pane.to_string();
        Ok(server)
    }

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            // The socket isolates this server's *state*; `-f` isolates its
            // *configuration*. Without it the run inherits ~/.tmux.conf, and a
            // regression test for pluto's reflow starts depending on whatever
            // the developer happens to have set.
            .arg("-f")
            .arg("/dev/null")
            .args(args)
            .output()
    }

    fn run_checked(&self, args: &[&str]) -> Result<Output, String> {
        let output = self.run(args).map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "tmux {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(output)
    }

    /// The pane's full native history, scrollback included. With `escapes`,
    /// tmux re-emits the SGR sequences it captured, which is the only way to
    /// see what color a row was actually painted in.
    fn capture_pane(&self, escapes: bool) -> String {
        let mut args = vec!["capture-pane", "-p"];
        if escapes {
            args.push("-e");
        }
        args.extend_from_slice(&["-t", &self.pane, "-S", "-10000"]);
        let output = self
            .run_checked(&args)
            .expect("capture tmux native history");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn capture(&self) -> String {
        self.capture_pane(false)
    }

    /// Capture until `settled` accepts what it sees, or `timeout` elapses.
    ///
    /// Returns the last capture either way. A timeout therefore falls through
    /// to the caller's own assertions, which say what was actually wrong with
    /// the frame — a bare "timed out" would describe nothing.
    fn capture_until(&self, timeout: Duration, settled: impl Fn(&str) -> bool) -> String {
        self.capture_pane_until(false, timeout, settled)
    }

    fn capture_pane_until(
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
}

/// How often [`TmuxServer::capture_until`] re-reads the pane. Short enough that
/// the settled frame is caught promptly, long enough that polling is not itself
/// a load on the machine running the test.
const POLL_INTERVAL: Duration = Duration::from_millis(40);

/// Lines of the first turn, each of which must appear exactly once. Losing one
/// means a rebuild dropped history; seeing one twice means a rebuild appended
/// instead of replacing.
const TURN_ONE: [&str; 4] = [
    "Inspect the repository and summarize the architecture",
    "I will inspect the workspace structure first.",
    "The workspace contains a CLI and an",
    "The UI is driven by a value-based screen model",
];

/// Whether every box border in `capture` is closed on the line that opens it.
///
/// A half-drawn border is the signature of a frame captured mid-rebuild, at an
/// intermediate width. The turn rail's `╭─ n calls` header is deliberately
/// unclosed and is not a border, so it is excluded — a run of dashes is what
/// distinguishes the input box from the rail.
fn borders_balanced(capture: &str) -> bool {
    capture
        .lines()
        .filter(|line| !line.trim_start().starts_with("╭─ "))
        .all(|line| {
            line.contains('╭') == line.contains('╮') && line.contains('╰') == line.contains('╯')
        })
}

impl Drop for TmuxServer {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
    }
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

#[test]
fn rapid_resize_while_streaming_rebuilds_native_tmux_history() {
    if !tmux_available() {
        eprintln!("skipping tmux resize regression: tmux is unavailable");
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto-cli"));
    // A fixture of its own, whose last line sits ten minutes out so playback
    // never reaches the `Quit` that `play_automated` sends when a timeline
    // runs dry. `complex.jsonl` quits at 1850 ms — once pluto exits, the
    // alternate screen goes with it and the capture is empty, so this test
    // used to be racing a shutdown it could not see.
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    // Reflow behavior must not depend on the developer's persisted layout or
    // history-row cap. The other tmux scenarios already isolate HOME because
    // they mutate config; this read-only scenario needs the same isolation so
    // its transcript-content assertions remain deterministic.
    let home = IsolatedHome::new();
    let command = format!(
        "cd {} && HOME={} {} --mock-playback {}; pluto_status=$?; sleep 3; exit $pluto_status",
        shell_quote(workspace),
        shell_quote(home.path()),
        shell_quote(binary),
        shell_quote(&fixture),
    );
    let server = TmuxServer::start(&command).expect("start isolated tmux server");

    // Wait on the app, not the clock. Under a parallel workspace run, process
    // start and every tmux round trip stretch far enough that a fixed sleep
    // began the resizes before the first frame existed.
    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[0])
    });
    assert!(
        started.contains(TURN_ONE[0]),
        "pluto never rendered its first frame:\n{started}"
    );

    for (width, height) in [(44, 12), (96, 28), (38, 10), (110, 20), (52, 14), (88, 24)] {
        // A detached one-pane tmux window has no sibling pane from which
        // `resize-pane` can take cells, so resize the owning window first.
        // The explicit pane resize remains the operation under test.
        server
            .run_checked(&[
                "resize-window",
                "-t",
                &server.window,
                "-x",
                &width.to_string(),
                "-y",
                &height.to_string(),
            ])
            .expect("resize tmux window");
        server
            .run_checked(&[
                "resize-pane",
                "-t",
                &server.pane,
                "-x",
                &width.to_string(),
                "-y",
                &height.to_string(),
            ])
            .expect("resize tmux pane");
        std::thread::sleep(Duration::from_millis(55));
    }

    // Poll for the settled frame rather than guessing when it arrives: the
    // last resize is followed by a rebuild and a settled-size recheck, and how
    // long those take is exactly what varies with machine load.
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        TURN_ONE.iter().all(|line| occurrences(capture, line) == 1)
            && occurrences(capture, "transcript  ctx") == 1
            && borders_balanced(capture)
    });

    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&capture, unique),
            1,
            "{unique:?} was lost or duplicated after resize:\n{capture}"
        );
    }
    assert_eq!(
        occurrences(&capture, "transcript  ctx"),
        1,
        "expected one live status footer:\n{capture}"
    );
    assert!(
        borders_balanced(&capture),
        "partial border from an intermediate width:\n{capture}"
    );
}

/// Whether tmux is usable here; both tests skip rather than fail without it.
fn tmux_available() -> bool {
    matches!(
        Command::new("tmux").arg("-V").output(),
        Ok(output) if output.status.success()
    )
}

/// A `HOME` of its own, holding the minimum config `bootstrap::run` demands.
///
/// `/theme` persists the chosen theme to `~/.pluto/config.toml`. Run against
/// the real `HOME`, this test would rewrite the developer's own settings, so
/// it brings a home directory with it.
struct IsolatedHome {
    root: tempfile::TempDir,
}

impl IsolatedHome {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp home");
        let pluto = root.path().join(".pluto");
        std::fs::create_dir_all(&pluto).expect("temp ~/.pluto");
        std::fs::write(
            pluto.join("config.toml"),
            r#"default_model = "mock/mock"

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 200000
model = "mock"
provider = "mock"

[models."mock/alternate"]
max_context_size = 200000
model = "alternate"
provider = "mock"

[providers.mock]
api_key_env = "DUMMY_KEY"
base_url = "http://localhost:1/v1"
model = "mock"
type = "openai"
"#,
        )
        .expect("temp config");
        Self { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }
}

/// The SGR foreground sequence tmux reports for a theme role, e.g.
/// `38;2;149;127;184`. Read from the shipped asset rather than written as a
/// literal, so correcting a palette does not silently invalidate this test.
fn role_sequence(
    slug: &str,
    role: fn(&pluto_cli::theme::Theme) -> crossterm::style::Color,
) -> String {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let catalog = pluto_cli::theme::ThemeCatalog::load(workspace);
    let loaded = catalog
        .resolve(pluto_cli::theme::ThemeSelection::Bundled(slug.into()))
        .unwrap_or_else(|error| panic!("bundled theme {slug} must resolve: {error}"));
    let crossterm::style::Color::Rgb { r, g, b } = role(&loaded.theme) else {
        panic!("theme assets are always 24-bit colors");
    };
    format!("38;2;{r};{g};{b}")
}

/// `/theme` must recolor the transcript already in scrollback, not just the
/// live region and chrome. Cement is emit-once, so the switch only lands if
/// `ActiveRenderer::set_theme` schedules the reflow that purges and replays it.
#[test]
fn theme_switch_repaints_cemented_native_history() {
    if !tmux_available() {
        eprintln!("skipping tmux theme regression: tmux is unavailable");
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto-cli"));
    // The same never-quitting fixture the resize test uses: playback must
    // outlive the switch, or the alternate screen goes with the process.
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    let home = IsolatedHome::new();
    // Themes resolve relative to the working directory, so the workspace root
    // is not incidental here — from anywhere else the catalog is empty and
    // every switch is rejected.
    let command = format!(
        "cd {} && HOME={} {} --mock-playback {}; pluto_status=$?; sleep 3; exit $pluto_status",
        shell_quote(workspace),
        shell_quote(home.path()),
        shell_quote(binary),
        shell_quote(&fixture),
    );
    let server = TmuxServer::start(&command).expect("start isolated tmux server");

    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[3])
    });
    assert!(
        started.contains(TURN_ONE[3]),
        "pluto never cemented its first turn:\n{started}"
    );

    let before = server.capture_pane(true);
    let wave = role_sequence("kanagawa-wave", |theme| theme.tool_call);
    let dracula = role_sequence("dracula", |theme| theme.tool_call);
    assert!(
        before.contains(&wave),
        "expected the default palette's tool-call color ({wave}) before the switch"
    );

    server
        .run_checked(&["send-keys", "-t", &server.pane, "/theme dracula", "Enter"])
        .expect("type the theme command");

    let after = server.capture_pane_until(true, Duration::from_secs(10), |capture| {
        capture.contains(&dracula) && !capture.contains(&wave)
    });
    assert!(
        after.contains(&dracula),
        "the tool headline kept its old color after /theme; \
         cemented rows were never repainted:\n{after}"
    );
    assert!(
        !after.contains(&wave),
        "part of the transcript is still painted in the previous palette:\n{after}"
    );

    // A repaint that loses or duplicates history is not a repaint. Compare the
    // text, which the switch must leave exactly as it was.
    let plain = server.capture();
    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&plain, unique),
            1,
            "{unique:?} was lost or duplicated by the theme repaint:\n{plain}"
        );
    }
    assert!(
        borders_balanced(&plain),
        "partial border after the theme repaint:\n{plain}"
    );
}

/// Selecting `/model` closes a multi-row palette and appends a durable event.
/// Those former palette rows must be cleared rather than left as a blank band
/// before the composer.
#[test]
fn model_switch_closes_the_palette_without_a_blank_band() {
    if !tmux_available() {
        eprintln!("skipping tmux model-switch regression: tmux is unavailable");
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto-cli"));
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    let home = IsolatedHome::new();
    let command = format!(
        "cd {} && HOME={} {} --mock-playback {}; pluto_status=$?; sleep 3; exit $pluto_status",
        shell_quote(workspace),
        shell_quote(home.path()),
        shell_quote(binary),
        shell_quote(&fixture),
    );
    let server = TmuxServer::start(&command).expect("start isolated tmux server");
    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[3])
    });
    assert!(
        started.contains(TURN_ONE[3]),
        "pluto did not start:\n{started}"
    );

    server
        .run_checked(&[
            "send-keys",
            "-t",
            &server.pane,
            "/model mock/alternate",
            "Enter",
        ])
        .expect("type model command");
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("Model changed to mock/alternate")
    });
    let lines = capture.lines().collect::<Vec<_>>();
    let update = lines
        .iter()
        .position(|line| line.contains("Model changed to mock/alternate"))
        .expect("model-change record was not rendered");
    let following = lines[update + 1..]
        .iter()
        .position(|line| !line.trim().is_empty())
        .map(|offset| update + 1 + offset)
        .expect("streaming transcript was not rendered after model change");
    assert_eq!(
        following,
        update + 2,
        "the durable model record owns exactly one separator before the live transcript:\n{capture}"
    );
    assert!(lines[update + 1].trim().is_empty());
}
