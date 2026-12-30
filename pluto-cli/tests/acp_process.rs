#![cfg(unix)]

#[path = "support/mock_llm.rs"]
mod mock_llm;

#[path = "support/access.rs"]
mod access;

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use access::{AccessFixture, PROTECTED_CONTENT, WORKSPACE_CONTENT, read_refusal, write_refusal};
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
    fixture.assert_policy_held(&mock.conversation_requests(), home.path());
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

/// `pluto acp` with one session, and a client that waits only so long.
struct AcpClient {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<serde_json::Value>,
    session_id: String,
    next_id: u64,
    _home: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        if let Err(error) = self.child.kill().and_then(|()| self.child.wait()) {
            eprintln!("pluto acp may still run: {error}");
        }
    }
}

impl AcpClient {
    fn start(mock: &MockLlm, access: &str, args: &[&str]) -> Self {
        let home = tempfile::tempdir().expect("create isolated home");
        let workspace = tempfile::tempdir().expect("create workspace");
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

{access}"#,
                mock.api_base_url()
            ),
        )
        .expect("write isolated config");
        let mut child = Command::new(env!("CARGO_BIN_EXE_pluto"))
            .arg("acp")
            .args(args)
            .current_dir(workspace.path())
            .env("HOME", home.path())
            .env_remove("PLUTO_UI_EXPERIMENTS")
            .env("PLUTO_TEST_API_KEY", "test-key")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("launch pluto acp");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let line = line.expect("read ACP output");
                let value = serde_json::from_str(&line).expect("parse ACP output");
                if sender.send(value).is_err() {
                    return;
                }
            }
        });
        let mut client = Self {
            stdin: child.stdin.take(),
            child,
            lines,
            session_id: String::new(),
            next_id: 1,
            _home: home,
            workspace,
        };
        let initialize = client.request(
            "initialize",
            serde_json::json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        client.until_response(initialize);
        let cwd = client.workspace.path().to_path_buf();
        let new_session = client.request(
            "session/new",
            serde_json::json!({"cwd": cwd, "mcpServers": [], "additionalDirectories": []}),
        );
        client.session_id = client.until_response(new_session)["result"]["sessionId"]
            .as_str()
            .expect("session id")
            .to_string();
        client
    }

    fn send(&mut self, message: serde_json::Value) {
        write_request(self.stdin.as_mut().expect("still connected"), message);
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }));
        id
    }

    fn prompt(&mut self, text: &str) -> u64 {
        let session_id = self.session_id.clone();
        self.request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": text}]
            }),
        )
    }

    fn next(&self) -> serde_json::Value {
        self.lines
            .recv_timeout(ACP_TIMEOUT)
            .expect("pluto acp says nothing more")
    }

    fn permission_request(&self) -> serde_json::Value {
        self.until_permission_request().1
    }

    /// The titles of the tool calls that were announced first, and the request.
    fn until_permission_request(&self) -> (Vec<String>, serde_json::Value) {
        let mut titles = Vec::new();
        loop {
            let message = self.next();
            assert!(message.get("result").is_none(), "no request: {message}");
            if message["method"] == "session/request_permission" {
                return (titles, message);
            }
            let update = &message["params"]["update"];
            if update["sessionUpdate"] == "tool_call" {
                titles.extend(update["title"].as_str().map(str::to_string));
            }
        }
    }

    fn until_response(&self, id: u64) -> serde_json::Value {
        loop {
            let message = self.next();
            assert_ne!(message["method"], "session/request_permission", "{message}");
            if message["id"].as_u64() == Some(id) {
                return message;
            }
        }
    }

    fn answer(&mut self, request: &serde_json::Value, outcome: serde_json::Value) {
        self.send(serde_json::json!({
            "jsonrpc": "2.0", "id": request["id"], "result": {"outcome": outcome}
        }));
    }

    fn select(&mut self, request: &serde_json::Value, option: &str) {
        self.answer(
            request,
            serde_json::json!({"outcome": "selected", "optionId": option}),
        );
    }

    fn disconnect_and_wait(mut self) {
        self.stdin = None;
        let deadline = Instant::now() + EXIT_TIMEOUT;
        while self.child.try_wait().expect("poll pluto acp").is_none() {
            assert!(
                Instant::now() < deadline,
                "pluto acp did not exit after stdin closed"
            );
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

const ACP_TIMEOUT: Duration = Duration::from_secs(20);

/// The option ids and the names that a client displays.
fn options(request: &serde_json::Value) -> Vec<(&str, &str)> {
    request["params"]["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|option| {
            (
                option["optionId"].as_str().expect("option id"),
                option["name"].as_str().expect("option name"),
            )
        })
        .collect()
}

fn tool_result(mock: &MockLlm, id: &str) -> String {
    let requests = mock.conversation_requests();
    requests
        .iter()
        .filter_map(|request| request["messages"].as_array())
        .flatten()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("no result for '{id}': {requests:#?}"))
        .to_string()
}

