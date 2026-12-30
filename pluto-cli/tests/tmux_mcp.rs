//! The MCP servers of the interactive host end with their session, on every way
//! out of it.

#![cfg(unix)]

#[path = "../../pluto-engine/tests/support/mcp_fixture.rs"]
pub mod mcp_fixture;
#[path = "support/mock_llm.rs"]
mod mock_llm;
pub mod support;

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use mcp_fixture::{FixtureProcess, McpFixture, runtime_input};
use mock_llm::{MockLlm, Turn};
use pluto_cli::runtime::run_tui_with;
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);
const SECRET: &str = "SECRET-in-the-entry";
/// For a session that is never prompted.
const NO_MODEL: &str = "http://127.0.0.1:9/v1";
/// Runs [`host`] in a process of its own.
const HOST_ARGS: [&str; 4] = ["host", "--exact", "--ignored", "--nocapture"];

/// The process under test. It is the public entry point of the interactive host,
/// with the servers and the arguments from files, because the host does not read
/// any servers from the config.
#[test]
#[ignore = "the other tests in this file run it as a process"]
fn host() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let servers = std::fs::read_to_string(home.join("servers.toml")).unwrap();
    let args = std::fs::read_to_string(home.join("args")).unwrap();
    let args = args.lines().map(String::from).collect();
    std::fs::write(home.join("pid"), std::process::id().to_string()).unwrap();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let outcome = tokio.block_on(run_tui_with(args, runtime_input(&servers)));
    if let Err(error) = &outcome {
        eprintln!("pluto: {error:#}");
    }
    std::process::exit(outcome.is_err().into());
}

fn home(model_url: &str, entry: &str, args: &str) -> IsolatedHome {
    let home = IsolatedHome::openai(model_url);
    let config = std::fs::read_to_string(home.path().join(".pluto/config.toml")).unwrap();
    home.with_home_file(
        ".pluto/config.toml",
        &format!("log_level = \"trace\"\n{config}"),
    )
    .with_home_file("servers.toml", entry)
    .with_home_file("args", args)
}

fn launch(home: &IsolatedHome, workspace: &Path) -> TmuxSession {
    TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: &std::env::current_exe().unwrap(),
            args: HOST_ARGS.map(String::from).to_vec(),
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: true,
        },
    )
    .expect("start the host")
}

fn wait_for_composer(session: &TmuxSession) {
    session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
}

fn quit(session: &TmuxSession) {
    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(0));
}

fn both(fixture: &McpFixture) -> [FixtureProcess; 2] {
    ["a.server", "a.grandchild"].map(|role| fixture.wait_for(role, 1).remove(0))
}

/// Once a second session runs, only its processes are alive.
fn assert_replaced(fixture: &McpFixture, first: &[FixtureProcess; 2]) {
    let servers = fixture.wait_for("a.server", 2);
    let grandchildren = fixture.wait_for("a.grandchild", 2);
    for process in servers.iter().chain(&grandchildren) {
        assert_eq!(process.is_alive(), !first.contains(process), "{process:?}");
    }
    assert_eq!(fixture.processes("a.ended"), first[..1]);
}

fn assert_all_ended_on_request(fixture: &McpFixture, sessions: usize) {
    let servers = fixture.wait_for("a.server", sessions);
    let grandchildren = fixture.wait_for("a.grandchild", sessions);
    for process in servers.iter().chain(&grandchildren) {
        assert!(!process.is_alive(), "{process:?} is alive");
    }
    let ended = fixture.processes("a.ended");
    assert!(servers.iter().all(|server| ended.contains(server)));
}

fn logs(directory: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            text.push_str(&logs(&path));
        } else if path.extension().is_some_and(|extension| extension == "log") {
            text.push_str(&std::fs::read_to_string(path).unwrap());
        }
    }
    text
}

