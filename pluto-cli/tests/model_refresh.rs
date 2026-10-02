#![cfg(unix)]

pub mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TIMEOUT: Duration = Duration::from_secs(15);
fn wait(session: &TmuxSession, ready: impl Fn(&str) -> bool) -> String {
    let pane = session.capture_until(TIMEOUT, &ready);
    assert!(
        ready(&pane),
        "terminal did not reach the required state:\n{pane}"
    );
    pane
}

const SECRET: &str = "refresh-stored-credential-sentinel";

fn home(endpoint: &str) -> IsolatedHome {
    let home = IsolatedHome::with_config(&format!(
        r#"default_model = "test/old"
[model_catalog]
auto_refresh = false
metadata_enrichment = false
[agent]
active_provider = "test"
[providers.test]
base_url = "{endpoint}/v1"
model = "old"
type = "openai"
[providers.broken]
base_url = "{endpoint}/unsupported"
model = "old"
type = "openai"
api_key = "fixture"
[models."test/old"]
provider = "test"
model = "old"
supports_tools = true
max_context_size = 200000
"#
    ));
    std::fs::write(
        home.path().join(".pluto/credentials.toml"),
        format!("[providers]\ntest = {SECRET:?}\n"),
    )
    .unwrap();
    home
}

async fn discovery(server: &MockServer, delay: Duration) {
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", format!("Bearer {SECRET}")))
        .respond_with(ResponseTemplate::new(200).set_delay(delay).set_body_json(serde_json::json!({
            "data": [{"id":"new", "name":"New discovered model", "supported_parameters":["tools"]}]
        })))
        .mount(server).await;
}

