//! The MCP servers of ACP sessions end with the connection, however it ends.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{Channel, Lines};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use pluto_engine::history::{Message, Role, WorkspaceKey};
use tokio::task::JoinHandle;

use super::*;
use crate::mcp_fixture::{FixtureProcess, McpFixture};
use crate::tests::test_options;

/// Far less than the startup timeout of the servers here.
const SOON: Duration = Duration::from_secs(20);
const LONG_STARTUP: &str = "startup_timeout_secs = 300";

async fn options(entry: &str) -> AcpServeOptions {
    let mut options = test_options().await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, entry).unwrap();
    options.config.mcp = pluto_engine::config::EngineConfig::load(&path).unwrap().mcp;
    options
}

fn project_stdio_entry(fixture: &McpFixture, name: &str) -> serde_json::Value {
    fixture.project_stdio_entry(name, "")
}

fn write_project(workspace: &std::path::Path, fixture: &McpFixture, name: &str) {
    let servers =
        serde_json::Map::from_iter([(name.to_string(), project_stdio_entry(fixture, name))]);
    std::fs::write(
        workspace.join(".mcp.json"),
        serde_json::json!({ "mcpServers": servers }).to_string(),
    )
    .unwrap();
}

fn serve_over_channel(options: AcpServeOptions) -> (JoinHandle<AcpResult<()>>, Channel) {
    let (server, client) = Channel::duplex();
    let served = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server));
    (served, client)
}

async fn ended(served: JoinHandle<AcpResult<()>>) -> AcpResult<()> {
    let outcome = tokio::time::timeout(SOON, served).await;
    outcome.expect("the server has to end").unwrap()
}

