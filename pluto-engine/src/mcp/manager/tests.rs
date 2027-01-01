//! Real processes, started from `tests/fixtures/mcp_server.sh`.

use std::time::Instant as StdInstant;

use serde_json::Map;

use super::*;
use crate::mcp::{McpCallResult, McpConfigError, McpResultBlock, McpServerState, is_library_log};
use crate::mcp_fixture::{FixtureProcess, McpFixture, link_shell, runtime_input};

mod over_http;

const SECRET: &str = "SECRET-of-the-server";
const UNRELATED_SECRET: &str = "SECRET-of-the-user";
const TOKEN: &str = "env = { TOKEN = \"${env:MY_TOKEN}\" }";
const STUBBORN: &str = "ignore-term ignore-eof grandchild";
/// So that a wait for the server to end by itself is noticed.
const LESS_THAN_A_GRACE: Duration = Duration::from_millis(1500);

fn servers(entries: &[String]) -> McpServerSet {
    runtime_input(&entries.concat()).servers
}

#[test]
fn one_bad_client_server_keeps_good_session_servers_admitted() {
    let workspace = tempfile::tempdir().unwrap();
    let config = McpConfig::default();
    let project = McpProjectConfig::read(workspace.path(), &config);
    let session_servers = vec![
        McpLiteralServer::stdio("good", "npx", Vec::new(), Vec::new()),
        McpLiteralServer::stdio("bad", "relative/path", Vec::new(), Vec::new()),
    ];
    let input = McpRuntimeInput::builder(&config, Vec::new())
        .with_project(project)
        .with_session_servers(session_servers)
        .build()
        .unwrap();

    assert!(input.starts_servers());
    assert_eq!(input.servers.servers.len(), 1);
    assert_eq!(input.servers.servers[0].0, McpServerSource::AcpSession);
    assert_eq!(input.servers.servers[0].1.key().as_str(), "good");
    assert_eq!(input.servers.failures.len(), 1);
    assert_eq!(input.servers.failures[0].server(), "bad");
    assert_eq!(
        input.servers.failures[0].sources(),
        &std::collections::BTreeSet::from([McpServerSource::AcpSession])
    );
    assert_eq!(
        input.servers.failures[0].reason(),
        &McpServerError::Config(McpConfigError::RelativeCommandPath)
    );
    assert_eq!(input.untrusted_project_servers().count(), 0);
}

#[test]
fn disabled_mcp_config_disables_client_server_candidates() {
    let workspace = tempfile::tempdir().unwrap();
    let config: McpConfig = toml::from_str("enabled = false\n").unwrap();
    let project = McpProjectConfig::read(workspace.path(), &config);
    let input = McpRuntimeInput::builder(&config, Vec::new())
        .with_project(project)
        .with_session_servers(vec![McpLiteralServer::stdio(
            "docs",
            "npx",
            Vec::new(),
            Vec::new(),
        )])
        .build()
        .unwrap();
    assert!(!input.starts_servers());
}

#[test]
fn client_server_admission_is_independent_of_builder_step_order() {
    let config: McpConfig =
        toml::from_str("[servers.docs]\ntransport = \"stdio\"\ncommand = \"npx\"\n").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let project = McpProjectConfig::read(workspace.path(), &config);
    let client_servers = || {
        vec![McpLiteralServer::stdio(
            "docs",
            "bunx",
            Vec::new(),
            Vec::new(),
        )]
    };

    let project_then_client = McpRuntimeInput::builder(&config, Vec::new())
        .with_project(project.clone())
        .with_session_servers(client_servers())
        .build()
        .unwrap();
    let client_then_project = McpRuntimeInput::builder(&config, Vec::new())
        .with_session_servers(client_servers())
        .with_project(project)
        .build()
        .unwrap();

    assert_eq!(project_then_client.servers, client_then_project.servers);
    assert!(!project_then_client.starts_servers());
    assert_eq!(project_then_client.servers.failures.len(), 1);
    assert_eq!(
        project_then_client.servers.failures[0].reason(),
        &McpServerError::DuplicateKey
    );
}

fn user() -> UserEnvironment {
    let path = std::env::var("PATH").unwrap();
    UserEnvironment::from_pairs(&[
        ("PATH", &path),
        ("MY_TOKEN", SECRET),
        ("OTHER_TOKEN", UNRELATED_SECRET),
    ])
}

