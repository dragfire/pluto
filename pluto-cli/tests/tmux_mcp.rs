//! The MCP servers of the interactive host: their tools, and that they end with
//! their session on every way out of it.

#![cfg(unix)]

#[path = "../../pluto-engine/tests/support/mcp_fixture.rs"]
pub mod mcp_fixture;
#[path = "support/mcp_host.rs"]
pub mod mcp_host;
#[path = "support/mock_llm.rs"]
mod mock_llm;
pub mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mcp_fixture::{FixtureProcess, McpFixture, until};
use mcp_host::{
    HOST_ARGS, LONG_STARTUP, NO_MODEL, STUBBORN, assert_terminal_status, both, configure,
    for_each_signal, home_with_full_log, logs, returned_code, run_args, send,
};
use mock_llm::{MockLlm, Turn};
use serde_json::{Value, json};
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);
const SECRET: &str = "SECRET-in-the-entry";
const NEVER_MS: u64 = 300_000;

fn home(model_url: &str, entry: &str, args: &str) -> IsolatedHome {
    let home = home_with_full_log(model_url);
    configure(&home, entry, args);
    home
}

fn launch(home: &IsolatedHome, workspace: &Path) -> TmuxSession {
    launch_after("", home, workspace)
}

/// Runs a shell command in the process first.
fn launch_after(command: &str, home: &IsolatedHome, workspace: &Path) -> TmuxSession {
    start(command, home, workspace, None)
}

/// Also writes all that the terminal gets to a file.
fn launch_recording(home: &IsolatedHome, workspace: &Path, output: &Path) -> TmuxSession {
    start("", home, workspace, Some(output))
}

/// The program status reports in a recording, without their fixed texts.
fn reported_states(output: &Path) -> Vec<String> {
    let bytes = std::fs::read(output).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let reports = text.split("\x1b]7501;state=").skip(1);
    reports
        .map(|report| report.split_once(":app=pluto").unwrap().0.to_string())
        .collect()
}

fn start(
    command: &str,
    home: &IsolatedHome,
    workspace: &Path,
    output: Option<&Path>,
) -> TmuxSession {
    let host = std::env::current_exe().unwrap().display().to_string();
    let script = format!("{command}\nexec \"$@\"");
    let mut args = ["-c", &script, "sh", &host].map(String::from).to_vec();
    args.extend(HOST_ARGS.map(String::from));
    let spec = LaunchSpec {
        binary: Path::new("/bin/sh"),
        args,
        workspace,
        width: 100,
        height: 30,
        linger_after_exit: true,
    };
    match output {
        Some(output) => TmuxSession::start_recording(home.clone(), spec, output),
        None => TmuxSession::start(home.clone(), spec),
    }
    .expect("start the host")
}

fn wait_for_composer(session: &TmuxSession) {
    session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
}

fn project_stdio_entry(fixture: &McpFixture, command: &str) -> Value {
    let mut entry = fixture.project_stdio_entry("docs", "");
    entry["command"] = json!(command);
    entry
}

fn write_project(workspace: &Path, fixture: &McpFixture, command: &str) {
    std::fs::write(
        workspace.join(".mcp.json"),
        json!({ "mcpServers": { "docs": project_stdio_entry(fixture, command) } }).to_string(),
    )
    .unwrap();
}

fn wait_for_project_prompt(session: &TmuxSession, command: &str) -> String {
    let pane = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Project MCP servers need your approval")
            && pane.contains("docs (stdio)")
            && pane.contains(&format!("command: {command}"))
    });
    assert!(
        pane.contains("Allow only after reading all details."),
        "{pane}"
    );
    pane
}

fn read_all_project_details(session: &TmuxSession) {
    loop {
        let before = session.capture_pane(false);
        if !before.contains("More details below.")
            && !before.contains("More details above and below.")
        {
            return;
        }
        session.send_key("PageDown").unwrap();
        let after = session.capture_until(TIMEOUT, |pane| pane != before);
        assert_ne!(
            after, before,
            "PageDown did not move through project details"
        );
    }
}

fn wait_until_project_prompt_takes_keys(session: &TmuxSession) {
    let started = Instant::now();
    let pane = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Project MCP servers need your approval")
            && started.elapsed() >= Duration::from_millis(600)
    });
    assert!(
        pane.contains("Project MCP servers need your approval"),
        "{pane}"
    );
}

