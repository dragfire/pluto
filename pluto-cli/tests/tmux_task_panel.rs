//! The live task panel's terminal-boundary behavior.
//!
//! Two things about the panel are unobservable below the driver, and both are
//! the whole point of the design:
//!
//! - The panel is volatile chrome in `Region::StateBand`. It is painted and
//!   repainted in place and never enters scrollback while the list is live.
//! - When the session ends with an unfinished list, `cement_task_list_on_exit`
//!   writes one snapshot. Whether that snapshot actually reaches the terminal's
//!   scrollback — rather than being painted into chrome the exit then clears —
//!   can only be answered by looking at the pane after the process is gone.
//!
//! A unit test asserting `cement_task_list_on_exit` cemented an item proves the
//! first half and none of the second.

#![cfg(unix)]

pub mod support;

use std::path::Path;
use std::time::Duration;

use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);

/// The in-progress row: the one the panel must keep visible, and the one the
/// cemented snapshot must carry out to scrollback.
const CURRENT_ITEM: &str = "render the panel";

fn start(workspace: &Path) -> TmuxSession {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/task-panel.jsonl");
    TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            // The pane has to outlive the process: the assertion is about what
            // the exit left behind, not about what was on screen before it.
            linger_after_exit: true,
        },
    )
    .expect("launch Pluto in tmux")
}

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// An unfinished list is cemented on the way out, and the rows survive the
/// process. Without the exit hook the panel is volatile chrome and the
/// successful `update_plan` calls are hidden, so the plan would leave no trace
/// anywhere — which is the failure this test exists to catch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_task_list_reaches_scrollback_when_the_session_ends() {
    if !require_tmux("tmux task panel exit-cementing regression") {
        return;
    }
    let session = start(workspace());

    let live = session.capture_until(TIMEOUT, |pane| pane.contains(CURRENT_ITEM));
    assert!(
        live.contains(CURRENT_ITEM),
        "the task panel never appeared:\n{live}"
    );
    // While live the panel is chrome, so the plan has produced no transcript
    // row: no cemented `Updated plan` headline stands above the composer.
    assert!(
        !live.contains("Updated plan"),
        "a live plan cemented a transcript row:\n{live}"
    );

    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    // The one assertion here that carried no diagnostics: a timeout already
    // reports the pane from inside `wait_for_exit`, but a non-zero exit printed
    // only the two numbers. An intermittent failure of this test on 2026-09-11
    // could not be diagnosed for exactly that reason.
    let status = session.wait_for_exit(TIMEOUT).unwrap();
    assert_eq!(
        status,
        0,
        "Pluto exited {status}; pane:\n{}",
        session.capture()
    );

    let after = session.capture();
    assert!(
        after.contains("Updated plan"),
        "the exit cemented no task-list snapshot:\n{after}"
    );
    assert!(
        after.contains(CURRENT_ITEM),
        "the cemented snapshot lost the in-progress item:\n{after}"
    );
}