struct Outside {
    _folder: tempfile::TempDir,
    folder: std::path::PathBuf,
    inner: std::path::PathBuf,
    new: std::path::PathBuf,
}

impl Outside {
    fn new() -> Self {
        let base = tempfile::tempdir().expect("outside folder");
        let folder = base.path().canonicalize().expect("canonical folder");
        let inner = folder.join("inner.txt");
        std::fs::write(&inner, "OUTSIDE-CONTENT").expect("outside file");
        Self {
            _folder: base,
            new: folder.join("new.txt"),
            folder,
            inner,
        }
    }

    fn list(&self, id: &str) -> Turn {
        let args = serde_json::json!({"absolute_path": self.folder});
        Turn::text("").calling("list_directory", id, args)
    }

    fn read(&self, id: &str) -> Turn {
        let args = serde_json::json!({"absolute_path": self.inner, "force": true});
        Turn::text("").calling("read_file", id, args)
    }

    fn write(&self, id: &str) -> Turn {
        let args = serde_json::json!({"absolute_path": self.new, "content": "made"});
        Turn::text("").calling("write_file", id, args)
    }
}

#[test]
fn acp_tells_the_client_what_each_option_covers_and_keeps_to_it() {
    for args in [&[][..], &["--yolo"]] {
        let outside = Outside::new();
        let child_task = |turn: Turn| turn.when_user_contains_once("CHILD_TASK");
        let mock = MockLlm::serving_in_order(&[
            outside.list("list"),
            outside.read("read"),
            Turn::text("").calling(
                "delegate",
                "delegate",
                serde_json::json!({"agent": "build", "prompt": "CHILD_TASK"}),
            ),
            Turn::text("").calling_raw(
                "subagent_result",
                "collect",
                r#"{"mode":"all","ids":["{{subagent_id:delegate}}"]}"#,
            ),
            child_task(outside.read("child-read")),
            child_task(outside.write("denied-write")),
            child_task(outside.write("cancelled-write")),
            child_task(Turn::text("CHILD_DONE")),
            outside.write("write"),
            Turn::text("ROOT_DONE"),
        ]);
        let mut client = AcpClient::start(&mock, "", args);
        let prompt = client.prompt("use the outside folder");

        let (announced, request) = client.until_permission_request();
        let call = &request["params"]["toolCall"];
        let folder = outside.folder.display().to_string();
        let title = format!("list_directory: Reads a folder outside the workspace: `{folder}`");
        assert_eq!(call["title"], title);
        assert_eq!(announced, [title]);
        assert_eq!(call["kind"], "read");
        assert_eq!(call["locations"], serde_json::json!([{"path": folder}]));
        let once = "Allow once. This read only. Covers everything inside the folder except \
                    credential files and Pluto's own data.";
        let session = format!(
            "Allow for this session. Every read of {folder} and everything inside it, except \
             credential files and Pluto's own data. Includes child agents. Lasts until the \
             session closes."
        );
        let content = call["content"][0]["content"]["text"]
            .as_str()
            .expect("content");
        assert!(content.contains(&format!("- `{folder}`")), "{content}");
        assert!(content.contains(once), "{content}");
        assert!(content.contains("Allow for this session."), "{content}");
        assert_eq!(
            options(&request),
            [
                ("allow_once", once),
                ("allow_session", session.as_str()),
                ("deny", "Deny")
            ]
        );
        client.select(&request, "allow_session");

        // The two reads in between use the session answer.
        let new = outside.new.display().to_string();
        let write_options = [
            ("allow_once", "Allow once. This write only."),
            ("deny", "Deny"),
        ];
        let title = format!("write_file: Creates 1 file outside the workspace: `{new}`");
        for answer in [
            serde_json::json!({"outcome": "selected", "optionId": "deny"}),
            serde_json::json!({"outcome": "cancelled"}),
            serde_json::json!({"outcome": "selected", "optionId": "allow_once"}),
        ] {
            let request = client.permission_request();
            let call = &request["params"]["toolCall"];
            assert_eq!(call["kind"], "edit");
            assert_eq!(call["locations"], serde_json::json!([{"path": new}]));
            assert_eq!(options(&request), write_options);
            assert_eq!(call["title"], title);
            assert!(!outside.new.exists());
            client.answer(&request, answer);
        }
        let response = client.until_response(prompt);
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        for id in ["read", "child-read"] {
            let result = tool_result(&mock, id);
            assert!(result.contains("OUTSIDE-CONTENT"), "{result}");
        }
        for id in ["denied-write", "cancelled-write"] {
            let result = tool_result(&mock, id);
            assert!(result.contains("denied"), "{result}");
        }
        assert_eq!(std::fs::read_to_string(&outside.new).unwrap(), "made");
        client.disconnect_and_wait();
    }
}

