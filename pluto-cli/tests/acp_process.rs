#![cfg(unix)]

#[path = "support/mock_llm.rs"]
mod mock_llm;

#[path = "support/access.rs"]
mod access;

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use access::{AccessFixture, PROTECTED_CONTENT, WORKSPACE_CONTENT};
use mock_llm::{MockLlm, Turn};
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

#[test]
fn acp_applies_the_path_policy_and_instructions_and_reports_what_it_skipped() {
    let fixture = AccessFixture::new();
    let mock = MockLlm::serving(&fixture.turns("."));
    let home = tempfile::tempdir().expect("create isolated home");
    std::fs::create_dir_all(home.path().join(".pluto")).expect("create isolated .pluto");
    std::fs::write(
        home.path().join(".pluto/config.toml"),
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

[instructions]
max_file_bytes = 64

{}"#,
            mock.api_base_url(),
            fixture.access_section()
        ),
    )
    .expect("write isolated config");
    std::fs::write(home.path().join("AGENTS.md"), "WORKSPACE_RULE_SENTINEL\n").expect("rules");
    std::fs::write(
        home.path().join(".pluto/AGENTS.md"),
        "global rule\n".repeat(20),
    )
    .expect("global rules");
    std::fs::create_dir_all(home.path().join(".pluto/skills/broken")).expect("skill directory");
    std::fs::write(
        home.path().join(".pluto/skills/broken/SKILL.md"),
        "SKILL_SENTINEL\n",
    )
    .expect("broken skill");
    std::fs::write(home.path().join(".pluto/token.txt"), PROTECTED_CONTENT).expect("token");
    std::fs::write(home.path().join("notes.md"), WORKSPACE_CONTENT).expect("notes");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pluto"))
        .arg("acp")
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("PLUTO_UI_EXPERIMENTS")
        .env("PLUTO_TEST_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("launch pluto acp");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}}
        }),
    );
    read_response(&mut stdout, 1);
    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": home.path(), "mcpServers": [], "additionalDirectories": []}
        }),
    );
    let (updates, new_session) = read_until_response(&mut stdout, 2);
    let session_id = new_session["result"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_string();
    let missing = fixture.missing_root().display().to_string();
    assert!(
        updates.iter().any(|update| {
            update["method"] == "session/update"
                && update["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|text| {
                        text.contains("skipped read root") && text.contains(&missing)
                    })
        }),
        "the bad root was not reported: {updates:#?}"
    );
    assert!(
        updates.iter().any(|update| {
            update["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| {
                    text.contains("cut instructions ") && text.contains("max_file_bytes")
                })
        }),
        "the cut file was not reported: {updates:#?}"
    );
    assert!(
        updates.iter().any(|update| {
            update["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| {
                    text.contains("skipped skill ")
                        && text.contains("does not start with")
                        && !text.contains("SKILL_SENTINEL")
                })
        }),
        "the broken skill was not reported: {updates:#?}"
    );

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "probe the path policy"}]
            }
        }),
    );
    let prompt = read_response(&mut stdout, 3);
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    fixture.assert_policy_held(&mock.conversation_requests());
    let sent = serde_json::to_string(&mock.conversation_requests()).expect("serialize requests");
    assert!(sent.contains("WORKSPACE_RULE_SENTINEL"), "{sent}");

    drop(stdin);
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while child.try_wait().expect("poll pluto acp").is_none() {
        assert!(
            Instant::now() < deadline,
            "pluto acp did not exit after stdin closed"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[test]
fn acp_reports_a_skill_load_as_a_read_naming_the_skill() {
    let mock = MockLlm::serving(&[
        Turn::text("Loading.").calling("load_skill", "l1", serde_json::json!({"name": "release"})),
        Turn::text("done"),
    ]);
    let home = tempfile::tempdir().expect("create isolated home");
    std::fs::create_dir_all(home.path().join(".pluto/skills/release")).expect("skill directory");
    std::fs::write(
        home.path().join(".pluto/skills/release/SKILL.md"),
        "---\ndescription: cuts a release\n---\nBODY_SENTINEL\n",
    )
    .expect("skill");
    std::fs::write(
        home.path().join(".pluto/config.toml"),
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
            mock.api_base_url()
        ),
    )
    .expect("write isolated config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pluto"))
        .arg("acp")
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("PLUTO_UI_EXPERIMENTS")
        .env("PLUTO_TEST_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("launch pluto acp");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}}
        }),
    );
    read_response(&mut stdout, 1);
    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": home.path(), "mcpServers": [], "additionalDirectories": []}
        }),
    );
    let new_session = read_response(&mut stdout, 2);
    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {
                "sessionId": new_session["result"]["sessionId"],
                "prompt": [{"type": "text", "text": "release it"}]
            }
        }),
    );
    let (updates, prompt) = read_until_response(&mut stdout, 3);
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");

    let of_type = |kind: &str| {
        updates
            .iter()
            .map(|update| &update["params"]["update"])
            .filter(|update| update["sessionUpdate"] == kind)
            .collect::<Vec<_>>()
    };
    let announced = of_type("tool_call");
    assert_eq!(announced.len(), 1, "{updates:#?}");
    assert_eq!(announced[0]["kind"], "read", "{updates:#?}");
    assert_eq!(announced[0]["title"], "load_skill", "{updates:#?}");
    let progress = of_type("tool_call_update");
    assert!(
        progress
            .iter()
            .any(|update| update["rawInput"]["name"] == "release"),
        "{updates:#?}"
    );

    drop(stdin);
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while child.try_wait().expect("poll pluto acp").is_none() {
        assert!(
            Instant::now() < deadline,
            "pluto acp did not exit after stdin closed"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[test]
fn acp_opens_an_oversized_session_and_warns() {
    let mock = MockLlm::serving(&[Turn::text("unreachable")]);
    let home = tempfile::tempdir().expect("create isolated home");
    std::fs::create_dir_all(home.path().join(".pluto")).expect("create isolated .pluto");
    std::fs::write(
        home.path().join(".pluto/config.toml"),
        format!(
            r#"default_model = "mock/mock"

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 8000
supports_tools = true
model = "mock"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{}"
model = "mock"
type = "openai"
"#,
            mock.api_base_url(),
        ),
    )
    .expect("write isolated config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pluto"))
        .arg("acp")
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("PLUTO_UI_EXPERIMENTS")
        .env("PLUTO_TEST_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("launch pluto acp");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}}
        }),
    );
    read_response(&mut stdout, 1);
    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": home.path(), "mcpServers": [], "additionalDirectories": []}
        }),
    );
    let (updates, new_session) = read_until_response(&mut stdout, 2);
    let session_id = new_session["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("no session: {new_session}"))
        .to_string();
    assert!(
        updates.iter().any(|update| {
            update["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| {
                    text.contains("does not fit the estimated model context window")
                        && text.contains("restart the agent")
                })
        }),
        "the oversized selection was not reported: {updates:#?}"
    );

    write_request(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "hello"}]
            }
        }),
    );
    let prompt = read_response(&mut stdout, 3);
    assert!(
        prompt["error"].to_string().contains("does not fit"),
        "{prompt}"
    );
    assert!(mock.requests().is_empty(), "{:#?}", mock.requests());

    drop(stdin);
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while child.try_wait().expect("poll pluto acp").is_none() {
        assert!(
            Instant::now() < deadline,
            "pluto acp did not exit after stdin closed"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn write_request(stdin: &mut impl Write, request: serde_json::Value) {
    serde_json::to_writer(&mut *stdin, &request).expect("serialize ACP request");
    stdin.write_all(b"\n").expect("write ACP request");
    stdin.flush().expect("flush ACP request");
}

fn read_response(stdout: &mut impl BufRead, id: u64) -> serde_json::Value {
    read_until_response(stdout, id).1
}

/// The response, and what arrived ahead of it.
fn read_until_response(
    stdout: &mut impl BufRead,
    id: u64,
) -> (Vec<serde_json::Value>, serde_json::Value) {
    let mut earlier = Vec::new();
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
            return (earlier, value);
        }
        earlier.push(value);
    }
}