fn allow_project_server_always(session: &TmuxSession, command: &str) {
    wait_for_project_prompt(session, command);
    wait_until_project_prompt_takes_keys(session);
    read_all_project_details(session);
    session.send_key("Right").unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("allow until Pluto exits"));
    session.send_key("Right").unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("always allow in this workspace")
    });
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("docs: always allow in this workspace")
    });
    session.send_enter().unwrap();
    wait_for_composer(session);
}

fn quit(session: &TmuxSession) {
    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(0));
}

fn prompt_a_silent_model(session: &TmuxSession, model: &MockLlm) {
    let before = model.requests().len();
    session.send_text("hello").unwrap();
    session.send_enter().unwrap();
    until("a request to the model", || {
        (model.requests().len() > before).then_some(())
    });
}

/// Asks the model for `FIRST_REPLY` and leaves the session for itself.
fn prompt_and_resume(session: &TmuxSession) {
    session.send_text("hello").unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("FIRST_REPLY") && !pane.contains("Thinking")
    });
    session.send_text("/resume").unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Resume a past session"));
    session.send_enter().unwrap();
}

fn silent_model() -> MockLlm {
    MockLlm::serving(&[Turn::text("late").wait_for_disconnect(NEVER_MS)])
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

#[test]
fn always_allow_is_reused_by_the_next_process_for_the_same_entry() {
    if !require_tmux("project MCP approval persistence") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    write_project(workspace.path(), &fixture, "/bin/sh");
    let home = home(NO_MODEL, "", "");

    let first = launch(&home, workspace.path());
    allow_project_server_always(&first, "/bin/sh");
    let started = fixture.wait_for("docs.server", 1);
    quit(&first);
    assert!(!started[0].is_alive());

    let second = launch(&home, workspace.path());
    wait_for_composer(&second);
    assert!(
        !second
            .capture_pane(false)
            .contains("Project MCP servers need your approval")
    );
    let processes = fixture.wait_for("docs.server", 2);
    assert_eq!(
        processes
            .iter()
            .filter(|process| process.is_alive())
            .count(),
        1
    );
    quit(&second);
    assert!(!processes.iter().any(FixtureProcess::is_alive));
    let ended = fixture.processes("docs.ended");
    assert!(processes.iter().all(|process| ended.contains(process)));
}

#[test]
fn a_changed_command_asks_again_and_does_not_start_from_the_old_approval() {
    if !require_tmux("project MCP approval fingerprint") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    write_project(workspace.path(), &fixture, "/bin/sh");
    let home = home(NO_MODEL, "", "");

    let first = launch(&home, workspace.path());
    allow_project_server_always(&first, "/bin/sh");
    let old = fixture.wait_for("docs.server", 1);
    quit(&first);
    assert!(!old[0].is_alive());

    write_project(workspace.path(), &fixture, "/bin/bash");
    let second = launch(&home, workspace.path());
    let pane = wait_for_project_prompt(&second, "/bin/bash");
    assert!(pane.contains("argument 0:"), "{pane}");
    assert_eq!(fixture.processes("docs.server").len(), 1);
    wait_until_project_prompt_takes_keys(&second);
    second.send_escape().unwrap();
    wait_for_composer(&second);
    assert_eq!(fixture.processes("docs.server").len(), 1);
    quit(&second);
}

#[test]
fn plan_handoff_reads_a_changed_project_file_and_asks_again() {
    if !require_tmux("project MCP approval after a plan handoff") {
        return;
    }
    let mock = MockLlm::serving_in_order(&[
        Turn::text("## Implementation Plan\n\n1. Update the runtime.\n"),
        Turn::text("HANDOFF_DONE"),
    ]);
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    write_project(workspace.path(), &fixture, "/bin/sh");
    let home = home(&mock.api_base_url(), "", "--agent\nplan");
    let session = launch(&home, workspace.path());
    allow_project_server_always(&session, "/bin/sh");
    fixture.wait_for("docs.server", 1);

    session.send_text("make a plan").unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("Implementation plan is ready")
    });
    write_project(workspace.path(), &fixture, "/bin/bash");
    session.send_text("2").unwrap();
    let pane = wait_for_project_prompt(&session, "/bin/bash");
    assert!(pane.contains("argument 0:"), "{pane}");
    assert_eq!(fixture.processes("docs.server").len(), 1);
    wait_until_project_prompt_takes_keys(&session);
    session.send_escape().unwrap();
    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("HANDOFF_DONE"));
    assert!(pane.contains("HANDOFF_DONE"), "{pane}");
    assert_eq!(fixture.processes("docs.server").len(), 1);
    quit(&session);
}

