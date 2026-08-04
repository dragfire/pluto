#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

struct TmuxServer {
    socket: String,
}

impl TmuxServer {
    fn start(command: &str) -> Result<Self, String> {
        let socket = format!(
            "pluto-resize-{}-{}",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        );
        let server = Self { socket };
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
        Ok(server)
    }

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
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
    let fixture = package.join("fixtures/complex.jsonl");
    let command = format!(
        "cd {} && {} --mock-playback {}; pluto_status=$?; sleep 3; exit $pluto_status",
        shell_quote(workspace),
        shell_quote(binary),
        shell_quote(&fixture),
    );
    let server = TmuxServer::start(&command).expect("start isolated tmux server");

    std::thread::sleep(Duration::from_millis(180));
    for (width, height) in [(44, 12), (96, 28), (38, 10), (110, 20), (52, 14), (88, 24)] {
        // A detached one-pane tmux window has no sibling pane from which
        // `resize-pane` can take cells, so resize the owning window first.
        // The explicit pane resize remains the operation under test.
        server
            .run_checked(&[
                "resize-window",
                "-t",
                "pluto:0",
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
                "pluto:0.0",
                "-x",
                &width.to_string(),
                "-y",
                &height.to_string(),
            ])
            .expect("resize tmux pane");
        std::thread::sleep(Duration::from_millis(55));
    }

    // The first turn completes at 1020 ms. Capture after both the trailing
    // rebuild and its settled-size recheck, but before the second prompt.
    std::thread::sleep(Duration::from_millis(760));
    let output = server
        .run_checked(&["capture-pane", "-p", "-t", "pluto:0.0", "-S", "-10000"])
        .expect("capture tmux native history");
    let capture = String::from_utf8_lossy(&output.stdout);

    for unique in [
        "Inspect the repository and summarize the architecture",
        "I will inspect the workspace structure first.",
        "The workspace contains a CLI and an",
        "The UI is driven by a value-based screen model",
    ] {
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
    for line in capture.lines() {
        assert_eq!(
            line.contains('╭'),
            line.contains('╮'),
            "partial top border from an intermediate width: {line:?}"
        );
        assert_eq!(
            line.contains('╰'),
            line.contains('╯'),
            "partial bottom border from an intermediate width: {line:?}"
        );
    }
}
