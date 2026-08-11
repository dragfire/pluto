#![cfg(unix)]

pub mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_cancels_provider_request_and_permits_another_prompt() {
    if !require_tmux("tmux Escape cancellation regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&mock_server)
        .await;

    let workspace = workspace();
    let base_url = format!("{}/v1", mock_server.uri());
    let session = TmuxSession::start(
        IsolatedHome::openai(&base_url),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto-cli")),
            args: Vec::new(),
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    let initial = session.capture_until(TIMEOUT, |pane| pane.contains("│ ›"));
    assert!(
        initial.contains("│ ›"),
        "editable composer did not appear:\n{initial}"
    );
    session.send_text("first cancellation prompt").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &session).await;

    session.send_escape().unwrap();
    let idle = session.capture_until(TIMEOUT, |pane| {
        pane.contains("first cancellation prompt")
            && pane.contains("│ ›")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
    });
    assert!(
        idle.contains("first cancellation prompt")
            && idle.contains("│ ›")
            && !idle.contains("Thinking")
            && !idle.contains("Cancelling"),
        "cancellation did not restore an editable composer; running={}:\n{idle}",
        session.child_running()
    );

    session
        .send_text("second prompt after cancellation")
        .unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;
    session.send_ctrl_c().unwrap();
    let confirmation =
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    assert!(
        confirmation.contains("Press Ctrl+C again to exit"),
        "exit confirmation did not appear:\n{confirmation}"
    );
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_ctrl_c_exits_cleanly() {
    if !require_tmux("tmux double Ctrl-C regression") {
        return;
    }
    let workspace = workspace();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/resize-reflow.jsonl");
    let session = TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto-cli")),
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");
    let started = session.capture_until(TIMEOUT, |pane| pane.contains("Inspect the repository"));
    assert!(
        started.contains("Inspect the repository"),
        "stable frame did not appear:\n{started}"
    );

    session.send_ctrl_c().unwrap();
    let confirmation =
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    assert!(
        confirmation.contains("Press Ctrl+C again to exit"),
        "exit confirmation did not appear:\n{confirmation}"
    );
    assert!(
        !session.exit_status_exists(),
        "Pluto exited after only one Ctrl-C"
    );
    assert!(
        session.child_running(),
        "Pluto child is not running after one Ctrl-C"
    );

    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

async fn wait_for_request_count(server: &MockServer, expected: usize, session: &TmuxSession) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let requests = server.received_requests().await.unwrap_or_default();
        let count = requests
            .iter()
            .filter(|request| request.url.path() == "/v1/chat/completions")
            .count();
        if count == expected {
            return;
        }
        assert!(
            count < expected,
            "received {count} requests, expected exactly {expected}"
        );
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for request {expected}; saw {count}; running={}; pane:\n{}",
                session.child_running(),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}