#[test]
fn escape_skips_project_servers_and_continues_the_session() {
    if !require_tmux("skipping project MCP approval") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    write_project(workspace.path(), &fixture, "/bin/sh");
    let home = home(NO_MODEL, "", "");
    let output = home.path().join("raw-output");
    let session = launch_recording(&home, workspace.path(), &output);
    wait_for_project_prompt(&session, "/bin/sh");
    wait_until_project_prompt_takes_keys(&session);
    assert_eq!(reported_states(&output), ["blocked:kind=permission"]);
    session.send_escape().unwrap();
    wait_for_composer(&session);
    assert_eq!(fixture.processes("docs.server"), []);
    quit(&session);
    let states = ["blocked:kind=permission", "clear", "idle", "clear"];
    assert_eq!(reported_states(&output), states);
}

#[test]
fn a_signal_during_project_approval_restores_the_terminal() {
    if !require_tmux("signals during project MCP approval") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    write_project(workspace.path(), &fixture, "/bin/sh");
    let home = home(NO_MODEL, "", "");
    let output = home.path().join("raw-output");
    let session = launch_recording(&home, workspace.path(), &output);
    wait_for_project_prompt(&session, "/bin/sh");
    send(home.path(), libc::SIGTERM).unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + libc::SIGTERM));
    assert_eq!(returned_code(home.path()), Some(128 + libc::SIGTERM));
    assert_eq!(fixture.processes("docs.server"), []);
    let terminal = std::fs::File::open(terminal(&session)).unwrap();
    let settings = Command::new("stty")
        .arg("-a")
        .stdin(terminal)
        .output()
        .unwrap();
    let settings = String::from_utf8(settings.stdout).unwrap();
    assert!(settings.contains(" icanon"), "{settings}");
    let states = ["blocked:kind=permission", "clear"];
    assert_eq!(reported_states(&output), states);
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
    prompt_and_resume(&session);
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
fn every_call_is_asked_about_and_the_status_of_each_server_can_be_shown() {
    if !require_tmux("MCP tools and /mcp") {
        return;
    }
    let call = |turn: Turn, query: &str| turn.calling("mcp__a__a", query, json!({ "q": query }));
    let mock = MockLlm::serving_in_order(&[
        call(call(Turn::text(""), "FIRST"), "SECOND"),
        Turn::text("ONE_DONE"),
        call(Turn::text(""), "THIRD"),
        Turn::text("TWO_DONE"),
    ]);
    let fixture = McpFixture::new();
    let token = format!("env = {{ TOKEN = \"{SECRET}\" }}");
    let tools = "enabled_tools = [\"a\", \"absent\"]";
    let entries = fixture.entry("a", "", tools) + &fixture.entry("b", "refuse", &token);
    let workspace = tempfile::tempdir().unwrap();
    let home = home(&mock.api_base_url(), &entries, "");
    let session = launch(&home, workspace.path());
    let expect = |what: &str, shown: &[&str]| {
        let settled =
            |pane: &str| shown.iter().all(|text| pane.contains(text)) && !pane.contains("Thinking");
        let pane = session.capture_until(TIMEOUT, settled);
        assert!(settled(&pane), "{what}:\n{pane}");
        assert!(!pane.contains(SECRET), "{pane}");
        pane
    };
    let submit = |text: &str| {
        session.send_text(text).unwrap();
        session.send_enter().unwrap();
    };
    let query = |query: &str| ("a".to_string(), json!({ "q": query }));

    expect("the start", &["│ ❯", "skipped MCP server `b`"]);
    submit("go");
    let first = expect(
        "the first call",
        &["Call MCP tool? (1 of 2)", "Approve once"],
    );
    assert!(first.contains("\"q\": \"FIRST\"") && !first.contains("for this session"));
    session.answer_approval("1").unwrap();
    let second = expect("the second call", &["Call MCP tool? (2 of 2)"]);
    assert!(second.contains("\"q\": \"SECOND\""), "{second}");
    session.answer_approval("2").unwrap();
    expect("the end of the first turn", &["ONE_DONE", "│ ❯"]);
    assert_eq!(fixture.calls("a"), [query("FIRST")]);

    submit("again");
    expect("a later call", &["Call MCP tool?", "\"q\": \"THIRD\""]);
    assert_eq!(fixture.calls("a").len(), 1);
    session.answer_approval("1").unwrap();
    expect("the end of the second turn", &["TWO_DONE", "│ ❯"]);
    assert_eq!(fixture.calls("a"), [query("FIRST"), query("THIRD")]);

    submit("/mcp");
    let connected = "a (stdio): connected, 1 tool";
    // The warning at the start words it differently.
    let skipped = "skipped tool `absent`: ";
    expect("the status", &[connected, skipped, "b (stdio): failed: "]);
    let server = fixture.wait_for("a.server", 1).remove(0);
    server.signal("KILL");
    server.wait_for_end();
    submit("/mcp");
    expect("a closed connection", &["a (stdio): connection closed"]);
    assert_eq!(mock.requests().len(), 4, "/mcp asked the model");
    quit(&session);
    assert!(!logs(home.path()).contains(SECRET));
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
fn a_signal_ends_the_session_and_its_servers_and_restores_the_terminal() {
    if !require_tmux("MCP servers and signals") {
        return;
    }
    for_each_signal(|signal| {
        let fixture = McpFixture::new();
        let workspace = tempfile::tempdir().unwrap();
        let home = home(NO_MODEL, &fixture.entry("a", STUBBORN, ""), "");
        let session = launch(&home, workspace.path());
        wait_for_composer(&session);
        let processes = both(&fixture);
        send(home.path(), signal).unwrap();
        assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + signal));
        assert_eq!(returned_code(home.path()), Some(128 + signal));
        assert!(!processes.iter().any(FixtureProcess::is_alive));

        let terminal = std::fs::File::open(terminal(&session)).unwrap();
        let settings = Command::new("stty").arg("-a").stdin(terminal).output();
        let settings = String::from_utf8(settings.unwrap().stdout).unwrap();
        assert!(settings.contains(" icanon"), "{settings}");
    });
}