#[test]
fn acp_cancel_and_disconnect_leave_nothing_running_or_allowed() {
    let outside = Outside::new();
    let mock = MockLlm::serving_in_order(&[
        outside.list("cancelled-list"),
        outside.write("cancelled-write"),
        outside.list("open-list"),
        Turn::text("NOT_REACHED"),
    ]);
    let mut client = AcpClient::start(&mock, "", &[]);

    // The client answers after its own cancel: one cancels, one allows.
    let late_answers = [
        serde_json::json!({"outcome": "selected", "optionId": "allow_session"}),
        serde_json::json!({"outcome": "selected", "optionId": "allow_once"}),
    ];
    for answer in late_answers {
        let prompt = client.prompt("use the outside folder");
        let request = client.permission_request();
        let session_id = client.session_id.clone();
        client.send(serde_json::json!({
            "jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": session_id}
        }));
        let response = client.until_response(prompt);
        assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
        client.answer(&request, answer);
    }

    // The same folder read asks again, so the late session answer gave nothing.
    client.prompt("use the outside folder again");
    let request = client.permission_request();
    assert_eq!(request["params"]["toolCall"]["kind"], "read");
    client.disconnect_and_wait();

    assert!(!outside.new.exists());
    let requests = mock.conversation_requests();
    assert_eq!(requests.len(), 3, "{requests:#?}");
    let sent = serde_json::to_string(&requests).expect("serialize requests");
    assert!(!sent.contains("inner.txt"), "{sent}");
}

#[test]
fn acp_refuses_external_files_without_asking_when_approvals_are_off() {
    let outside = Outside::new();
    let mock = MockLlm::serving_in_order(&[
        outside.read("read"),
        outside.write("write"),
        Turn::text("ROOT_DONE"),
    ]);
    let access = "[access]\nenabled_external_approvals = false\n";
    let mut client = AcpClient::start(&mock, access, &["--yolo"]);
    let prompt = client.prompt("use the outside folder");
    let response = client.until_response(prompt);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let workspace = client.workspace.path().canonicalize().expect("workspace");
    assert_eq!(
        tool_result(&mock, "read"),
        read_refusal(&outside.inner, &workspace)
    );
    assert_eq!(
        tool_result(&mock, "write"),
        write_refusal(&outside.new, &workspace)
    );
    assert!(!outside.new.exists());
    let system = mock.conversation_requests()[0]["messages"][0]["content"].to_string();
    assert!(
        system.contains("approval prompts are NOT available in this runtime."),
        "{system}"
    );
    client.disconnect_and_wait();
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