async fn start(entries: &[String]) -> McpRuntime {
    let workspace = tempfile::tempdir().unwrap();
    McpRuntime::start_for(servers(entries), Vec::new(), workspace.path(), &user()).await
}

/// One server, which has to start.
async fn start_one(entry: String) -> McpRuntime {
    let runtime = start(&[entry]).await;
    assert_eq!(runtime.failures, []);
    runtime
}

/// Why the only server cannot be used.
async fn failure_of(entry: String) -> McpServerError {
    let runtime = start(&[entry]).await;
    assert!(runtime.servers.is_empty() && runtime.manager.servers.is_empty());
    let [failure] = runtime.failures.as_slice() else {
        panic!("{:?}", runtime.failures);
    };
    failure.reason().clone()
}

fn names(runtime: &McpRuntime) -> Vec<&str> {
    runtime.servers.iter().map(|it| it.key.as_str()).collect()
}

async fn call(runtime: &McpRuntime) -> Result<McpCallResult, McpError> {
    let connection = &runtime.servers[0].session.connection;
    connection.call_tool("t", Map::new()).await
}

/// The server `a` and its background process, both alive.
fn both(fixture: &McpFixture) -> [FixtureProcess; 2] {
    let found = ["a.server", "a.grandchild"].map(|role| fixture.wait_for(role, 1).remove(0));
    for process in &found {
        assert!(process.is_alive(), "{process:?}");
    }
    found
}

fn assert_gone(processes: &[FixtureProcess]) {
    for process in processes {
        assert!(!process.is_alive(), "{process:?} is alive");
    }
}

#[tokio::test]
async fn a_server_runs_in_the_workspace_and_offers_its_tools() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join("bin")).unwrap();
    link_shell(workspace.path(), "serve");
    link_shell(workspace.path(), "bin/serve");
    for command in ["/bin/sh", "sh", "./serve", "bin/serve"] {
        let fixture = McpFixture::new();
        let entry = fixture.entry_with_command(command, "a", "directory", "");
        let runtime =
            McpRuntime::start_for(servers(&[entry]), Vec::new(), workspace.path(), &user()).await;
        assert_eq!(runtime.failures, [], "{command}");
        let [server] = runtime.servers.as_slice() else {
            panic!("{command}: {:?}", runtime.servers);
        };
        assert_eq!(server.key.as_str(), "a");
        assert_eq!(server.source, McpServerSource::GlobalConfig);
        let tools = &server.session.tools.tools;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].wire_name(), "a");
        let directory = fixture.wait_for_report("a.directory");
        let expected = workspace.path().canonicalize().unwrap();
        assert_eq!(Path::new(directory.trim_end()), expected);
        assert_eq!(runtime.manager.shutdown().await, []);
    }
}

#[tokio::test]
async fn shutdown_ends_the_server_and_its_background_process() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", "grandchild", "")).await;
    let processes = both(&fixture);

    assert_eq!(runtime.manager.shutdown().await, []);
    assert_gone(&processes);
    // It was asked to end before anything was killed.
    assert_eq!(fixture.processes("a.ended"), processes[..1]);

    assert_eq!(call(&runtime).await, Err(McpError::ConnectionClosed));
    let second = StdInstant::now();
    assert_eq!(runtime.manager.shutdown().await, []);
    assert!(second.elapsed() < LESS_THAN_A_GRACE);
}

#[tokio::test]
async fn a_server_that_ignores_its_input_can_still_end_by_itself_on_sigterm() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", "ignore-eof report-term", "")).await;
    let server = fixture.wait_for("a.server", 1);
    assert_eq!(runtime.manager.shutdown().await, []);
    assert_gone(&server);
    assert_eq!(fixture.processes("a.terminated"), server);
}

#[tokio::test]
async fn servers_that_ignore_their_input_and_sigterm_are_killed_all_at_once() {
    let fixture = McpFixture::new();
    let entries = ["a", "b", "c"].map(|name| fixture.entry(name, STUBBORN, ""));
    let runtime = start(&entries).await;
    assert_eq!(names(&runtime), ["a", "b", "c"]);
    let processes: Vec<_> = ["a", "b", "c"]
        .iter()
        .flat_map(|name| [format!("{name}.server"), format!("{name}.grandchild")])
        .flat_map(|role| fixture.wait_for(&role, 1))
        .collect();
    assert!(processes.iter().all(FixtureProcess::is_alive));

    let started = StdInstant::now();
    assert_eq!(runtime.manager.shutdown().await, []);
    // One after the other would take three times both graces.
    assert!(started.elapsed() < SHUTDOWN_LIMIT);
    assert_eq!(processes.len(), 6);
    assert_gone(&processes);
}

