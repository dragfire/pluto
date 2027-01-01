//! The MCP servers of `pluto run` and `pluto acp` end with the process, on every
//! way out of it. `tmux_mcp.rs` has the interactive host.

#![cfg(unix)]

#[path = "../../pluto-engine/tests/support/mcp_fixture.rs"]
pub mod mcp_fixture;
#[path = "support/mcp_host.rs"]
pub mod mcp_host;
#[path = "../../pluto-engine/tests/support/mcp_http.rs"]
pub mod mcp_http;
#[path = "support/mock_llm.rs"]
mod mock_llm;
pub mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use mcp_fixture::{FixtureProcess, McpFixture, until};
use mcp_host::{
    HOST_ARGS, LONG_STARTUP, NO_MODEL, SIGNALS, STUBBORN, assert_terminal_status, both, configure,
    for_each_signal, home_with_full_log, logs, returned_code, run_args, send,
};
use mcp_http::{HttpFixture, HttpRequest, Server, Wire};
use mock_llm::{MockLlm, Turn};
use pluto_engine::config::EngineConfig;
use pluto_engine::history::WorkspaceKey;
use pluto_engine::mcp::McpProjectConfig;
use serde_json::{Value, json};
use support::IsolatedHome;

/// Less than what Pluto gives itself before it ends by force.
const TIMEOUT: Duration = Duration::from_secs(18);
const NEVER_MS: u64 = 300_000;

struct Host {
    home: IsolatedHome,
    process: Child,
    workspace: tempfile::TempDir,
    expected_state: Option<Vec<u8>>,
}

impl Host {
    /// `ignored` is a signal that the process ignores from its start.
    fn start(home: IsolatedHome, servers: &str, args: &str, ignored: Option<i32>) -> Self {
        Self::start_with_workspace(home, servers, args, ignored, |_, _| None)
    }

