#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(40);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_stdio_process_keeps_stdout_protocol_only_and_shuts_down_cleanly() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello from the process\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                )),
        )
        .mount(&mock_server)
        .await;

    let home = tempfile::tempdir().expect("create isolated home");
    let pluto_home = home.path().join(".pluto");
    std::fs::create_dir_all(&pluto_home).expect("create isolated .pluto");
    std::fs::write(
        pluto_home.join("config.toml"),
        format!(
            r#"default_model = "mock/mock"

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 200000
supports_tools = true
model = "mock"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{}"
model = "mock"
type = "openai"
"#,
            mock_server.uri()
        ),
    )
    .expect("write isolated config");
    let workspace = tempfile::tempdir().expect("create workspace");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pluto"))
        .arg("acp")
        .arg("--verbose")
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .env_remove("PLUTO_UI_EXPERIMENTS")
        .env("PLUTO_TEST_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch pluto acp");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout);

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {}
            }
        }),
    );
    let initialize = read_response(&mut stdout, 1);
    assert_eq!(initialize["id"], 1);
    assert_eq!(initialize["result"]["protocolVersion"], 1);
    assert_eq!(
        initialize["result"]["agentCapabilities"]["loadSession"],
        true
    );

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {
                "cwd": workspace.path().to_str().expect("workspace is UTF-8"),
                "mcpServers": [],
                "additionalDirectories": []
            }
        }),
    );
    let new_session = read_response(&mut stdout, 2);
    assert_eq!(new_session["id"], 2);
    let session_id = new_session["result"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_string();

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "say hello"}]
            }
        }),
    );
    let prompt = read_response(&mut stdout, 3);
    assert_eq!(prompt["id"], 3);
    assert!(prompt.get("error").is_none(), "prompt failed: {prompt}");
    assert_eq!(prompt["result"]["stopReason"], "end_turn");

    drop(stdin);
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("poll pluto acp") {
            assert!(status.success(), "pluto acp exited with {status}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pluto acp did not exit after stdin closed"
        );
        std::thread::sleep(POLL_INTERVAL);
    }

    let mut trailing = String::new();
    stdout
        .read_to_string(&mut trailing)
        .expect("read trailing ACP output");
    for line in trailing.lines().filter(|line| !line.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|error| {
            panic!("stdout contained non-JSON ACP output: {error}: {line}")
        });
        assert_eq!(
            value["jsonrpc"], "2.0",
            "stdout contained a non-ACP JSON value"
        );
    }
}

fn write_request(stdin: &mut impl Write, request: serde_json::Value) {
    serde_json::to_writer(&mut *stdin, &request).expect("serialize ACP request");
    stdin.write_all(b"\n").expect("write ACP request");
    stdin.flush().expect("flush ACP request");
}

fn read_response(stdout: &mut impl BufRead, id: u64) -> serde_json::Value {
    loop {
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read ACP response");
        assert!(
            !line.is_empty(),
            "pluto acp closed stdout before responding"
        );
        let value: serde_json::Value =
            serde_json::from_str(line.trim_end()).expect("parse ACP response");
        assert_eq!(value["jsonrpc"], "2.0", "stdout contained non-ACP JSON");
        if value["id"].as_u64() == Some(id) {
            return value;
        }
    }
}