#[tokio::test]
async fn a_server_that_did_not_stop_in_time_is_named_and_can_be_stopped_again() {
    // The kill can take effect before the last look, so this can need a retry.
    for _ in 0..20 {
        let fixture = McpFixture::new();
        let good = fixture.entry("b", "", "");
        let runtime = start(&[fixture.entry("a", STUBBORN, ""), good]).await;
        let processes = both(&fixture);
        let started = StdInstant::now();
        let running = runtime.manager.shutdown_within(Duration::ZERO).await;
        assert!(started.elapsed() < LESS_THAN_A_GRACE);
        assert_eq!(runtime.manager.shutdown().await, []);
        assert_gone(&processes);
        if running.iter().any(|server| server.as_str() == "a") {
            return;
        }
    }
    panic!("the server was never named");
}

#[tokio::test]
async fn the_limit_holds_also_while_a_server_uses_its_graces() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", STUBBORN, "")).await;
    let processes = both(&fixture);
    let limit = Duration::from_millis(500);
    let started = StdInstant::now();
    runtime.manager.shutdown_within(limit).await;
    assert!(started.elapsed() < LESS_THAN_A_GRACE);
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[tokio::test]
async fn dropping_the_manager_kills_everything_without_waiting() {
    for behavior in ["grandchild", STUBBORN] {
        let fixture = McpFixture::new();
        let runtime = start_one(fixture.entry("a", behavior, "")).await;
        let processes = both(&fixture);
        let started = StdInstant::now();
        drop(runtime);
        assert!(started.elapsed() < LESS_THAN_A_GRACE);
        processes.iter().for_each(FixtureProcess::wait_for_end);
    }
}