#[test]
fn resuming_and_quitting_end_the_servers_and_no_log_level_shows_a_secret() {
    if !require_tmux("MCP servers across /resume") {
        return;
    }
    let mock = MockLlm::serving(&[Turn::text("FIRST_REPLY")]);
    let fixture = McpFixture::new();
    let token = format!("env = {{ TOKEN = \"{SECRET}\" }}");
    let entry = fixture.entry("a", "grandchild stderr-secret", &token);
    let workspace = tempfile::tempdir().unwrap();
    let home = home(&mock.api_base_url(), &entry, "");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    let first = both(&fixture);
    assert!(first.iter().all(FixtureProcess::is_alive));
    session.send_text("hello").unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("FIRST_REPLY") && !pane.contains("Thinking")
    });

    session.send_text("/resume").unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Resume a past session"));
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| !pane.contains("Resume a past session"));
    assert_replaced(&fixture, &first);
    wait_for_composer(&session);

    quit(&session);
    assert_all_ended_on_request(&fixture, 2);

    let logs = logs(home.path());
    assert!(logs.contains("token <redacted>"), "{logs}");
    assert!(logs.contains("TRACE"));
    assert!(!logs.contains(SECRET), "{logs}");
}

#[test]
fn a_plan_handoff_to_a_new_session_ends_the_servers_of_the_old_one() {
    if !require_tmux("MCP servers across a plan handoff") {
        return;
    }
    let mock = MockLlm::serving_in_order(&[
        Turn::text("## Implementation Plan\n\n1. Update the runtime.\n"),
        Turn::text("HANDOFF_DONE"),
    ]);
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let entry = fixture.entry("a", "grandchild", "");
    let home = home(&mock.api_base_url(), &entry, "--agent\nplan");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    let first = both(&fixture);
    session.send_text("make a plan").unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("Implementation plan is ready")
    });
    session.send_text("2").unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("HANDOFF_DONE"));
    assert_replaced(&fixture, &first);
    quit(&session);
    assert_all_ended_on_request(&fixture, 2);
}

#[test]
fn an_interrupt_ends_the_servers_while_they_start_and_while_the_session_runs() {
    if !require_tmux("MCP servers and SIGINT") {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();

    let fixture = McpFixture::new();
    let behavior = "silent ignore-term ignore-eof grandchild";
    let entry = fixture.entry("a", behavior, "startup_timeout_secs = 300");
    let session = launch(&home(NO_MODEL, &entry, ""), workspace.path());
    let processes = both(&fixture);
    processes[0].signal_parent("INT");
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(1));
    let pane = session.capture();
    let message = "pluto: interrupted while the MCP servers were starting";
    assert!(pane.contains(message), "{pane}");
    processes.iter().for_each(FixtureProcess::wait_for_end);

    let fixture = McpFixture::new();
    let entry = fixture.entry("a", "grandchild", "");
    let session = launch(&home(NO_MODEL, &entry, ""), workspace.path());
    wait_for_composer(&session);
    both(&fixture)[0].signal_parent("INT");
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(0));
    assert_all_ended_on_request(&fixture, 1);
}

#[test]
fn without_servers_an_interrupt_still_ends_the_process_itself() {
    if !require_tmux("SIGINT without MCP servers") {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    let home = home(NO_MODEL, "", "");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    let pid = std::fs::read_to_string(home.path().join("pid")).unwrap();
    // SAFETY: `kill` touches no memory, and the host has not ended.
    assert_eq!(unsafe { libc::kill(pid.parse().unwrap(), libc::SIGINT) }, 0);
    // As a shell reports a process that a signal has ended.
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + libc::SIGINT));
}

#[test]
fn an_error_before_the_event_loop_ends_the_servers() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let home = home(NO_MODEL, &fixture.entry("a", "grandchild", ""), "");
    let mut host = Command::new(std::env::current_exe().unwrap());
    host.args(HOST_ARGS)
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .env("PLUTO_TEST_API_KEY", "test-key")
        .stdin(Stdio::null());
    // SAFETY: `setsid` may be called between fork and exec. It takes the
    // terminal away, so raw mode cannot be entered.
    unsafe {
        host.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let output = host.output().unwrap();
    let shown = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{shown}");
    assert!(shown.contains("pluto: "), "{shown}");
    assert_all_ended_on_request(&fixture, 1);
}

/// Nothing in Pluto runs then, so this holds only for a server that ends when
/// its input does.
#[test]
fn a_server_sees_its_input_end_if_pluto_is_killed() {
    if !require_tmux("MCP servers and SIGKILL") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let home = home(NO_MODEL, &fixture.entry("a", "", ""), "");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    let server = fixture.wait_for("a.server", 1).remove(0);
    server.signal_parent("KILL");
    server.wait_for_end();
    assert_eq!(fixture.processes("a.ended"), [server]);
}