#[test]
fn a_signal_ends_a_session_whose_servers_are_starting() {
    if !require_tmux("starting MCP servers and signals") {
        return;
    }
    for_each_signal(|signal| {
        let fixture = McpFixture::new();
        let workspace = tempfile::tempdir().unwrap();
        let entry = fixture.entry("a", &format!("silent {STUBBORN}"), LONG_STARTUP);
        let home = home(NO_MODEL, &entry, "");
        let session = launch(&home, workspace.path());
        let processes = both(&fixture);
        send(home.path(), signal).unwrap();
        assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + signal));
        assert_eq!(returned_code(home.path()), Some(128 + signal));
        processes.iter().for_each(FixtureProcess::wait_for_end);
    });
}

#[test]
fn without_servers_every_signal_cleans_up_the_tui() {
    if !require_tmux("signals without MCP servers") {
        return;
    }
    for_each_signal(|signal| {
        let workspace = tempfile::tempdir().unwrap();
        let home = home(NO_MODEL, "", "");
        let session = launch(&home, workspace.path());
        wait_for_composer(&session);
        send(home.path(), signal).unwrap();
        assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + signal));
        assert_eq!(returned_code(home.path()), Some(128 + signal));
    });
}

#[test]
fn a_signal_during_the_end_of_one_session_ends_pluto_before_the_next_one() {
    if !require_tmux("MCP servers and a signal during /resume") {
        return;
    }
    let mock = MockLlm::serving(&[Turn::text("FIRST_REPLY")]);
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let entry = fixture.entry("a", "ignore-eof report-term", "");
    let home = home(&mock.api_base_url(), &entry, "");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    prompt_and_resume(&session);
    // The first session is ending from here on.
    let server = fixture.wait_for("a.ended", 1);
    // More of them neither shorten nor change the end.
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        send(home.path(), signal).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + libc::SIGTERM));
    assert_eq!(fixture.processes("a.terminated"), server);
    assert_eq!(fixture.processes("a.server"), server);
}