    fn start_with_workspace(
        home: IsolatedHome,
        servers: &str,
        args: &str,
        ignored: Option<i32>,
        prepare: impl FnOnce(&Path, &IsolatedHome) -> Option<Vec<u8>>,
    ) -> Self {
        configure(&home, servers, args);
        let workspace = tempfile::tempdir().unwrap();
        let expected_state = prepare(workspace.path(), &home);
        let mut host = Command::new(std::env::current_exe().unwrap());
        host.args(HOST_ARGS)
            .current_dir(workspace.path())
            .env("HOME", home.path())
            .env("PLUTO_TEST_API_KEY", "test-key")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: `signal` may be called between fork and exec. A shell starts
        // background jobs with SIGINT ignored, so the tests set every signal.
        unsafe {
            host.pre_exec(move || {
                for signal in SIGNALS {
                    let effect = match ignored {
                        Some(ignored) if ignored == signal => libc::SIG_IGN,
                        _ => libc::SIG_DFL,
                    };
                    if libc::signal(signal, effect) == libc::SIG_ERR {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let process = host.spawn().unwrap();
        Self {
            home,
            process,
            workspace,
            expected_state,
        }
    }

    /// `pluto run` with a prompt.
    fn run(model_url: &str, servers: &str) -> Self {
        Self::run_ignoring(None, model_url, servers)
    }

    fn run_ignoring(ignored: Option<i32>, model_url: &str, servers: &str) -> Self {
        let home = IsolatedHome::openai(model_url);
        let args = run_args(&home);
        Self::start(home, servers, &args, ignored)
    }

    fn acp(model_url: &str, servers: &str) -> Self {
        Self::start(IsolatedHome::openai(model_url), servers, "acp", None)
    }

    fn send(&self, signal: i32) {
        send(self.home.path(), signal).unwrap();
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "Pluto is still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Fails unless Pluto returned this status itself.
    fn assert_ends_with(&mut self, code: i32) {
        let status = self.wait();
        assert_eq!(returned_code(self.home.path()), Some(code), "{status}");
        assert_eq!(status.code(), Some(code));
    }

    fn assert_is_killed_by(&mut self, signal: i32) {
        assert_eq!(self.wait().signal(), Some(signal));
        assert_eq!(returned_code(self.home.path()), None);
    }

    fn assert_terminal_status(&self, expected: &str) {
        assert_terminal_status(&self.home, expected);
    }

    fn assert_state_unchanged(&self) {
        let expected = self
            .expected_state
            .as_deref()
            .expect("the test wrote a state file");
        assert_eq!(
            std::fs::read(self.home.path().join(".pluto/state.toml")).unwrap(),
            expected
        );
    }

    fn stderr(&mut self) -> String {
        let mut output = String::new();
        if let Some(mut stderr) = self.process.stderr.take() {
            std::io::Read::read_to_string(&mut stderr, &mut output).unwrap();
        }
        output
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.process.kill().ok();
        self.process.wait().ok();
    }
}

struct AcpClient {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl AcpClient {
    fn of(host: &mut Host) -> Self {
        Self {
            input: host.process.stdin.take().unwrap(),
            output: BufReader::new(host.process.stdout.take().unwrap()),
        }
    }

    fn request(&mut self, id: u32, method: &str, params: Value) {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.input, "{request}").unwrap();
    }

    fn new_session(&mut self, workspace: &Path) {
        self.new_session_with_servers(workspace, Vec::new());
    }

    fn new_session_with_servers(&mut self, workspace: &Path, mcp_servers: Vec<Value>) {
        self.request(
            1,
            "session/new",
            json!({ "cwd": workspace, "mcpServers": mcp_servers }),
        );
    }

    /// Waits for the answer to [`Self::new_session`].
    fn session_id(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0, "Pluto ended");
            // The test harness writes to the same output, not always whole lines.
            let message = line.find('{').map_or("null", |start| &line[start..]);
            let message: Value = serde_json::from_str(message).unwrap();
            if let Some(id) = message["result"]["sessionId"].as_str() {
                return id.to_string();
            }
        }
    }

    fn prompt(&mut self, session_id: &str) {
        let prompt = json!([{ "type": "text", "text": "finish" }]);
        let params = json!({ "sessionId": session_id, "prompt": prompt });
        self.request(2, "session/prompt", params);
    }
}

fn silent_model() -> MockLlm {
    MockLlm::serving(&[Turn::text("late").wait_for_disconnect(NEVER_MS)])
}

fn wait_for_a_request(model: &MockLlm) {
    until("a request to the model", || {
        (!model.requests().is_empty()).then_some(())
    });
}

fn assert_gone(processes: &[FixtureProcess]) {
    for process in processes {
        assert!(!process.is_alive(), "{process:?} is alive");
    }
}

fn assert_ended_on_request(fixture: &McpFixture) {
    let processes = both(fixture);
    assert_gone(&processes);
    assert_eq!(fixture.processes("a.ended"), processes[..1]);
}

fn project_stdio_entry(fixture: &McpFixture, name: &str) -> Value {
    fixture.project_stdio_entry(name, "")
}

fn run_with_project(model_url: &str, extra_args: &str, fixture: &McpFixture) -> Host {
    let home = IsolatedHome::openai(model_url);
    let args = format!("{}\n{extra_args}", run_args(&home));
    Host::start_with_workspace(home, "", &args, None, |workspace, home| {
        let project_text = json!({
            "mcpServers": {
                "docs": project_stdio_entry(fixture, "docs")
            }
        })
        .to_string();
        std::fs::write(workspace.join(".mcp.json"), &project_text).unwrap();
        let project = McpProjectConfig::read(workspace, &EngineConfig::default().mcp);
        let fingerprint = project.servers()[0].trust_fingerprint().unwrap();
        let workspace_key = WorkspaceKey::new(workspace);
        let state = format!(
            "recent_models = [\"saved\"]\n\n[mcp_project_trust.\"{workspace_key}\"]\ndocs = {{ fingerprint = \"{fingerprint}\", approved_at_unix = 7 }}\n"
        );
        std::fs::write(home.path().join(".pluto/state.toml"), &state).unwrap();
        Some(state.into_bytes())
    })
}

#[test]
fn a_run_ends_its_servers() {
    let model = MockLlm::serving(&[Turn::text("done")]);
    let fixture = McpFixture::new();
    let mut run = Host::run(&model.api_base_url(), &fixture.entry("a", "grandchild", ""));
    run.assert_ends_with(0);
    run.assert_terminal_status("completed");
    assert_ended_on_request(&fixture);
}

#[test]
fn run_skips_project_servers_without_the_flag_even_with_yolo_and_saved_trust() {
    for extra_args in ["", "--yolo"] {
        let model = MockLlm::serving(&[Turn::text("done")]);
        let fixture = McpFixture::new();
        let mut run = run_with_project(&model.api_base_url(), extra_args, &fixture);
        run.assert_ends_with(0);
        run.assert_terminal_status("completed");
        assert_eq!(fixture.processes("docs.server"), []);
        let skipped = "skipped MCP server `docs` from .mcp.json: not approved";
        let stderr = run.stderr();
        assert!(stderr.contains(skipped), "{stderr}");
        run.assert_state_unchanged();
    }
}

#[test]
fn run_uses_project_servers_with_the_flag_without_saving_trust() {
    let model = MockLlm::serving(&[Turn::text("done")]);
    let fixture = McpFixture::new();
    let mut run = run_with_project(&model.api_base_url(), "--trust-project-mcp", &fixture);
    run.assert_ends_with(0);
    run.assert_terminal_status("completed");
    let processes = fixture.wait_for("docs.server", 1);
    assert_gone(&processes);
    assert!(!run.stderr().contains("use --trust-project-mcp"));
    run.assert_state_unchanged();
}

#[test]
fn acp_uses_each_session_workspace_and_ignores_saved_trust_without_its_flag() {
    for trust_project_mcp in [false, true] {
        let fixture = McpFixture::new();
        let home = IsolatedHome::openai(NO_MODEL);
        let second = tempfile::tempdir().unwrap();
        let args = if trust_project_mcp {
            "acp\n--trust-project-mcp"
        } else {
            "acp"
        };
        let mut host = Host::start_with_workspace(home, "", args, None, |first, home| {
            let first_project = json!({
                "mcpServers": {
                    "first": project_stdio_entry(&fixture, "first")
                }
            })
            .to_string();
            let second_project = json!({
                "mcpServers": {
                    "second": project_stdio_entry(&fixture, "second")
                }
            })
            .to_string();
            std::fs::write(first.join(".mcp.json"), first_project).unwrap();
            std::fs::write(second.path().join(".mcp.json"), second_project).unwrap();
            let defaults = EngineConfig::default().mcp;
            let first_config = McpProjectConfig::read(first, &defaults);
            let second_config = McpProjectConfig::read(second.path(), &defaults);
            let first_fingerprint = first_config.servers()[0].trust_fingerprint().unwrap();
            let second_fingerprint = second_config.servers()[0].trust_fingerprint().unwrap();
            let state = format!(
                "[mcp_project_trust.\"{}\"]\nfirst = {{ fingerprint = \"{first_fingerprint}\", approved_at_unix = 1 }}\n\n[mcp_project_trust.\"{}\"]\nsecond = {{ fingerprint = \"{second_fingerprint}\", approved_at_unix = 1 }}\n",
                WorkspaceKey::new(first),
                WorkspaceKey::new(second.path()),
            );
            std::fs::write(home.path().join(".pluto/state.toml"), &state).unwrap();
            Some(state.into_bytes())
        });
        let mut client = AcpClient::of(&mut host);
        client.new_session(host.workspace.path());
        client.session_id();
        assert_eq!(
            fixture.processes("first.server").len(),
            usize::from(trust_project_mcp)
        );
        client.new_session(second.path());
        client.session_id();
        assert_eq!(
            fixture.processes("second.server").len(),
            usize::from(trust_project_mcp)
        );
        drop(client.input);
        host.assert_ends_with(0);
        if trust_project_mcp {
            assert_gone(&fixture.processes("first.server"));
            assert_gone(&fixture.processes("second.server"));
        }
        host.assert_state_unchanged();
    }
}

#[test]
fn a_signal_ends_project_servers_in_an_acp_host_with_the_flag() {
    let fixture = McpFixture::new();
    let home = IsolatedHome::openai(NO_MODEL);
    let mut host = Host::start_with_workspace(
        home,
        "",
        "acp\n--trust-project-mcp",
        None,
        |workspace, _| {
            std::fs::write(
                workspace.join(".mcp.json"),
                json!({
                    "mcpServers": {
                        "docs": project_stdio_entry(&fixture, "docs")
                    }
                })
                .to_string(),
            )
            .unwrap();
            None
        },
    );
    let mut client = AcpClient::of(&mut host);
    client.new_session(host.workspace.path());
    client.session_id();
    let processes = fixture.wait_for("docs.server", 1);
    host.send(libc::SIGTERM);
    host.assert_ends_with(128 + libc::SIGTERM);
    assert_gone(&processes);
}

#[test]
fn an_error_before_the_prompt_ends_the_servers_of_a_run() {
    let fixture = McpFixture::new();
    let home = IsolatedHome::openai(NO_MODEL);
    let args = run_args(&home);
    std::fs::create_dir(home.path().join("events.jsonl")).unwrap();
    let mut run = Host::start(home, &fixture.entry("a", "grandchild", ""), &args, None);
    run.assert_ends_with(1);
    assert_ended_on_request(&fixture);
}

#[test]
fn a_signal_cancels_a_run_and_ends_its_servers() {
    for_each_signal(|signal| {
        let model = silent_model();
        let fixture = McpFixture::new();
        let mut run = Host::run(&model.api_base_url(), &fixture.entry("a", STUBBORN, ""));
        wait_for_a_request(&model);
        run.send(signal);
        run.assert_ends_with(128 + signal);
        run.assert_terminal_status("cancelled");
        assert_gone(&both(&fixture));
    });
}

#[test]
fn a_signal_ends_a_run_whose_servers_are_starting() {
    for_each_signal(|signal| {
        let fixture = McpFixture::new();
        let entry = fixture.entry("a", &format!("silent {STUBBORN}"), LONG_STARTUP);
        let mut run = Host::run(NO_MODEL, &entry);
        let processes = both(&fixture);
        run.send(signal);
        run.assert_ends_with(128 + signal);
        assert!(!run.home.path().join("events.jsonl").exists());
        processes.iter().for_each(FixtureProcess::wait_for_end);
    });
}

#[test]
fn more_signals_neither_shorten_nor_change_the_end_of_a_run() {
    let model = silent_model();
    let fixture = McpFixture::new();
    let servers = fixture.entry("a", "grandchild ignore-eof report-term", "");
    let mut run = Host::run(&model.api_base_url(), &servers);
    wait_for_a_request(&model);
    run.send(libc::SIGTERM);
    fixture.wait_for("a.ended", 1);
    for signal in SIGNALS {
        run.send(signal);
    }
    run.assert_ends_with(128 + libc::SIGTERM);
    let processes = both(&fixture);
    assert_gone(&processes);
    assert_eq!(fixture.processes("a.terminated"), processes[..1]);
}

#[test]
fn a_signal_that_was_ignored_at_the_start_stays_ignored() {
    for_each_signal(|signal| {
        // Long enough for a signal that is not ignored to cancel the run.
        let model = MockLlm::serving(&[Turn::text("done").delay_ms(2_000)]);
        let fixture = McpFixture::new();
        let entry = fixture.entry("a", "grandchild", "");
        let mut run = Host::run_ignoring(Some(signal), &model.api_base_url(), &entry);
        wait_for_a_request(&model);
        run.send(signal);
        run.assert_ends_with(0);
        run.assert_terminal_status("completed");
        assert_ended_on_request(&fixture);
    });
}

#[test]
fn a_run_goes_on_if_its_error_output_is_gone() {
    let model = MockLlm::serving(&[Turn::text("").http_error(400)]);
    let mut run = Host::run(&model.api_base_url(), "");
    drop(run.process.stderr.take());
    run.assert_ends_with(2);
    run.assert_terminal_status("faulted");
}

#[test]
fn without_servers_a_run_handles_only_an_interrupt() {
    for_each_signal(|signal| {
        let model = silent_model();
        let mut run = Host::run(&model.api_base_url(), "");
        wait_for_a_request(&model);
        run.send(signal);
        if signal == libc::SIGINT {
            run.assert_ends_with(130);
            run.assert_terminal_status("cancelled");
        } else {
            run.assert_is_killed_by(signal);
        }
    });
}

#[test]
fn a_signal_ends_an_acp_host_and_its_servers() {
    for_each_signal(|signal| {
        let model = silent_model();
        let fixture = McpFixture::new();
        let mut host = Host::acp(&model.api_base_url(), &fixture.entry("a", STUBBORN, ""));
        let mut client = AcpClient::of(&mut host);
        client.new_session(host.workspace.path());
        let session_id = client.session_id();
        client.prompt(&session_id);
        wait_for_a_request(&model);
        host.send(signal);
        fixture.wait_for("a.ended", 1);
        // The server is stubborn, so these arrive before the end.
        for later in SIGNALS {
            host.send(later);
        }
        host.assert_ends_with(128 + signal);
        assert_gone(&both(&fixture));
    });
}

#[test]
fn a_signal_ends_an_acp_host_whose_servers_are_starting() {
    for_each_signal(|signal| {
        let fixture = McpFixture::new();
        let entry = fixture.entry("a", &format!("silent {STUBBORN}"), LONG_STARTUP);
        let mut host = Host::acp(NO_MODEL, &entry);
        let mut client = AcpClient::of(&mut host);
        client.new_session(host.workspace.path());
        let processes = both(&fixture);
        host.send(signal);
        host.assert_ends_with(128 + signal);
        processes.iter().for_each(FixtureProcess::wait_for_end);
    });
}

#[test]
fn an_acp_client_server_ends_when_the_client_disconnects() {
    let fixture = McpFixture::new();
    let mut host = Host::acp(NO_MODEL, "");
    let mut client = AcpClient::of(&mut host);
    client.new_session_with_servers(
        host.workspace.path(),
        vec![fixture.client_stdio_server("client", "grandchild")],
    );
    client.session_id();
    let processes = ["client.server", "client.grandchild"]
        .into_iter()
        .flat_map(|role| fixture.wait_for(role, 1))
        .collect::<Vec<_>>();

    drop(client.input);
    host.assert_ends_with(0);
    assert_gone(&processes);
    assert_eq!(fixture.processes("client.ended"), processes[..1]);
}

#[test]
fn an_acp_client_server_ends_when_the_client_disconnects_during_startup() {
    let fixture = McpFixture::new();
    let mut host = Host::acp(NO_MODEL, "");
    let mut client = AcpClient::of(&mut host);
    client.new_session_with_servers(
        host.workspace.path(),
        vec![fixture.client_stdio_server("client", &format!("silent {STUBBORN}"))],
    );
    let processes = ["client.server", "client.grandchild"]
        .into_iter()
        .flat_map(|role| fixture.wait_for(role, 1))
        .collect::<Vec<_>>();

    drop(client.input);
    host.assert_ends_with(0);
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[test]
fn signals_end_acp_client_servers_after_startup() {
    for_each_signal(|signal| {
        let model = silent_model();
        let fixture = McpFixture::new();
        let mut host = Host::acp(&model.api_base_url(), "");
        let mut client = AcpClient::of(&mut host);
        client.new_session_with_servers(
            host.workspace.path(),
            vec![fixture.client_stdio_server("client", STUBBORN)],
        );
        let session_id = client.session_id();
        let processes = ["client.server", "client.grandchild"]
            .into_iter()
            .flat_map(|role| fixture.wait_for(role, 1))
            .collect::<Vec<_>>();
        client.prompt(&session_id);
        wait_for_a_request(&model);

        host.send(signal);
        host.assert_ends_with(128 + signal);
        assert_gone(&processes);
    });
}

#[test]
fn signals_end_acp_client_servers_during_startup() {
    for_each_signal(|signal| {
        let fixture = McpFixture::new();
        let mut host = Host::acp(NO_MODEL, "");
        let mut client = AcpClient::of(&mut host);
        client.new_session_with_servers(
            host.workspace.path(),
            vec![fixture.client_stdio_server("client", &format!("silent {STUBBORN}"))],
        );
        let processes = ["client.server", "client.grandchild"]
            .into_iter()
            .flat_map(|role| fixture.wait_for(role, 1))
            .collect::<Vec<_>>();

        host.send(signal);
        host.assert_ends_with(128 + signal);
        processes.iter().for_each(FixtureProcess::wait_for_end);
    });
}

#[test]
fn an_acp_host_that_ignores_a_hangup_ends_with_its_input() {
    let fixture = McpFixture::new();
    let entry = fixture.entry("a", "grandchild", "");
    let home = IsolatedHome::openai(NO_MODEL);
    let mut host = Host::start(home, &entry, "acp", Some(libc::SIGHUP));
    let mut client = AcpClient::of(&mut host);
    client.new_session(host.workspace.path());
    client.session_id();
    host.send(libc::SIGHUP);
    drop(client.input);
    host.assert_ends_with(0);
    assert_ended_on_request(&fixture);
}

#[test]
fn no_log_level_shows_a_secret_of_an_acp_host() {
    const SECRET: &str = "SECRET-in-the-entry";
    let fixture = McpFixture::new();
    let token = format!("env = {{ TOKEN = \"{SECRET}\" }}");
    let entry = fixture.entry("a", "stderr-secret", &token);
    let mut host = Host::start(home_with_full_log(NO_MODEL), &entry, "acp", None);
    let mut client = AcpClient::of(&mut host);
    client.new_session(host.workspace.path());
    client.session_id();
    drop(client.input);
    host.assert_ends_with(0);

    let logs = logs(host.home.path());
    assert!(logs.contains("token <redacted>"), "{logs}");
    assert!(logs.contains("TRACE") && logs.contains("Starting the MCP server a "));
    assert!(!logs.contains(SECRET), "{logs}");
}

/// A server with sessions that keeps each request with this method waiting.
fn http_server_that_holds(what: &'static str) -> HttpFixture {
    let server = Server {
        session: true,
        streamed: false,
    };
    HttpFixture::start(move |request: &HttpRequest, wire: &mut Wire| {
        let holds = request.method == what || request.rpc().as_deref() == Some(what);
        if holds {
            wire.hold();
        } else {
            server.reply(request, wire);
        }
    })
}

#[test]
fn a_signal_ends_a_run_and_the_session_at_its_http_server() {
    for_each_signal(|signal| {
        let model = silent_model();
        let server = http_server_that_holds("nothing");
        let mut run = Host::run(&model.api_base_url(), &server.entry("a", ""));
        wait_for_a_request(&model);
        run.send(signal);
        run.assert_ends_with(128 + signal);
        run.assert_terminal_status("cancelled");
        assert_eq!(server.with_method("DELETE").len(), 1);
    });
}

#[test]
fn a_signal_ends_an_acp_host_and_the_session_at_its_http_server() {
    for_each_signal(|signal| {
        let model = silent_model();
        let server = http_server_that_holds("nothing");
        let mut host = Host::acp(&model.api_base_url(), &server.entry("a", ""));
        let mut client = AcpClient::of(&mut host);
        client.new_session(host.workspace.path());
        let session_id = client.session_id();
        client.prompt(&session_id);
        wait_for_a_request(&model);
        host.send(signal);
        host.assert_ends_with(128 + signal);
        assert_eq!(server.with_method("DELETE").len(), 1);
    });
}

#[test]
fn a_signal_ends_a_run_whose_http_server_never_answers() {
    for_each_signal(|signal| {
        let server = http_server_that_holds("initialize");
        let mut run = Host::run(NO_MODEL, &server.entry("a", LONG_STARTUP));
        until("the start of the session", || {
            (!server.received("initialize").is_empty()).then_some(())
        });
        run.send(signal);
        run.assert_ends_with(128 + signal);
        assert!(!run.home.path().join("events.jsonl").exists());
    });
}

#[test]
fn an_http_server_that_never_ends_the_session_does_not_keep_a_run() {
    let model = MockLlm::serving(&[Turn::text("done")]);
    let server = http_server_that_holds("DELETE");
    let mut run = Host::run(&model.api_base_url(), &server.entry("a", ""));
    run.assert_ends_with(0);
    run.assert_terminal_status("completed");
    assert_eq!(server.with_method("DELETE").len(), 1);
}

#[test]
fn no_log_level_shows_a_secret_of_an_http_server() {
    const IN_HEADER: &str = "SECRET-in-a-header";
    const IN_URL: &str = "SECRET-in-the-url";
    let good = HttpFixture::serving(Server {
        session: true,
        streamed: true,
    });
    let bad = HttpFixture::start(|request, wire| {
        let sent = request.header("authorization").unwrap_or_default();
        let message = format!("bad {sent} at {}", request.path);
        let error = json!({ "code": -32000, "message": message });
        let answer = json!({ "jsonrpc": "2.0", "id": request.message()["id"], "error": error });
        Server::default().answer(&answer, &[], wire);
    });
    let headers = format!("headers = {{ Authorization = \"{IN_HEADER}\" }}");
    let url = format!("{}?key={IN_URL}", bad.url());
    let entries = good.entry("a", &headers) + &mcp_http::entry("b", &url, &headers);
    let mut host = Host::start(home_with_full_log(NO_MODEL), &entries, "acp", None);
    let mut client = AcpClient::of(&mut host);
    client.new_session(host.workspace.path());
    client.session_id();
    drop(client.input);
    host.assert_ends_with(0);

    assert_eq!(good.with_method("DELETE").len(), 1);
    let logs = logs(host.home.path());
    assert!(
        logs.contains("bad <redacted> at /mcp?key=<redacted>"),
        "{logs}"
    );
    assert!(logs.contains("TRACE") && logs.contains("reqwest"), "{logs}");
    for secret in [IN_HEADER, IN_URL] {
        assert!(!logs.contains(secret), "{secret}\n{logs}");
    }
}

#[test]
fn a_signal_ends_an_acp_host_without_servers() {
    for_each_signal(|signal| {
        let mut host = Host::acp(NO_MODEL, "");
        let mut client = AcpClient::of(&mut host);
        client.new_session(host.workspace.path());
        client.session_id();
        host.send(signal);
        host.assert_ends_with(128 + signal);
    });
}
