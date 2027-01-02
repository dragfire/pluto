//! Calls of MCP tools through a whole ACP connection, with a real server and a
//! model that follows a script.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use agent_client_protocol::Channel;
use agent_client_protocol::schema::v1::{
    ContentBlock, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionUpdate, StopReason, TextContent, ToolCallContent, ToolKind,
};
use pluto_engine::history::WorkspaceKey;
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::mcp_fixture::McpFixture;
use crate::tests::{test_options, text_completion_stream, tool_calls_stream};

const LIMIT: Duration = Duration::from_secs(60);
const TOOL: &str = "mcp__a__a";

/// A model whose answer depends only on the request.
async fn model(answer: impl Fn(&Value) -> String + Send + Sync + 'static) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(answer(&request.body_json().unwrap()))
        })
        .mount(&server)
        .await;
    server
}

fn call(id: &str, tool: &str, arguments: &str) -> Value {
    json!({
        "index": 0,
        "id": id,
        "type": "function",
        "function": { "name": tool, "arguments": arguments },
    })
}

fn calls(calls: Vec<Value>) -> String {
    let indexed = calls.into_iter().enumerate().map(|(index, mut call)| {
        call["index"] = index.into();
        call
    });
    tool_calls_stream(indexed.collect())
}

fn tool_results(request: &Value) -> Vec<&str> {
    let messages = request["messages"].as_array().unwrap().iter();
    messages
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap())
        .collect()
}

fn tool_names(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().unwrap().iter();
    tools
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect()
}

async fn requests(model: &MockServer) -> Vec<Value> {
    let requests = model.received_requests().await.unwrap();
    requests
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect()
}

async fn options(model: &MockServer, entries: &str) -> AcpServeOptions {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    let config = format!(
        "[agent]\nactive = \"build\"\nactive_provider = \"lmstudio\"\n\n\
         [providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n\n\
         [tools]\nsandbox = \"off\"\n\n{entries}",
        model.uri()
    );
    std::fs::write(&path, config).unwrap();
    AcpServeOptions {
        config: EngineConfig::load(&path).unwrap(),
        active_model: "lmstudio".to_string(),
        ..test_options().await
    }
}

/// What a client saw.
#[derive(Debug, Default)]
struct Seen {
    asked: Vec<RequestPermissionRequest>,
    updates: Vec<SessionUpdate>,
    stops: Vec<StopReason>,
}

/// Prompts once for each of `cancel`, and cancels a prompt whose entry is a
/// report of the server as soon as that report is there. `answer` picks the
/// option for a request.
async fn converse(
    options: AcpServeOptions,
    fixture: &McpFixture,
    cancel: &[Option<&str>],
    answer: impl Fn(&RequestPermissionRequest) -> &'static str + Send + Sync + 'static,
) -> Seen {
    converse_with_session_inputs(options, fixture, cancel, Vec::new(), Vec::new(), answer).await
}

