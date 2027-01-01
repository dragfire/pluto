#![cfg(unix)]

pub mod support;

#[path = "support/mock_llm.rs"]
mod mock_llm;

use mock_llm::{MockLlm, Turn};
use std::path::Path;
use std::time::{Duration, Instant};
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);

fn raw_until(session: &TmuxSession, path: &Path, expected: &str) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let bytes = std::fs::read(path).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.contains(expected) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "missing raw report {expected:?}; raw={text:?}\npane={}\nrunning={}",
            session.capture(),
            session.child_running()
        );
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tmux_program_status_tracks_real_approval_keys_and_clears_on_quit() {
    if !require_tmux("raw program status and approval keys") {
        return;
    }
    let mock = MockLlm::serving(&[
        Turn::text("Requesting approval").calling(
            "bash",
            "host-call",
            serde_json::json!({"command": "printf STATUS_TOOL_EXECUTED", "execution": "host"}),
        ),
        Turn::text("STATUS_TURN_DONE"),
    ]);
    let home = IsolatedHome::openai(&mock.api_base_url());
    let workspace = home.path().to_path_buf();
    let raw = workspace.join("raw-output");
    let session = TmuxSession::start_recording(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: &workspace,
            width: 120,
            height: 35,
            linger_after_exit: true,
        },
        &raw,
    )
    .expect("start recording before Pluto");
    raw_until(&session, &raw, "\x1b]7501;state=idle:app=pluto:");
    let initial = session.capture_until(TIMEOUT, |text| text.contains("│ ❯"));
    assert!(initial.contains("│ ❯"), "{initial}");
    assert!(mock.conversation_requests().is_empty());
    session
        .send_text("perform the approved host action")
        .unwrap();
    session.send_enter().unwrap();
    raw_until(
        &session,
        &raw,
        "\x1b]7501;state=blocked:kind=permission:app=pluto:",
    );
    assert_eq!(mock.conversation_requests().len(), 1);
    assert!(!session.capture().contains("STATUS_TURN_DONE"));
    session.answer_approval("y").unwrap();
    raw_until(&session, &raw, "\x1b]7501;state=done:app=pluto:");
    let done = session.capture_until(TIMEOUT, |text| {
        text.contains("STATUS_TURN_DONE") && !text.contains("Thinking")
    });
    assert!(
        done.contains("STATUS_TURN_DONE") && done.contains("│ ❯"),
        "{done}"
    );
    let requests = mock.conversation_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        serde_json::to_string(&requests[1])
            .unwrap()
            .contains("STATUS_TOOL_EXECUTED")
    );
    session.send_text("/quit").unwrap();
    session.send_enter().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
    let bytes = raw_until(&session, &raw, "\x1b]7501;state=clear:app=pluto\x1b\\");
    let states: Vec<_> = bytes
        .split("\x1b]7501;")
        .skip(1)
        .map(|report| report.split(':').next().unwrap())
        .collect();
    assert_eq!(
        states,
        [
            "state=idle",
            "state=working",
            "state=blocked",
            "state=working",
            "state=done",
            "state=clear"
        ]
    );
    let history = pluto_engine::history::History::connect(workspace.join(".pluto/pluto.db"))
        .await
        .unwrap();
    let sessions = history.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);
    let entries = history.load_entries(&sessions[0].id).await.unwrap();
    let durable = serde_json::to_string(&entries).unwrap();
    assert!(
        durable.contains("STATUS_TURN_DONE") && durable.contains("STATUS_TOOL_EXECUTED"),
        "{durable}"
    );
    assert_eq!(mock.conversation_requests().len(), 2);
}

#[test]
fn tmux_program_status_clears_on_sigterm_without_servers() {
    if !require_tmux("program status cleanup on SIGTERM") {
        return;
    }
    let binary = env!("CARGO_BIN_EXE_pluto").replace('\'', "'\\''");
    let home = IsolatedHome::mock_playback().with_home_file(
        "launch-pluto",
        &format!("#!/bin/sh\nprintf '%s' \"$$\" > \"$HOME/pluto.pid\"\nexec '{binary}' --mock\n"),
    );
    let workspace = home.path().to_path_buf();
    let wrapper = workspace.join("launch-pluto");
    let raw = workspace.join("raw-output");
    let session = TmuxSession::start_recording(
        home,
        LaunchSpec {
            binary: Path::new("/bin/sh"),
            args: vec![wrapper.display().to_string()],
            workspace: &workspace,
            width: 120,
            height: 35,
            linger_after_exit: true,
        },
        &raw,
    )
    .unwrap();
    raw_until(&session, &raw, "\x1b]7501;state=idle:app=pluto:");
    let pane = session.capture_until(TIMEOUT, |text| text.contains("│ ❯"));
    assert!(pane.contains("│ ❯"), "{pane}");
    let pid: i32 = std::fs::read_to_string(workspace.join("pluto.pid"))
        .unwrap()
        .parse()
        .unwrap();
    // SAFETY: the isolated wrapper recorded its own PID before execing Pluto.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 128 + libc::SIGTERM);
    let bytes = raw_until(&session, &raw, "\x1b]7501;state=clear:app=pluto\x1b\\");
    assert_eq!(bytes.matches("\x1b]7501;state=clear:").count(), 1);
}
