#![cfg(unix)]

pub mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};
use pluto_engine::history::{History, HistoryEntry, Role};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implement_here_waits_for_acceptance_and_exposes_build_tools() {
    if !require_tmux("tmux plan handoff implement-here coverage") {
        return;
    }
    let server = MockServer::start().await;
    mount_plan_then_reply(&server, "build finished").await;
    let session = start_plan_session(&server).await;

    let pane = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Implementation plan is ready")
    });
    assert!(
        pane.contains("1 Implement in this session"),
        "modal was not routed in the terminal:\n{pane}"
    );
    session.send_text("1").unwrap();
    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("build finished"));
    assert!(
        pane.contains("Agent changed to build"),
        "switch acceptance was not visible:\n{pane}"
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "unexpected provider requests: {requests:?}"
    );
    assert_request_authority(&requests[0], "plan", false);
    assert_request_authority(&requests[1], "build", true);

    let history = History::connect(session.home().join(".pluto/pluto.db"))
        .await
        .unwrap();
    let summary = history
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let entries = history.load_entries(&summary.id).await.unwrap();
    assert!(entries.iter().any(|entry| matches!(
        entry,
        HistoryEntry::AgentTransition { transition }
            if transition.before.agent == "plan" && transition.after.agent == "build"
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        HistoryEntry::Message(message) if message.role == Role::User && message.content == "make a plan"
    )));

    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_session_handoff_starts_build_with_only_the_approved_plan() {
    if !require_tmux("tmux plan handoff fresh-session coverage") {
        return;
    }
    let server = MockServer::start().await;
    mount_plan_then_reply(&server, "new session finished").await;
    let session = start_plan_session(&server).await;

    session.capture_until(TIMEOUT, |pane| {
        pane.contains("Implementation plan is ready")
    });
    session.send_text("2").unwrap();
    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("new session finished"));
    assert!(
        pane.contains("new session finished"),
        "fresh session did not auto-submit:\n{pane}"
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "unexpected provider requests: {requests:?}"
    );
    assert_request_authority(&requests[0], "plan", false);
    assert_request_authority(&requests[1], "build", true);
    let second_body = requests[1].body_json::<serde_json::Value>().unwrap();
    let second_messages = second_body["messages"].as_array().unwrap();
    assert!(second_messages.iter().any(|message| {
        message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("## Implementation Plan"))
    }));

    let history = History::connect(session.home().join(".pluto/pluto.db"))
        .await
        .unwrap();
    let sessions = history.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2, "the old plan session was not preserved");
    let old = sessions
        .iter()
        .find(|summary| summary.opening_prompt == "make a plan")
        .unwrap();
    let fresh = sessions
        .iter()
        .find(|summary| summary.opening_prompt.starts_with("## Implementation Plan"))
        .unwrap();
    assert_ne!(old.id, fresh.id);
    let fresh_entries = history.load_entries(&fresh.id).await.unwrap();
    assert_eq!(
        fresh_entries.len(),
        2,
        "fresh history copied old transcript entries"
    );
    assert!(!fresh_entries.iter().any(|entry| matches!(
        entry,
        HistoryEntry::Message(message) if message.content == "make a plan"
    )));

    exit_cleanly(&session);
}

async fn mount_plan_then_reply(server: &MockServer, follow_up: &'static str) {
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let call = calls.fetch_add(1, Ordering::Relaxed);
            let text = if call == 0 {
                "## Implementation Plan\n\n1. Update the runtime.\n"
            } else {
                follow_up
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(text_reply_sse(text))
        })
        .mount(server)
        .await;
}

async fn start_plan_session(server: &MockServer) -> TmuxSession {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let session = TmuxSession::start(
        IsolatedHome::openai(&format!("{}/v1", server.uri())),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--agent".into(), "plan".into()],
            workspace: package.parent().unwrap(),
            width: 110,
            height: 32,
            linger_after_exit: true,
        },
    )
    .expect("start the plan session");
    session.capture_until(TIMEOUT, |pane| pane.contains("│ ›"));
    session.send_text("make a plan").unwrap();
    session.send_enter().unwrap();
    session
}

fn assert_request_authority(request: &wiremock::Request, agent: &str, build_tools: bool) {
    let body = request.body_json::<serde_json::Value>().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let system = messages
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .unwrap();
    assert!(
        system.contains(&format!("Active agent: {agent}")),
        "{system}"
    );
    if build_tools {
        assert!(
            system.contains("write_file"),
            "build request omitted write_file: {system}"
        );
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| { tool["function"]["name"] == "write_file" })
        );
    } else {
        assert!(
            !body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| { tool["function"]["name"] == "write_file" })
        );
    }
}

fn text_reply_sse(text: &str) -> String {
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": "stop"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn exit_cleanly(session: &TmuxSession) {
    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}