#[test]
fn a_signal_after_the_end_of_one_session_ends_pluto_before_the_next_one() {
    if !require_tmux("MCP servers and a signal after /resume") {
        return;
    }
    let mock = MockLlm::serving(&[Turn::text("FIRST_REPLY")]);
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let entry = fixture.entry("a", "grandchild", "");
    let home = home(&mock.api_base_url(), &entry, "");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    // Pluto reads this file between two sessions, and a pipe holds it there.
    let path = home.path().join(".pluto/credentials.toml");
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: the name is a string that ends with a zero byte.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    prompt_and_resume(&session);
    let pipe = until("Pluto to read its credentials", || {
        let mut options = std::fs::File::options();
        options.write(true).custom_flags(libc::O_NONBLOCK);
        options.open(&path).ok()
    });
    assert_all_ended_on_request(&fixture, 1);
    send(home.path(), libc::SIGTERM).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    std::fs::remove_file(&path).unwrap();
    drop(pipe);
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + libc::SIGTERM));
    assert_eq!(fixture.processes("a.server").len(), 1);
}

/// A closed terminal sends the hangup itself. It also fails all input and
/// output.
fn assert_ends_with_its_terminal(session: &TmuxSession, home: &IsolatedHome) {
    session.run_checked(&["kill-server"]).unwrap();
    let code = until("the end of Pluto", || returned_code(home.path()));
    assert_eq!(code, 128 + libc::SIGHUP);
}

#[test]
fn a_closed_terminal_ends_the_session_and_its_servers() {
    if !require_tmux("MCP servers and a closed terminal") {
        return;
    }
    // Without a turn nothing is drawn, so only the signal tells.
    for has_turn in [false, true] {
        let model = silent_model();
        let fixture = McpFixture::new();
        let workspace = tempfile::tempdir().unwrap();
        let entry = fixture.entry("a", "grandchild", "");
        let home = home(&model.api_base_url(), &entry, "");
        let session = launch(&home, workspace.path());
        wait_for_composer(&session);
        if has_turn {
            prompt_a_silent_model(&session, &model);
        }
        assert_ends_with_its_terminal(&session, &home);
        assert_all_ended_on_request(&fixture, 1);
    }
}