fn command(home: &IsolatedHome, workspace: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pluto"));
    command
        .current_dir(workspace)
        .env("HOME", home.path())
        .env_remove("PLUTO_UI_EXPERIMENTS");
    command
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_uses_stored_credentials_saves_partial_success_and_is_read_by_another_process() {
    let server = MockServer::start().await;
    discovery(&server, Duration::ZERO).await;
    let home = home(&server.uri());
    let workspace = tempfile::tempdir().unwrap();
    let output = command(&home, workspace.path())
        .args(["models", "sync"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("test: Updated just now"),
        "{stdout}\n{stderr}"
    );
    assert!(stdout.contains("discovery unsupported"), "{stdout}");
    assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET));
    let cache = pluto_engine::models::load(home.path().join(".pluto/models.toml"));
    assert!(cache.providers["test"].contains_key("new"));
    let read = command(&home, workspace.path())
        .args(["models", "list"])
        .output()
        .unwrap();
    assert!(read.status.success());
    assert!(String::from_utf8_lossy(&read.stdout).contains("test/new"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picker_ctrl_r_survives_escape_and_publishes_a_model_that_receives_a_request() {
    if !require_tmux("live model refresh") {
        return;
    }
    let server = MockServer::start().await;
    discovery(&server, Duration::from_millis(800)).await;
    Mock::given(method("POST")).and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream")
            .set_body_string("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"fresh model answered\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"))
        .mount(&server).await;
    let home = home(&server.uri());
    let original = std::fs::read(home.path().join(".pluto/config.toml")).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec![],
            workspace: workspace.path(),
            width: 120,
            height: 35,
            linger_after_exit: false,
        },
    )
    .unwrap();
    wait(&session, |p| p.contains("│ ❯"));
    session.send_text("/model").unwrap();
    session.send_enter().unwrap();
    wait(&session, |p| p.contains("Select a model"));
    session.send_key("C-r").unwrap();
    // The in-flight state now rides the provider-tab row rather than owning a
    // line of its own, so this waits on that text, not on the old line.
    wait(&session, |p| p.contains("refreshing…"));
    session.send_escape().unwrap();
    let pane = wait(&session, |p| {
        p.contains("test: Updated just now") && p.contains("broken: refresh failed")
    });
    assert!(
        !pane.contains("Select a model"),
        "completion reopened picker:\n{pane}"
    );
    assert_eq!(
        original,
        std::fs::read(home.path().join(".pluto/config.toml")).unwrap()
    );
    session.send_text("/model save test/new").unwrap();
    session.send_enter().unwrap();
    wait(&session, |p| p.contains("test/new") && p.contains("│ ❯"));
    session.send_text("use the newly discovered model").unwrap();
    session.send_enter().unwrap();
    wait(&session, |p| {
        p.contains("fresh model answered") && p.contains("│ ❯")
    });
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|r| r.method == "POST")
        .expect("real inference request");
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], "new");
    let read = command(&home, workspace.path())
        .args(["models", "list"])
        .output()
        .unwrap();
    assert!(read.status.success());
    assert!(String::from_utf8_lossy(&read.stdout).contains("test/new"));
    session.send_ctrl_c().unwrap();
    wait(&session, |p| p.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_removing_active_model_waits_for_the_multistep_turn_boundary() {
    if !require_tmux("refresh at turn boundary") {
        return;
    }
    let server = MockServer::start().await;
    discovery(&server, Duration::ZERO).await;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    Mock::given(method("POST")).and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let delta = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                serde_json::json!({"tool_calls":[{"index":0,"id":"refresh-wait","type":"function","function":{
                    "name":"bash","arguments":serde_json::json!({"command":"while [ ! -f release-refresh ]; do sleep 0.04; done", "execution":"host"}).to_string()
                }}]})
            } else { serde_json::json!({"content":"original model finished its turn"}) };
            let finish = if delta.get("tool_calls").is_some() { "tool_calls" } else { "stop" };
            let chunk = serde_json::json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ResponseTemplate::new(200).insert_header("content-type","text/event-stream")
                .set_body_string(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        }).mount(&server).await;
    let home = home(&server.uri());
    let config_path = home.path().join(".pluto/config.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, config.split("[models.").next().unwrap()).unwrap();
    let mut cache = pluto_engine::models::ModelsFile::default();
    cache.providers.entry("test".into()).or_default().insert(
        "old".into(),
        pluto_engine::models::CachedModel {
            tool_support: pluto_engine::config::CapabilityEvidence::Supported,
            max_context_size: Some(200000),
            ..Default::default()
        },
    );
    pluto_engine::models::store(home.path().join(".pluto/models.toml"), &cache).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--yolo".into()],
            workspace: workspace.path(),
            width: 140,
            height: 40,
            linger_after_exit: false,
        },
    )
    .unwrap();
    wait(&session, |p| p.contains("│ ❯"));
    session.send_text("start a multi-step turn").unwrap();
    session.send_enter().unwrap();
    wait(&session, |p| p.contains("release-refresh"));
    session.send_text("/model refresh test").unwrap();
    session.send_enter().unwrap();
    wait(&session, |p| {
        p.contains("Refresh complete; applying after this turn")
    });
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let committed = pluto_engine::models::load(session.home().join(".pluto/models.toml"));
    assert!(committed.providers["test"].contains_key("new"));
    assert!(!committed.providers["test"].contains_key("old"));
    session.send_text("/model").unwrap();
    session.send_enter().unwrap();
    let before = wait(&session, |p| p.contains("Select a model"));
    assert!(
        !before.contains("No longer listed"),
        "catalog published during turn:\n{before}"
    );
    std::fs::write(workspace.path().join("release-refresh"), "continue").unwrap();
    let after = wait(&session, |p| p.contains("No longer listed"));
    assert!(
        after.contains("original model finished its turn"),
        "{after}"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let requests = server.received_requests().await.unwrap();
    for request in requests.iter().filter(|r| r.method == "POST") {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], "old");
    }
    session.send_escape().unwrap();
    session.send_ctrl_c().unwrap();
    wait(&session, |p| p.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_sync_processes_merge_only_their_provider_slices() {
    let server = MockServer::start().await;
    discovery(&server, Duration::from_millis(100)).await;
    Mock::given(method("GET"))
        .and(path("/unsupported/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(100))
                .set_body_json(
                    serde_json::json!({"data":[{"id":"sibling","supported_parameters":["tools"]}]}),
                ),
        )
        .mount(&server)
        .await;
    let home = home(&server.uri());
    let workspace = tempfile::tempdir().unwrap();
    let mut first = command(&home, workspace.path());
    first.args(["models", "sync", "--provider", "test"]);
    let mut second = command(&home, workspace.path());
    second.args(["models", "sync", "--provider", "broken"]);
    let (first, second) = tokio::join!(
        tokio::task::spawn_blocking(move || first.output().unwrap()),
        tokio::task::spawn_blocking(move || second.output().unwrap())
    );
    for output in [first.unwrap(), second.unwrap()] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let cache = pluto_engine::models::load(home.path().join(".pluto/models.toml"));
    assert!(cache.providers["test"].contains_key("new"));
    assert!(cache.providers["broken"].contains_key("sibling"));
    assert_eq!(cache.provider_checked_at.len(), 2);
    assert_eq!(cache.next_refresh_order, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripted_mock_mode_does_not_probe_its_placeholder_provider_endpoint() {
    if !require_tmux("scripted mock catalog refresh") {
        return;
    }
    let home = IsolatedHome::with_config(
        r#"default_model = "mock/mock"

[agent]
active_provider = "mock"

[models."mock/mock"]
model = "mock"
provider = "mock"
supports_tools = true
max_context_size = 200000

[providers.mock]
base_url = "http://127.0.0.1:1/v1"
model = "mock"
type = "openai"
"#,
    );
    let workspace = tempfile::tempdir().unwrap();
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock".into()],
            workspace: workspace.path(),
            width: 120,
            height: 35,
            linger_after_exit: false,
        },
    )
    .unwrap();

    let ready = session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        ready.contains("│ ❯"),
        "mock session did not start:\n{ready}"
    );
    session.send_text("/model").unwrap();
    session.send_enter().unwrap();
    let picker = session.capture_until(TIMEOUT, |pane| pane.contains("Select a model"));
    assert!(
        picker.contains("Select a model"),
        "picker did not open:\n{picker}"
    );
    let after_start = session.capture_until(Duration::from_secs(2), |pane| {
        pane.contains("refresh failed") || pane.contains("could not reach the mock model catalog")
    });
    assert!(
        !after_start.contains("refresh failed")
            && !after_start.contains("could not reach the mock model catalog"),
        "scripted mock mode attempted live catalog discovery:\n{after_start}"
    );

    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[test]
fn terminal_launcher_publishes_only_a_complete_exit_receipt() {
    let root = tempfile::tempdir().unwrap();
    let status_path = root.path().join("exit status");
    let ready_path = root.path().join("writer ready");
    let release_path = root.path().join("release writer");
    let spec = LaunchSpec {
        binary: Path::new("/bin/sh"),
        args: vec!["-c".into(), "exit 23".into()],
        workspace: root.path(),
        width: 80,
        height: 24,
        linger_after_exit: false,
    };
    let command = support::tmux_launch_command(root.path(), &spec, "", &status_path);
    // A shell opens the redirected file before calling printf. Pause at that
    // boundary so receipt visibility is checked without racing the writer.
    let script = format!(
        "printf() {{ touch \"$RECEIPT_READY\"; while ! test -e \"$RECEIPT_RELEASE\"; do sleep 0.01; done; command printf \"$@\"; }}; {command}"
    );
    let mut child = Command::new("/bin/sh")
        .args(["-c", &script])
        .env("RECEIPT_READY", &ready_path)
        .env("RECEIPT_RELEASE", &release_path)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !ready_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let writer_ready = ready_path.exists();
    let receipt_visible_before_write = status_path.exists();
    std::fs::write(&release_path, "").unwrap();
    let exit = child.wait().unwrap();
    assert!(
        writer_ready,
        "exit-receipt writer did not reach the barrier"
    );
    assert!(
        !receipt_visible_before_write,
        "the launcher exposed an incomplete exit receipt"
    );
    assert_eq!(exit.code(), Some(23));
    assert_eq!(std::fs::read_to_string(status_path).unwrap(), "23\n");
}
