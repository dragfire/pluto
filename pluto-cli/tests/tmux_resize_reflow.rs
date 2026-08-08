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

    /// The pane's full native history, scrollback included.
    fn capture(&self) -> String {
        let output = self
            .run_checked(&["capture-pane", "-p", "-t", &self.pane, "-S", "-10000"])
            .expect("capture tmux native history");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Capture until `settled` accepts what it sees, or `timeout` elapses.
    ///
    /// Returns the last capture either way. A timeout therefore falls through
    /// to the caller's own assertions, which say what was actually wrong with
    /// the frame — a bare "timed out" would describe nothing.
    fn capture_until(&self, timeout: Duration, settled: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let capture = self.capture();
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
    if !matches!(
        Command::new("tmux").arg("-V").output(),
        Ok(output) if output.status.success()
    ) {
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
    let command = format!(
        "cd {} && {} --mock-playback {}; pluto_status=$?; sleep 3; exit $pluto_status",
        shell_quote(workspace),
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