#[test]
fn a_closed_terminal_ends_a_session_whose_servers_are_starting() {
    if !require_tmux("starting MCP servers and a closed terminal") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let entry = fixture.entry("a", &format!("silent {STUBBORN}"), LONG_STARTUP);
    let home = home(NO_MODEL, &entry, "");
    let session = launch(&home, workspace.path());
    let processes = both(&fixture);
    assert_ends_with_its_terminal(&session, &home);
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[test]
fn a_closed_terminal_cancels_a_run_and_ends_its_servers() {
    if !require_tmux("`pluto run` and a closed terminal") {
        return;
    }
    let model = silent_model();
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let home = IsolatedHome::openai(&model.api_base_url());
    configure(
        &home,
        &fixture.entry("a", "grandchild", ""),
        &run_args(&home),
    );
    let session = launch(&home, workspace.path());
    until("a request to the model", || {
        (!model.requests().is_empty()).then_some(())
    });
    assert_ends_with_its_terminal(&session, &home);
    assert_terminal_status(&home, "cancelled");
    assert_all_ended_on_request(&fixture, 1);
}

fn terminal(session: &TmuxSession) -> String {
    let args = ["display-message", "-p", "-t", &session.pane, "#{pane_tty}"];
    let output = session.run_checked(&args).unwrap();
    String::from_utf8(output.stdout).unwrap().trim().into()
}

/// A terminal that is still there but takes no more output, until this is
/// dropped.
struct BlockedTerminal {
    tmux: libc::pid_t,
}

impl BlockedTerminal {
    fn of(session: &TmuxSession) -> Self {
        let path = terminal(session);
        let output = session.run_checked(&["display-message", "-p", "#{pid}"]);
        let tmux = String::from_utf8(output.unwrap().stdout).unwrap();
        let blocked = Self {
            tmux: tmux.trim().parse().unwrap(),
        };
        blocked.send(libc::SIGSTOP);
        let mut terminal = std::fs::File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .unwrap();
        let full = loop {
            if let Err(error) = terminal.write(&[b'.'; 64]) {
                break error;
            }
        };
        assert_eq!(full.kind(), std::io::ErrorKind::WouldBlock);
        blocked
    }

    fn send(&self, signal: i32) {
        // SAFETY: `kill` touches no memory. The process is the tmux server of
        // this test, which ends only after this.
        assert_eq!(unsafe { libc::kill(self.tmux, signal) }, 0);
    }
}

impl Drop for BlockedTerminal {
    fn drop(&mut self) {
        self.send(libc::SIGCONT);
    }
}

#[test]
fn a_terminal_that_takes_no_more_output_delays_the_end_but_does_not_stop_it() {
    if !require_tmux("MCP servers and a blocked terminal") {
        return;
    }
    let model = MockLlm::serving_in_order(&[
        Turn::text("FIRST_REPLY"),
        Turn::text("late").wait_for_disconnect(NEVER_MS),
    ]);
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let entry = fixture.entry("a", STUBBORN, "");
    let home = home(&model.api_base_url(), &entry, "");
    let session = launch(&home, workspace.path());
    wait_for_composer(&session);
    // What limits the end of the first session must not end the second one.
    prompt_and_resume(&session);
    session.capture_until(TIMEOUT, |pane| !pane.contains("Resume a past session"));
    fixture.wait_for("a.server", 2);
    wait_for_composer(&session);
    // The spinner of a turn is drawn all the time.
    prompt_a_silent_model(&session, &model);
    let blocked = BlockedTerminal::of(&session);
    std::thread::sleep(Duration::from_secs(1));
    assert_ends_by_force(&session, &home, &fixture, blocked);
}

#[test]
fn a_run_that_cannot_write_its_warnings_still_ends_on_a_signal() {
    if !require_tmux("`pluto run` and a blocked terminal") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let home = IsolatedHome::openai(NO_MODEL);
    let config = std::fs::read_to_string(home.path().join(".pluto/config.toml")).unwrap();
    let missing = "\n[access]\nextra_read_roots = [\"/no/such/folder\"]\n";
    let home = home.with_home_file(".pluto/config.toml", &(config + missing));
    let entry = fixture.entry("a", &format!("wait {STUBBORN}"), LONG_STARTUP);
    configure(&home, &entry, &run_args(&home));
    let session = launch(&home, workspace.path());
    both(&fixture);
    let blocked = BlockedTerminal::of(&session);
    fixture.release("a");
    // Long enough for the startup to end. An earlier signal would end Pluto in
    // the orderly way.
    std::thread::sleep(Duration::from_secs(2));
    assert_ends_by_force(&session, &home, &fixture, blocked);
}

fn assert_ends_by_force(
    session: &TmuxSession,
    home: &IsolatedHome,
    fixture: &McpFixture,
    blocked: BlockedTerminal,
) {
    send(home.path(), libc::SIGTERM).unwrap();
    // Not `wait_for_exit`, which asks tmux for the pane if it fails.
    let deadline = Instant::now() + Duration::from_secs(45);
    while !session.exit_status_exists() {
        assert!(Instant::now() < deadline, "Pluto is still running");
        std::thread::sleep(Duration::from_millis(40));
    }
    for role in ["a.server", "a.grandchild"] {
        let processes = fixture.processes(role);
        assert!(!processes.iter().any(FixtureProcess::is_alive), "{role}");
    }
    drop(blocked);
    assert_eq!(session.wait_for_exit(TIMEOUT), Ok(128 + libc::SIGTERM));
    // Its thread never got to the end.
    assert_eq!(returned_code(home.path()), None);
}

#[test]
fn a_session_that_ignored_a_hangup_from_the_start_survives_it() {
    if !require_tmux("MCP servers and an ignored SIGHUP") {
        return;
    }
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let home = home(NO_MODEL, &fixture.entry("a", "grandchild", ""), "");
    let session = launch_after("trap '' HUP", &home, workspace.path());
    wait_for_composer(&session);
    send(home.path(), libc::SIGHUP).unwrap();
    quit(&session);
    assert_all_ended_on_request(&fixture, 1);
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
    send(home.path(), libc::SIGKILL).unwrap();
    server.wait_for_end();
    assert_eq!(fixture.processes("a.ended"), [server]);
}