async fn converse_with_session_inputs(
    options: AcpServeOptions,
    fixture: &McpFixture,
    cancel: &[Option<&str>],
    mcp_servers: Vec<agent_client_protocol::schema::v1::McpServer>,
    additional_directories: Vec<PathBuf>,
    answer: impl Fn(&RequestPermissionRequest) -> &'static str + Send + Sync + 'static,
) -> Seen {
    let workspace = tempfile::tempdir().unwrap();
    let (server, client) = Channel::duplex();
    let served = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let (asked, updated, stopped) = (Arc::clone(&seen), Arc::clone(&seen), Arc::clone(&seen));
    let run = Client
        .builder()
        .on_receive_notification(
            async move |notification: SessionNotification, _connection| {
                updated.lock().unwrap().updates.push(notification.update);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _connection| {
                let option = SelectedPermissionOutcome::new(answer(&request));
                asked.lock().unwrap().asked.push(request);
                let outcome = RequestPermissionOutcome::Selected(option);
                responder.respond(RequestPermissionResponse::new(outcome))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(client, async move |connection| {
            let new = NewSessionRequest::new(workspace.path())
                .mcp_servers(mcp_servers)
                .additional_directories(additional_directories);
            let session = connection.send_request(new).block_task().await?.session_id;
            for report in cancel {
                let text = ContentBlock::Text(TextContent::new("go"));
                let prompt = PromptRequest::new(session.clone(), vec![text]);
                let answered = connection.send_request(prompt);
                if let Some(report) = report {
                    while fixture.report(report).is_none() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    connection.send_notification(CancelNotification::new(session.clone()))?;
                }
                let stop = answered.block_task().await?.stop_reason;
                stopped.lock().unwrap().stops.push(stop);
            }
            Ok(())
        });
    let outcome = tokio::time::timeout(LIMIT, run).await;
    outcome.expect("the conversation hangs").unwrap();
    served.await.unwrap().unwrap();
    std::mem::take(&mut *seen.lock().unwrap())
}

fn text_of(content: &Option<Vec<ToolCallContent>>) -> &str {
    match content.as_deref() {
        Some([ToolCallContent::Content(content)]) => match &content.content {
            ContentBlock::Text(text) => &text.text,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

fn messages(seen: &Seen) -> String {
    let chunks = seen.updates.iter().filter_map(|update| match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        },
        _ => None,
    });
    chunks.collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_call_of_a_batch_is_sent_only_after_its_own_permission() {
    let model = model(|request| match tool_results(request).len() {
        0 => calls(vec![
            call("one", TOOL, r#"{"path":"/safe","b":1,"path":"/etc"}"#),
            call("two", "bash", r#"{"command":"printf ran-bash"}"#),
            call("three", TOOL, r#"{"path":"/denied"}"#),
        ]),
        _ => text_completion_stream("done"),
    })
    .await;
    let fixture = McpFixture::new();
    let entry = fixture.entry("a", "", "env = { TOKEN = \"open-sesame\" }");
    let options = options(&model, &entry).await;
    let seen = converse(options, &fixture, &[None], |request| {
        let input = request.tool_call.fields.raw_input.as_ref().unwrap();
        if input["path"] == "/denied" {
            "deny"
        } else {
            "allow_once"
        }
    })
    .await;

    assert_eq!(seen.stops, [StopReason::EndTurn]);
    assert_eq!(seen.asked.len(), 3);
    let asked: Vec<_> = seen
        .asked
        .iter()
        .filter(|request| request.tool_call.fields.kind == Some(ToolKind::Other))
        .collect();
    assert_eq!(asked.len(), 2);
    for request in &asked {
        let fields = &request.tool_call.fields;
        assert_eq!(
            fields.title.as_deref(),
            Some("Call MCP tool `a` of server `a`")
        );
        let options = request.options.iter();
        let options: Vec<_> = options.map(|option| option.option_id.to_string()).collect();
        assert_eq!(options, ["allow_once", "deny"]);
    }
    let shown = asked
        .iter()
        .map(|request| text_of(&request.tool_call.fields.content));
    let shown = shown.collect::<Vec<_>>().join("\n");
    assert!(
        shown.contains("{\n  \"b\": 1,\n  \"path\": \"/etc\"\n}"),
        "{shown}"
    );
    assert!(!shown.contains("/safe"), "{shown}");

    let arguments = json!({ "b": 1, "path": "/etc" });
    assert_eq!(fixture.calls("a"), [("a".to_string(), arguments)]);
    let requests = requests(&model).await;
    let messages = requests[1]["messages"].as_array().unwrap();
    let result = |id: &str| {
        let mut results = messages
            .iter()
            .filter(|message| message["tool_call_id"] == id);
        let result = results.next().unwrap()["content"].as_str().unwrap();
        assert!(results.next().is_none(), "{id}");
        result
    };
    let [one, two, three] = ["one", "two", "three"].map(result);
    assert_eq!(
        one,
        "<untrusted_external_content source=\"mcp:a:a\">\ntoken open-sesame\n\
         </untrusted_external_content>"
    );
    assert!(two.contains("ran-bash"), "{two}");
    assert!(three.contains("the user denied this call"), "{three}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_server_is_reported_and_the_session_goes_on() {
    const SECRET: &str = "SECRET-in-the-entry";
    let model = model(|_| text_completion_stream("the answer")).await;
    let fixture = McpFixture::new();
    let token = format!("env = {{ TOKEN = \"{SECRET}\" }}");
    // Nothing listens there once the listener is gone.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", port.local_addr().unwrap());
    drop(port);
    let entries = [
        fixture.entry("a", "", ""),
        fixture.entry("b", "refuse", &token),
        format!("[mcp.servers.c]\ntransport = \"http\"\nurl = \"{url}\"\n"),
    ];
    let options = options(&model, &entries.concat()).await;
    let seen = converse(options, &fixture, &[None], |_| "deny").await;

    assert_eq!(seen.stops, [StopReason::EndTurn]);
    let messages = messages(&seen);
    let (report, answer) = messages.split_once("the answer").unwrap();
    assert_eq!(answer, "");
    let [b, c] = report.lines().collect::<Vec<_>>()[..] else {
        panic!("{report}");
    };
    assert!(b.starts_with("[pluto] skipped MCP server `b` "), "{b}");
    assert!(!b.contains(SECRET), "{b}");
    assert!(c.starts_with("skipped MCP server `c` "), "{c}");
    assert!(c.ends_with("the server cannot be reached"), "{c}");
    let requests = requests(&model).await;
    let names = tool_names(&requests[0]);
    assert!(names.contains(&TOOL), "{names:?}");
    assert!(!names.iter().any(|name| name.starts_with("mcp__b")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sse_client_server_is_reported_and_a_good_server_prompt_completes() {
    let model = model(|_| text_completion_stream("the answer")).await;
    let fixture = McpFixture::new();
    let stdio = agent_client_protocol::schema::v1::McpServerStdio::new("a", "/bin/sh")
        .args(fixture.client_stdio_args("a", ""));
    let sse = agent_client_protocol::schema::v1::McpServerSse::new("b", "https://example.com/mcp");
    let options = options(&model, "").await;
    let seen = converse_with_session_inputs(
        options,
        &fixture,
        &[None],
        vec![
            agent_client_protocol::schema::v1::McpServer::Stdio(stdio),
            agent_client_protocol::schema::v1::McpServer::Sse(sse),
        ],
        Vec::new(),
        |_| "deny",
    )
    .await;

    assert_eq!(seen.stops, [StopReason::EndTurn]);
    let messages = messages(&seen);
    assert!(
        messages.contains(
            "skipped MCP server `b` (ACP client): unsupported transport; use `stdio` or `http`"
        ),
        "{messages}"
    );
    assert!(messages.contains("the answer"), "{messages}");
    let requests = requests(&model).await;
    let names = tool_names(&requests[0]);
    assert!(names.contains(&TOOL), "{names:?}");
    assert!(!names.iter().any(|name| name.starts_with("mcp__b")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_server_colliding_with_config_starts_neither_and_prompt_completes() {
    let model = model(|_| text_completion_stream("the answer")).await;
    let fixture = McpFixture::new();
    let client_server = agent_client_protocol::schema::v1::McpServerStdio::new("shared", "/bin/sh")
        .args(fixture.client_stdio_args("shared", ""));
    let options = options(&model, &fixture.entry("shared", "", "")).await;
    let seen = converse_with_session_inputs(
        options,
        &fixture,
        &[None],
        vec![agent_client_protocol::schema::v1::McpServer::Stdio(
            client_server,
        )],
        Vec::new(),
        |_| "deny",
    )
    .await;

    assert_eq!(seen.stops, [StopReason::EndTurn]);
    let messages = messages(&seen);
    assert!(
        messages.contains("the name is used more than once"),
        "{messages}"
    );
    assert!(messages.contains("the answer"), "{messages}");
    assert!(fixture.processes("shared").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_server_tool_call_still_asks_for_permission() {
    let model = model(|request| match tool_results(request).len() {
        0 => calls(vec![call("client-call", "mcp__client__client", "{}")]),
        _ => text_completion_stream("done"),
    })
    .await;
    let fixture = McpFixture::new();
    let stdio = agent_client_protocol::schema::v1::McpServerStdio::new("client", "/bin/sh")
        .args(fixture.client_stdio_args("client", ""));
    let options = options(&model, "").await;
    let seen = converse_with_session_inputs(
        options,
        &fixture,
        &[None],
        vec![agent_client_protocol::schema::v1::McpServer::Stdio(stdio)],
        Vec::new(),
        |_| "allow_once",
    )
    .await;

    assert_eq!(seen.stops, [StopReason::EndTurn]);
    assert_eq!(seen.asked.len(), 1);
    assert_eq!(
        seen.asked[0].tool_call.fields.title.as_deref(),
        Some("Call MCP tool `client` of server `client`")
    );
    assert_eq!(fixture.calls("client").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_root_reads_need_no_question_but_writes_still_ask() {
    let additional = tempfile::tempdir().unwrap();
    let read_path = additional.path().join("read.txt");
    let write_path = additional.path().join("write.txt");
    std::fs::write(&read_path, "additional read content").unwrap();
    let read_path = read_path.display().to_string();
    let write_path = write_path.display().to_string();
    let model_write_path = write_path.clone();
    let model = model(move |request| match tool_results(request).len() {
        0 => calls(vec![call(
            "read",
            "read_file",
            &json!({ "absolute_path": read_path }).to_string(),
        )]),
        1 => calls(vec![call(
            "write",
            "write_file",
            &json!({ "absolute_path": model_write_path, "content": "write approved" }).to_string(),
        )]),
        _ => text_completion_stream("done"),
    })
    .await;
    let fixture = McpFixture::new();
    let options = options(&model, "").await;
    let seen = converse_with_session_inputs(
        options,
        &fixture,
        &[None],
        Vec::new(),
        vec![additional.path().to_path_buf()],
        |_| "allow_once",
    )
    .await;

    assert_eq!(seen.stops, [StopReason::EndTurn]);
    assert_eq!(seen.asked.len(), 1);
    assert_eq!(
        seen.asked[0]
            .tool_call
            .fields
            .raw_input
            .as_ref()
            .and_then(|value| value["absolute_path"].as_str()),
        Some(write_path.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(&write_path).unwrap(),
        "write approved"
    );
    let requests = requests(&model).await;
    assert!(tool_results(&requests[1])[0].contains("additional read content"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_new_and_load_sessions_keep_their_servers_and_read_roots_separate() {
    let workspace = tempfile::tempdir().unwrap();
    let alpha_root = tempfile::tempdir().unwrap();
    let beta_root = tempfile::tempdir().unwrap();
    let alpha_path = alpha_root.path().join("alpha.txt");
    let beta_path = beta_root.path().join("beta.txt");
    std::fs::write(&alpha_path, "ALPHA-ROOT-CONTENT").unwrap();
    std::fs::write(&beta_path, "BETA-ROOT-CONTENT").unwrap();
    let alpha_path = alpha_path.display().to_string();
    let beta_path = beta_path.display().to_string();
    let model = model(move |request| {
        let result_count = tool_results(request).len();
        if result_count >= 2 {
            return text_completion_stream("done");
        }
        let messages = request["messages"].as_array().unwrap();
        let prompt = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
            .unwrap();
        let is_alpha = prompt.contains("alpha");
        let path = match (is_alpha, result_count) {
            (true, 0) => &alpha_path,
            (true, _) => &beta_path,
            (false, 0) => &beta_path,
            (false, _) => &alpha_path,
        };
        calls(vec![call(
            if result_count == 0 {
                "read-own"
            } else {
                "read-other"
            },
            "read_file",
            &json!({ "absolute_path": path }).to_string(),
        )])
    })
    .await;
    let fixture = McpFixture::new();
    let options = options(&model, "").await;
    options
        .history
        .register_session("loaded-beta", &WorkspaceKey::new(workspace.path()))
        .await
        .unwrap();
    options
        .history
        .append_message_identified(
            "loaded-beta",
            pluto_engine::history::Message {
                role: pluto_engine::history::Role::User,
                content: "persisted before load".to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
        )
        .await
        .unwrap();
    let alpha_server = agent_client_protocol::schema::v1::McpServerStdio::new("alpha", "/bin/sh")
        .args(fixture.client_stdio_args("alpha", ""));
    let beta_server = agent_client_protocol::schema::v1::McpServerStdio::new("beta", "/bin/sh")
        .args(fixture.client_stdio_args("beta", ""));
    let (server, client) = Channel::duplex();
    let served = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server));
    let permissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let permission_count = Arc::clone(&permissions);
    let client = Client
        .builder()
        .on_receive_request(
            async move |_request: RequestPermissionRequest, responder, _connection| {
                permission_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("deny")),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(client, async move |connection| {
            let create_alpha = connection
                .send_request(
                    NewSessionRequest::new(workspace.path())
                        .mcp_servers(vec![agent_client_protocol::schema::v1::McpServer::Stdio(
                            alpha_server,
                        )])
                        .additional_directories(vec![alpha_root.path().to_path_buf()]),
                )
                .block_task();
            let load_beta = connection
                .send_request(
                    LoadSessionRequest::new("loaded-beta", workspace.path())
                        .mcp_servers(vec![agent_client_protocol::schema::v1::McpServer::Stdio(
                            beta_server,
                        )])
                        .additional_directories(vec![beta_root.path().to_path_buf()]),
                )
                .block_task();
            let (alpha, beta) = tokio::join!(create_alpha, load_beta);
            let alpha = alpha?.session_id;
            beta?;
            let prompt_alpha = connection
                .send_request(PromptRequest::new(
                    alpha,
                    vec![ContentBlock::Text(TextContent::new("read alpha file"))],
                ))
                .block_task();
            let prompt_beta = connection
                .send_request(PromptRequest::new(
                    "loaded-beta",
                    vec![ContentBlock::Text(TextContent::new("read beta file"))],
                ))
                .block_task();
            let (alpha, beta) = tokio::join!(prompt_alpha, prompt_beta);
            assert_eq!(alpha?.stop_reason, StopReason::EndTurn);
            assert_eq!(beta?.stop_reason, StopReason::EndTurn);
            Ok(())
        })
        .await;
    assert!(client.is_ok(), "ACP client failed: {client:?}");
    served.await.unwrap().unwrap();
    assert_eq!(permissions.load(std::sync::atomic::Ordering::Relaxed), 2);

    let requests = requests(&model).await;
    let for_prompt = |fragment: &str| {
        requests
            .iter()
            .filter(|request| {
                request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "user")
                    .and_then(|message| message["content"].as_str())
                    .is_some_and(|content| content.contains(fragment))
            })
            .collect::<Vec<_>>()
    };
    let alpha = for_prompt("alpha");
    let beta = for_prompt("beta");
    let alpha_tools = alpha
        .iter()
        .find(|request| tool_results(request).is_empty())
        .map(|request| tool_names(request))
        .unwrap();
    let beta_tools = beta
        .iter()
        .find(|request| tool_results(request).is_empty())
        .map(|request| tool_names(request))
        .unwrap();
    assert!(alpha_tools.contains(&"mcp__alpha__alpha"));
    assert!(!alpha_tools.contains(&"mcp__beta__beta"));
    assert!(beta_tools.contains(&"mcp__beta__beta"));
    assert!(!beta_tools.contains(&"mcp__alpha__alpha"));
    let alpha_result = alpha
        .iter()
        .find(|request| !tool_results(request).is_empty())
        .map(|request| tool_results(request).join("\n"))
        .unwrap();
    let beta_result = beta
        .iter()
        .find(|request| !tool_results(request).is_empty())
        .map(|request| tool_results(request).join("\n"))
        .unwrap();
    assert!(
        alpha_result.contains("ALPHA-ROOT-CONTENT"),
        "{alpha_result}"
    );
    assert!(
        !alpha_result.contains("BETA-ROOT-CONTENT"),
        "{alpha_result}"
    );
    assert!(beta_result.contains("BETA-ROOT-CONTENT"), "{beta_result}");
    assert!(!beta_result.contains("ALPHA-ROOT-CONTENT"), "{beta_result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_call_leaves_the_server_usable() {
    let model = model(|request| {
        let messages = request["messages"].as_array().unwrap();
        match messages.last().unwrap()["role"].as_str().unwrap() {
            "tool" => text_completion_stream("done"),
            _ => calls(vec![call(&format!("c{}", messages.len()), TOOL, "{}")]),
        }
    })
    .await;
    let fixture = McpFixture::new();
    let options = options(&model, &fixture.entry("a", "silent-first-call", "")).await;
    let cancel = [Some("a.calls"), None];
    let seen = converse(options, &fixture, &cancel, |_| "allow_once").await;

    assert_eq!(seen.stops, [StopReason::Cancelled, StopReason::EndTurn]);
    assert_eq!(seen.asked.len(), 2);
    assert_eq!(fixture.calls("a").len(), 2);
    assert_eq!(fixture.processes("a.server").len(), 1);
    let cancelled = fixture.wait_for_report("a.cancelled");
    assert_eq!(cancelled.lines().count(), 1);
    let requests = requests(&model).await;
    let results = tool_results(requests.last().unwrap());
    assert!(
        results.last().unwrap().contains("\ntoken \n"),
        "{results:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_agent_gets_no_mcp_tool_even_by_its_name() {
    let model = model(|_| calls(vec![call("one", TOOL, "{}")])).await;
    let fixture = McpFixture::new();
    let options = AcpServeOptions {
        active_agent: "plan".to_string(),
        ..options(&model, &fixture.entry("a", "", "")).await
    };
    let workspace = tempfile::tempdir().unwrap();
    let (server, client) = Channel::duplex();
    let served = tokio::spawn(PlutoAcpAgent::new(options).connect_to(server));
    let refused = Client
        .builder()
        .connect_with(client, async |connection| {
            let new = NewSessionRequest::new(workspace.path());
            let session = connection.send_request(new).block_task().await?.session_id;
            let text = ContentBlock::Text(TextContent::new("go"));
            let prompt = PromptRequest::new(session, vec![text]);
            Ok(connection.send_request(prompt).block_task().await)
        })
        .await
        .unwrap();
    served.await.unwrap().unwrap();

    let refused = refused.unwrap_err();
    assert!(
        format!("{refused:?}").contains("agent 'plan' cannot use tool 'mcp__a__a'"),
        "{refused:?}"
    );
    assert_eq!(fixture.calls("a"), []);
    let requests = requests(&model).await;
    assert_eq!(
        tool_names(&requests[0]),
        [
            "list_directory",
            "read_file",
            "recall_result",
            "search_files"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_asks_for_its_calls_and_gets_only_what_its_filter_lets_in() {
    let agents = tempfile::tempdir().unwrap();
    for (name, tools) in [
        ("with", "\"read_file\", \"mcp__a__*\""),
        ("without", "\"read_file\", \"mcp__b__*\""),
    ] {
        let agent = format!("+++\ntools = [{tools}]\n+++\nWork.\n");
        std::fs::write(agents.path().join(format!("{name}.md")), agent).unwrap();
    }
    // Whether the child calls the tool, and the option that the user picks.
    for (agent, option, is_sent) in [
        ("build", "allow_once", true),
        ("with", "allow_once", true),
        ("with", "deny", false),
        ("without", "allow_once", false),
    ] {
        let case = format!("{agent} {option}");
        let model = model(move |request| {
            let names = tool_names(request);
            let is_root = names.contains(&"delegate");
            match (is_root, tool_results(request).len()) {
                (true, 0) => {
                    let task = json!({ "agent": agent, "prompt": "find", "mode": "spawn" });
                    calls(vec![call("spawn", "delegate", &task.to_string())])
                }
                (true, 1) => {
                    let all = json!({ "mode": "all", "timeout_secs": 30 }).to_string();
                    calls(vec![call("collect", "subagent_result", &all)])
                }
                (false, 0) if names.contains(&TOOL) => {
                    calls(vec![call("find", TOOL, r#"{"by":"child"}"#)])
                }
                (true | false, _) => text_completion_stream("done"),
            }
        })
        .await;
        let fixture = McpFixture::new();
        let catalog = AgentCatalog::builder().with_builtins();
        let options = AcpServeOptions {
            catalog: Arc::new(catalog.with_directory(agents.path()).unwrap().build()),
            ..options(&model, &fixture.entry("a", "", "")).await
        };
        let seen = converse(options, &fixture, &[None], move |_| option).await;

        assert_eq!(seen.stops, [StopReason::EndTurn], "{case}");
        let ids = seen.asked.iter().map(|request| {
            assert_eq!(
                request.tool_call.fields.title.as_deref(),
                Some("Call MCP tool `a` of server `a`")
            );
            request.tool_call.tool_call_id.to_string()
        });
        let ids: Vec<_> = ids.collect();
        assert_eq!(ids.len(), usize::from(agent != "without"), "{case}");
        assert!(ids.iter().all(|id| id.starts_with("pluto:subagent:")));
        let sent = is_sent.then(|| ("a".to_string(), json!({ "by": "child" })));
        assert_eq!(fixture.calls("a"), Vec::from_iter(sent), "{case}");
        // The child uses the server of its parent.
        assert_eq!(fixture.processes("a.server").len(), 1, "{case}");
        let requests = requests(&model).await;
        let children = requests
            .iter()
            .filter(|request| !tool_names(request).contains(&"delegate"));
        let children: Vec<_> = children.collect();
        assert!(!children.is_empty(), "{case}");
        for child in children {
            assert_eq!(
                tool_names(child).contains(&TOOL),
                agent != "without",
                "{case}"
            );
        }
    }
}