/// Does not block, because the client sends its requests on the same task.
async fn started(fixture: &McpFixture, role: &str) -> Vec<FixtureProcess> {
    let started = async {
        while fixture.processes(role).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(SOON, started).await.expect(role);
    fixture.processes(role)
}

fn assert_gone(processes: &[FixtureProcess]) {
    assert!(!processes.is_empty());
    for process in processes {
        assert!(!process.is_alive(), "{process:?} is alive");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_disconnects_ends_the_servers_of_all_its_sessions() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let options = options(&fixture.entry("a", "grandchild", "")).await;
    let key = WorkspaceKey::new(workspace.path());
    options.history.register_session("old", &key).await.unwrap();
    let message = Message {
        role: Role::User,
        content: "hello".into(),
        tool_call_id: None,
        tool_calls: Vec::new(),
        reasoning: None,
        tool_status: None,
    };
    let appended = options.history.append_message_identified("old", message);
    appended.await.unwrap();

    let (served, client) = serve_over_channel(options);
    let processes = Client
        .builder()
        .connect_with(client, async |connection| {
            let new = NewSessionRequest::new(workspace.path());
            connection.send_request(new).block_task().await?;
            let load = LoadSessionRequest::new("old", workspace.path());
            connection.send_request(load).block_task().await?;
            let mut processes = fixture.wait_for("a.server", 2);
            processes.extend(fixture.wait_for("a.grandchild", 2));
            assert!(processes.iter().all(FixtureProcess::is_alive));
            Ok(processes)
        })
        .await
        .unwrap();
    ended(served).await.unwrap();
    assert_gone(&processes);
    // Dropping the servers would end them too, but without asking.
    assert_eq!(fixture.processes("a.ended").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_is_slow_to_start_holds_up_only_its_own_session() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let (served, client) =
        serve_over_channel(options(&fixture.entry("a", "wait", LONG_STARTUP)).await);
    let run = Client.builder().connect_with(client, async |connection| {
        let new = NewSessionRequest::new(workspace.path());
        let session = connection.send_request(new);
        started(&fixture, "a.server").await;
        let other = InitializeRequest::new(ProtocolVersion::V1);
        connection.send_request(other).block_task().await?;
        assert_eq!(fixture.report("a.listed"), None);
        fixture.release("a");
        session.block_task().await?;
        Ok(())
    });
    tokio::time::timeout(SOON, run).await.unwrap().unwrap();
    ended(served).await.unwrap();
    assert_gone(&fixture.wait_for("a.server", 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_disconnects_during_a_start_leaves_no_process() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let entry = fixture.entry("a", "silent grandchild ignore-term", LONG_STARTUP);
    let (served, client) = serve_over_channel(options(&entry).await);
    let processes = Client
        .builder()
        .connect_with(client, async |connection| {
            let new = NewSessionRequest::new(workspace.path());
            let _unanswered = connection.send_request(new);
            let mut processes = started(&fixture, "a.server").await;
            processes.extend(started(&fixture, "a.grandchild").await);
            Ok(processes)
        })
        .await
        .unwrap();
    // An error would be about the answer that the client did not wait for.
    ended(served).await.ok();
    processes.iter().for_each(FixtureProcess::wait_for_end);
}

#[tokio::test]
async fn a_shutdown_waits_for_a_session_that_is_still_starting() {
    let state = AcpState::new(options(&McpFixture::new().entry("a", "", "")).await);
    let has_ended = Arc::new(AtomicBool::new(false));
    let ending = Arc::clone(&has_ended);
    let start = async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        ending.store(true, Ordering::Release);
        Ok(())
    };
    state.run_session_start(start).await.unwrap();
    assert!(!has_ended.load(Ordering::Acquire));
    state.shutdown().await;
    assert!(has_ended.load(Ordering::Acquire));
}

/// A client can close its end first and send a signal if that takes too long.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_the_end_of_a_connection_does_not_cut_it_short() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let agent =
        PlutoAcpAgent::new(options(&fixture.entry("a", "ignore-eof report-term", "")).await);
    let (server, client) = Channel::duplex();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let served = tokio::spawn(agent.serve_until(server, async { stopped.await.unwrap() }));
    let run = Client.builder().connect_with(client, async |connection| {
        let new = NewSessionRequest::new(workspace.path());
        connection.send_request(new).block_task().await
    });
    run.await.unwrap();
    started(&fixture, "a.ended").await;
    stop.send(()).unwrap();
    ended(served).await.unwrap();
    let servers = fixture.processes("a.server");
    assert_gone(&servers);
    // Dropping the servers would end them too, but without asking.
    assert_eq!(fixture.processes("a.terminated"), servers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_that_fails_ends_the_servers() {
    let fixture = McpFixture::new();
    let workspace = tempfile::tempdir().unwrap();
    let (mut input, incoming) = mpsc::unbounded::<io::Result<String>>();
    let (outgoing, mut output) = mpsc::unbounded::<String>();
    let transport = Lines::new(outgoing.sink_map_err(io::Error::other), incoming);
    let agent = PlutoAcpAgent::new(options(&fixture.entry("a", "grandchild", "")).await);
    let served = tokio::spawn(agent.connect_to(transport));

    let new = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/new",
        "params": { "cwd": workspace.path(), "mcpServers": [] },
    });
    input.send(Ok(new.to_string())).await.unwrap();
    let answer = tokio::time::timeout(SOON, output.next()).await.unwrap();
    assert!(answer.unwrap().contains("sessionId"));
    let mut processes = fixture.wait_for("a.server", 1);
    processes.extend(fixture.wait_for("a.grandchild", 1));

    let failure = io::Error::other("the pipe broke");
    input.send(Err(failure)).await.unwrap();
    assert!(ended(served).await.is_err());
    assert_gone(&processes);
    // Dropping the servers would end them too, but without asking.
    assert_eq!(fixture.processes("a.ended"), processes[..1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_servers_are_scoped_to_each_session_and_need_the_process_flag() {
    for trust_project_mcp in [false, true] {
        let fixture = McpFixture::new();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write_project(first.path(), &fixture, "first");
        write_project(second.path(), &fixture, "second");
        let options = AcpServeOptions {
            trust_project_mcp,
            ..test_options().await
        };
        let (served, client) = serve_over_channel(options);
        let sessions = Client
            .builder()
            .connect_with(client, async |connection| {
                connection
                    .send_request(NewSessionRequest::new(first.path()))
                    .block_task()
                    .await?;
                let first_processes = fixture.processes("first.server");
                assert_eq!(first_processes.len(), usize::from(trust_project_mcp));

                connection
                    .send_request(NewSessionRequest::new(second.path()))
                    .block_task()
                    .await?;
                let second_processes = fixture.processes("second.server");
                assert_eq!(second_processes.len(), usize::from(trust_project_mcp));
                Ok((first_processes, second_processes))
            })
            .await
            .unwrap();
        ended(served).await.unwrap();
        if trust_project_mcp {
            assert_gone(&sessions.0);
            assert_gone(&sessions.1);
        }
    }
}