#[test]
fn dropping_the_manager_works_after_the_end_of_the_async_runtime() {
    let fixture = McpFixture::new();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let runtime = tokio.block_on(start_one(fixture.entry("a", STUBBORN, "")));
    let processes = both(&fixture);
    drop(tokio);
    assert!(processes.iter().all(FixtureProcess::is_alive));
    drop(runtime);
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[tokio::test]
async fn a_dropped_shutdown_leaves_no_process_once_the_manager_is_gone() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", STUBBORN, "")).await;
    let processes = both(&fixture);
    let cut = tokio::time::timeout(Duration::from_millis(200), runtime.manager.shutdown());
    assert!(cut.await.is_err());
    drop(runtime);
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[tokio::test]
async fn a_server_that_never_answers_is_gone_after_its_timeout() {
    let after = Duration::from_secs(1);
    for (behavior, expected) in [
        (
            "silent grandchild ignore-term ignore-eof",
            McpServerError::Handshake(McpError::TimedOut { after }),
        ),
        (
            "silent-list grandchild",
            McpServerError::ListTools(McpError::TimedOut { after }),
        ),
    ] {
        let fixture = McpFixture::new();
        let entry = fixture.entry("a", behavior, "startup_timeout_secs = 1");
        assert_eq!(failure_of(entry).await, expected);
        for role in ["a.server", "a.grandchild"] {
            assert_gone(&fixture.wait_for(role, 1));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_startup_leaves_no_process() {
    let fixture = McpFixture::new();
    // One is still starting and the other one is ready.
    let entries = [
        fixture.entry("a", "silent grandchild ignore-term ignore-eof", ""),
        fixture.entry("b", "grandchild", ""),
    ];
    let starting = tokio::spawn(async move { start(&entries).await });
    let mut processes = both(&fixture).to_vec();
    processes.extend(fixture.wait_for("b.server", 1));
    processes.extend(fixture.wait_for("b.grandchild", 1));
    fixture.wait_for_report("b.listed");

    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[tokio::test]
async fn a_server_that_refuses_or_ends_at_once_is_a_failure_without_processes() {
    let refused = McpError::Rejected {
        code: -32000,
        message: "bad token ".into(),
    };
    // The background process holds the output open, and it could be the one that
    // answers: `sh -c "server &"` is such a command.
    let after = Duration::from_secs(1);
    for (behavior, background, expected) in [
        ("exit-at-once", 0, McpError::ConnectionClosed),
        ("exit-at-once grandchild", 1, McpError::TimedOut { after }),
        ("refuse grandchild", 1, refused),
    ] {
        let fixture = McpFixture::new();
        let entry = fixture.entry("a", behavior, "startup_timeout_secs = 1");
        let expected = McpServerError::Handshake(expected);
        assert_eq!(failure_of(entry).await, expected, "{behavior}");
        assert_gone(&fixture.wait_for("a.server", 1));
        assert_gone(&fixture.wait_for("a.grandchild", background));
    }
}

#[tokio::test]
async fn a_missing_command_is_a_failure_that_does_not_quote_it() {
    let fixture = McpFixture::new();
    for command in [
        "no-such-command-SECRET",
        "./no-such-SECRET",
        "/no/such-SECRET",
    ] {
        let entry = fixture.entry_with_command(command, "a", "", "");
        let shown = failure_of(entry).await.to_string();
        assert_eq!(
            shown,
            "its command could not be started: No such file or directory (os error 2)"
        );
    }
}

#[tokio::test]
async fn nothing_starts_without_an_enabled_server() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let broken = "[mcp.servers.broken]\ntransport = \"none\"\n".to_string();
    let web = "[mcp.servers.web]\ntransport = \"http\"\nurl = \"http://127.0.0.1:9\"\n";
    let http = format!("{web}enabled = false\n");
    let input = |entries: &[&String]| {
        let entries: String = entries.iter().map(|entry| entry.as_str()).collect();
        runtime_input(&entries)
    };
    let none = "[mcp]\nenabled = false\n".to_string();
    let on = fixture.entry("a", "", "");
    let off = fixture.entry("a", "", "enabled = false");
    let disabled = "a: disabled (stdio)";
    for (input, expected) in [
        (McpRuntimeInput::default(), &[][..]),
        (
            input(&[&none, &on, &broken]),
            &[disabled, "broken: disabled (?)"],
        ),
        (
            input(&[&off, &broken, &http]),
            &[disabled, "broken: failed (?)", "web: disabled (http)"],
        ),
    ] {
        assert!(!input.starts_servers());
        assert_eq!(input.startup_notice(), None);
        let runtime = McpRuntime::start(input, workspace.path()).await;
        assert!(runtime.servers.is_empty() && runtime.manager.servers.is_empty());
        assert_eq!(states(&runtime), expected);
        assert_eq!(runtime.manager.shutdown().await, []);
    }
    assert_eq!(fixture.processes("a.server"), []);
    assert!(input(&[&on]).starts_servers());
    let remote = input(&[&web.to_string()]);
    assert!(remote.starts_servers());
    let notice = remote.startup_notice().unwrap();
    assert!(
        notice.starts_with("Starting the MCP server web "),
        "{notice}"
    );
}

/// Each server of the status as `name: state (transport)`.
fn states(runtime: &McpRuntime) -> Vec<String> {
    let state = |state: &McpServerState| match state {
        McpServerState::Connected { tools } => format!("connected, {tools}"),
        McpServerState::Closed { tools } => format!("closed, {tools}"),
        McpServerState::Unreached { tools } => format!("unreached, {tools}"),
        McpServerState::Failed(_) => "failed".to_string(),
        McpServerState::Disabled => "disabled".to_string(),
        McpServerState::Untrusted => "untrusted".to_string(),
    };
    runtime
        .status()
        .iter()
        .map(|server| {
            let transport = server
                .transport
                .map_or_else(|| "?".to_string(), |kind| kind.to_string());
            format!("{}: {} ({transport})", server.name, state(&server.state))
        })
        .collect()
}

fn write_project(workspace: &Path, servers: serde_json::Value) -> McpProjectConfig {
    std::fs::write(
        workspace.join(".mcp.json"),
        serde_json::json!({ "mcpServers": servers }).to_string(),
    )
    .unwrap();
    McpProjectConfig::read(workspace, &McpConfig::default())
}

fn project_stdio_entry(fixture: &McpFixture, name: &str) -> serde_json::Value {
    fixture.project_stdio_entry(name, "")
}

#[tokio::test]
async fn only_an_exact_name_and_fingerprint_approval_starts_project_stdio() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let project = write_project(
        workspace.path(),
        serde_json::json!({
            "docs": project_stdio_entry(&fixture, "docs")
        }),
    );
    assert_eq!(project.failures(), []);
    let server = &project.servers()[0];
    let fingerprint = server.trust_fingerprint().unwrap();

    for approved in [
        Vec::new(),
        vec![("docs".to_string(), "0".repeat(64))],
        vec![("another-name".to_string(), fingerprint.clone())],
    ] {
        let input = McpRuntimeInput::with_project(&McpConfig::default(), project.clone(), approved)
            .unwrap();
        let runtime = McpRuntime::start(input, workspace.path()).await;
        assert_eq!(
            fixture.processes("docs.server"),
            [],
            "unapproved server started"
        );
        assert!(runtime.servers.is_empty());
        assert_eq!(states(&runtime), ["docs: untrusted (stdio)"]);
        assert_eq!(runtime.manager.shutdown().await, []);
    }

    let input = McpRuntimeInput::with_project(
        &McpConfig::default(),
        project,
        [("docs".to_string(), fingerprint)],
    )
    .unwrap();
    let runtime = McpRuntime::start(input, workspace.path()).await;
    assert_eq!(names(&runtime), ["docs"]);
    assert_eq!(fixture.wait_for("docs.server", 1).len(), 1);
    assert_eq!(runtime.manager.shutdown().await, []);
}

#[tokio::test]
async fn an_unapproved_project_server_does_not_execute_its_command() {
    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("unapproved-command-ran");
    let project = write_project(
        workspace.path(),
        serde_json::json!({
            "docs": {
                "command": "/bin/sh",
                "args": ["-c", "touch \"$1\"", "sh", marker.display().to_string()],
                "startup_timeout_secs": 1
            }
        }),
    );
    let fingerprint = project.servers()[0].trust_fingerprint().unwrap();
    for approved in [
        Vec::new(),
        vec![("docs".to_string(), "0".repeat(64))],
        vec![("another-name".to_string(), fingerprint)],
    ] {
        let input = McpRuntimeInput::with_project(&McpConfig::default(), project.clone(), approved)
            .unwrap();

        let runtime = McpRuntime::start(input, workspace.path()).await;

        assert!(!marker.exists());
        assert_eq!(states(&runtime), ["docs: untrusted (stdio)"]);
        assert_eq!(runtime.manager.shutdown().await, []);
    }
}

#[tokio::test]
async fn unapproved_or_mismatched_project_http_entries_make_no_connection() {
    use crate::mcp_http::{HttpFixture, Server};

    let http = HttpFixture::serving(Server::default());
    let workspace = tempfile::tempdir().unwrap();
    let project = write_project(
        workspace.path(),
        serde_json::json!({ "remote": { "url": http.url() } }),
    );
    let fingerprint = project.servers()[0].trust_fingerprint().unwrap();
    for approved in [
        Vec::new(),
        vec![("remote".to_string(), "f".repeat(64))],
        vec![("elsewhere".to_string(), fingerprint.clone())],
    ] {
        let input = McpRuntimeInput::with_project(&McpConfig::default(), project.clone(), approved)
            .unwrap();
        let runtime = McpRuntime::start(input, workspace.path()).await;
        assert!(runtime.servers.is_empty());
        assert!(http.requests().is_empty());
        assert_eq!(runtime.manager.shutdown().await, []);
    }

    let input = McpRuntimeInput::with_project(
        &McpConfig::default(),
        project,
        [("remote".to_string(), fingerprint)],
    )
    .unwrap();
    let runtime = McpRuntime::start(input, workspace.path()).await;
    assert_eq!(runtime.servers.len(), 1);
    assert_eq!(http.received("initialize").len(), 1);
    assert_eq!(runtime.manager.shutdown().await, []);
}

#[tokio::test]
async fn disabled_project_input_reports_disabled_without_an_untrusted_warning() {
    let workspace = tempfile::tempdir().unwrap();
    let project = write_project(
        workspace.path(),
        serde_json::json!({ "docs": { "command": "/no/such/project-mcp-command" } }),
    );
    let disabled: McpConfig = toml::from_str("enabled = false\n").unwrap();
    for (config, offline) in [(disabled, false), (McpConfig::default(), true)] {
        let input = McpRuntimeInput::with_project(&config, project.clone(), Vec::new()).unwrap();
        let input = if offline {
            input.with_enabled(false)
        } else {
            input
        };
        assert!(!input.starts_servers());
        assert_eq!(input.startup_notice(), None);

        let runtime = McpRuntime::start(input, workspace.path()).await;
        assert_eq!(runtime.status().len(), 1);
        assert_eq!(runtime.status()[0].name, "docs");
        assert_eq!(runtime.status()[0].state, McpServerState::Disabled);
        assert!(runtime.untrusted.is_empty());
        assert!(runtime.failures.is_empty());
    }

    let disabled: McpConfig = toml::from_str("enabled = false\n").unwrap();
    let input = McpRuntimeInput::with_project(&disabled, project, Vec::new())
        .unwrap()
        .with_enabled(true);
    assert!(!input.starts_servers());

    let disabled_with_server: McpConfig = toml::from_str(
        "enabled = false\n[servers.docs]\ntransport = \"stdio\"\ncommand = \"run\"\n",
    )
    .unwrap();
    let input = McpRuntimeInput::from(&disabled_with_server).with_enabled(true);
    assert!(!input.starts_servers());
}

#[tokio::test]
async fn only_approved_project_references_are_hidden_after_a_start_failure() {
    const UNAPPROVED: &str = "PLUTO_UNAPPROVED_PROJECT_MCP_TEST_VAR";
    const APPROVED: &str = "PLUTO_APPROVED_PROJECT_MCP_TEST_VAR";
    let workspace = tempfile::tempdir().unwrap();
    let project = write_project(
        workspace.path(),
        serde_json::json!({
            "unapproved": {
                "command": "run",
                "env": { "TOKEN": format!("${{env:{UNAPPROVED}}}") }
            },
            "approved": {
                "command": "no-such-project-mcp-command",
                "env": { "TOKEN": format!("${{env:{APPROVED}}}") }
            }
        }),
    );
    let fingerprint = project.servers()[0].trust_fingerprint().unwrap();
    let input = McpRuntimeInput::with_project(
        &McpConfig::default(),
        project,
        [("approved".to_string(), fingerprint)],
    )
    .unwrap();
    let hidden: Vec<_> = input.hidden_variables().collect();
    assert_eq!(hidden, [APPROVED]);
    assert!(!hidden.contains(&"PATH".to_string()));
    assert!(!hidden.contains(&"HOME".to_string()));
    let runtime = McpRuntime::start(input, workspace.path()).await;
    assert_eq!(runtime.failures.len(), 1);
    assert_eq!(runtime.failures[0].server(), "approved");
    assert_eq!(runtime.manager.shutdown().await, []);
}

#[test]
fn a_project_name_also_used_in_config_toml_is_rejected_and_offered_no_approval() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        "[mcp.servers.docs]\ntransport = \"stdio\"\ncommand = \"run\"\nenv = { TOKEN = \"${env:GLOBAL_MCP_TEST_SECRET}\" }\n",
    )
    .unwrap();
    let config = crate::config::EngineConfig::load(&config_path).unwrap();
    let project = write_project(
        workspace.path(),
        serde_json::json!({
            "docs": {
                "command": "run",
                "env": { "TOKEN": "${env:PROJECT_MCP_TEST_SECRET}" }
            }
        }),
    );
    let fingerprint = project.servers()[0].trust_fingerprint().unwrap();
    let input =
        McpRuntimeInput::with_project(&config.mcp, project, [("docs".to_string(), fingerprint)])
            .unwrap();
    assert!(!input.starts_servers());
    assert_eq!(input.untrusted_project_servers().count(), 0);
    assert_eq!(
        input.hidden_variables().collect::<Vec<_>>(),
        ["GLOBAL_MCP_TEST_SECRET"]
    );
    assert!(
        input
            .servers
            .failures
            .iter()
            .any(|failure| matches!(failure.reason(), McpServerError::DuplicateKey))
    );
    assert_eq!(fixture.processes("docs.server"), []);
}

#[tokio::test]
async fn the_status_tells_a_closed_connection_from_an_open_one() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", "", "")).await;
    assert_eq!(states(&runtime), ["a: connected, 0 (stdio)"]);

    let server = fixture.wait_for("a.server", 1).remove(0);
    server.signal("KILL");
    let deadline = StdInstant::now() + Duration::from_secs(30);
    while states(&runtime) != ["a: closed, 0 (stdio)"] {
        assert!(StdInstant::now() < deadline, "{:?}", states(&runtime));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(runtime.manager.shutdown().await, []);
}

#[test]
fn the_startup_notice_names_what_starts_and_only_counts_the_rest() {
    let fixture = McpFixture::new();
    let notice = |names: &str| {
        let entries: String = names
            .chars()
            .map(|name| fixture.entry(&name.to_string(), "", ""))
            .collect();
        runtime_input(&entries).startup_notice().unwrap()
    };
    assert_eq!(notice("a"), "Starting the MCP server a ...");
    assert_eq!(
        notice("abcde"),
        "Starting the MCP servers a, b, c, d, e ..."
    );
    assert_eq!(
        notice("abcdefg"),
        "Starting the MCP servers a, b, c, d, e, and 2 more ..."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_result_does_not_depend_on_which_server_answers_first() {
    for order in [
        ["a", "b", "c"],
        ["a", "c", "b"],
        ["b", "a", "c"],
        ["b", "c", "a"],
        ["c", "a", "b"],
        ["c", "b", "a"],
    ] {
        let fixture = McpFixture::new();
        let entries = [
            fixture.entry("c", "wait", ""),
            fixture.entry("b", "wait refuse", ""),
            fixture.entry("a", "wait", ""),
            "[mcp.servers.B-broken]\ntransport = \"none\"\n".to_string(),
            "[mcp.servers.d]\ntransport = \"none\"\n".to_string(),
        ];
        let starting = tokio::spawn(async move { start(&entries).await });
        let refusing = fixture.wait_for("b.server", 1);
        for name in ["a", "c"] {
            fixture.wait_for(&format!("{name}.server"), 1);
        }
        for name in order {
            fixture.release(name);
            if name == "b" {
                // It is killed for its answer.
                refusing[0].wait_for_end();
            } else {
                fixture.wait_for_report(&format!("{name}.listed"));
            }
        }
        let runtime = starting.await.unwrap();
        assert_eq!(names(&runtime), ["a", "c"], "{order:?}");
        let failed: Vec<_> = runtime.failures.iter().map(|it| it.server()).collect();
        assert_eq!(failed, ["B-broken", "b", "d"], "{order:?}");
        assert_eq!(runtime.manager.shutdown().await, []);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_server_has_its_own_startup_timeout() {
    let fixture = McpFixture::new();
    let entries = [
        fixture.entry("a", "silent", "startup_timeout_secs = 1"),
        fixture.entry("b", "wait", "startup_timeout_secs = 20"),
    ];
    let starting = tokio::spawn(async move { start(&entries).await });
    let [silent] = <[_; 1]>::try_from(fixture.wait_for("a.server", 1)).unwrap();
    silent.wait_for_end();
    fixture.release("b");
    let runtime = starting.await.unwrap();
    assert_eq!(names(&runtime), ["b"]);
    assert_eq!(runtime.failures.len(), 1);
    assert_eq!(runtime.manager.shutdown().await, []);
}

#[tokio::test]
async fn a_server_can_write_any_amount_to_its_error_output() {
    let fixture = McpFixture::new();
    let behavior = "stderr-burst flood-lines flood-endless";
    let runtime = start_one(fixture.entry("a", behavior, "tool_timeout_secs = 20")).await;
    for _ in 0..3 {
        assert!(call(&runtime).await.is_ok());
    }
    assert_eq!(runtime.manager.shutdown().await, []);
    assert_gone(&fixture.wait_for("a.server", 1));
}

#[tokio::test]
async fn a_server_that_crashed_leaves_nothing_after_the_shutdown() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", "grandchild", "")).await;
    let [server, grandchild] = both(&fixture);
    server.signal("KILL");
    server.wait_for_end();
    assert!(grandchild.is_alive());
    assert_eq!(runtime.manager.shutdown().await, []);
    assert_gone(&[grandchild]);
}

#[tokio::test]
async fn a_server_gets_its_own_values_and_none_of_the_others() {
    let fixture = McpFixture::new();
    let runtime = start_one(fixture.entry("a", "environment", TOKEN)).await;
    let environment = fixture.wait_for_report("a.environment");
    assert!(environment.contains(&format!("TOKEN={SECRET}\n")));
    assert!(!environment.contains(UNRELATED_SECRET), "{environment}");
    // Nothing of this process either, except for what the shell sets by itself.
    let mut names: Vec<_> = environment
        .lines()
        .map(|line| line.split('=').next().unwrap())
        .filter(|name| !["PWD", "OLDPWD", "SHLVL", "_"].contains(name))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["PATH", "TOKEN"]);

    // A result is for the model as the server wrote it.
    let result = call(&runtime).await.unwrap();
    let text = format!("token {SECRET}");
    assert_eq!(result.blocks, [McpResultBlock::Text(text)]);
    assert_eq!(runtime.manager.shutdown().await, []);
}

/// The captured text in two parts: what a host logs, and what it leaves out.
fn split_log(captured: &str) -> (String, String) {
    let (left_out, logged): (Vec<_>, Vec<_>) = captured.lines().partition(|line| {
        line.split_whitespace()
            .any(|word| is_library_log(word.trim_end_matches(':')))
    });
    (logged.join("\n"), left_out.join("\n"))
}

#[test]
fn no_secret_is_in_an_error_a_log_or_debug_output() {
    const ARGUMENT: &str = "SECRET-in-the-entry";
    let mut shown = String::new();
    let captured = crate::log_capture::capture(|| {
        let tokio = tokio::runtime::Runtime::new().unwrap();
        tokio.block_on(async {
            let fixture = McpFixture::new();
            let entries = [
                fixture.entry("a", "stderr-secret", TOKEN),
                fixture.entry("b", "refuse stderr-secret", TOKEN),
                fixture.entry("c", "old-version", TOKEN),
                fixture.entry(
                    "d",
                    "refuse",
                    &format!("env = {{ TOKEN = \"{ARGUMENT}\" }}"),
                ),
                fixture.entry("e", "", "env = { TOKEN = \"${env:MISSING}\" }"),
            ];
            let set = servers(&entries);
            let runtime = start(&entries).await;
            assert_eq!(names(&runtime), ["a"]);
            // The library logs this result.
            assert!(call(&runtime).await.is_ok());
            for failure in &runtime.failures {
                shown.push_str(&format!("{failure}\n"));
            }
            assert_eq!(runtime.manager.shutdown().await, []);
            shown.push_str(&format!("{runtime:?}{set:?}"));
        });
    });
    for expected in [
        "`b` (config.toml): the session could not be started: \
         the server answered with error -32000: bad token <redacted>\n",
        "the server uses protocol version `<redacted>`, which is not supported\n",
        "the environment variable `MISSING` is not set\n",
    ] {
        assert!(shown.contains(expected), "{shown}");
    }
    let (logged, left_out) = split_log(&captured);
    assert_eq!(logged.matches("token <redacted>\\n").count(), 2, "{logged}");
    // Without the filter, the library alone would log it.
    assert!(left_out.contains(SECRET));
    for text in [shown, logged] {
        for secret in [SECRET, UNRELATED_SECRET, ARGUMENT] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[test]
fn an_argument_counts_as_a_secret_also_after_an_equals_sign() {
    let entries = [McpFixture::new().entry("a", "--key=in-the-argument", "")];
    let set = servers(&entries);
    let McpTransport::Stdio(server) = set.servers[0].1.transport() else {
        panic!("a stdio server");
    };
    let environment = ServerEnvironment::resolve(server, &user()).unwrap();
    let secrets = known_secrets(server, &environment);
    assert_eq!(secrets.hide("no in-the-argument"), "no <redacted>");
    assert_eq!(secrets.hide("no --key=in-the-argument"), "no <redacted>");
}

#[test]
fn the_fixture_does_not_take_a_reused_process_id_for_the_same_process() {
    let fixture = McpFixture::new();
    let own = std::process::id();
    let entry = fixture.entry("a", "", "");
    let mut values = entry.split('"');
    let reports = values.find(|value| Path::new(value).is_dir()).unwrap();
    std::fs::write(
        Path::new(reports).join(format!("a.server.{own}")),
        format!("{own} Thu Jan 1 00:00:00 1970\n"),
    )
    .unwrap();
    assert!(!fixture.wait_for("a.server", 1)[0].is_alive());
}
