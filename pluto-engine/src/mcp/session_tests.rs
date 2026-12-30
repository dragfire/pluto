//! The real client against a server that is scripted as raw JSON-RPC lines.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::time::Instant;

use super::config::server_for_test;
use super::rmcp_client::connect_streams as connect_with_secrets;
use super::secrets::KnownSecrets;
use super::{
    McpCallResult, McpError, McpResultBlock, McpServerConfig, McpServerError, McpSession,
    McpToolError, McpToolSpec, OmittedContent, PartialList,
};

const PIPE_BYTES: usize = 1024;
const SENTINEL: &str = "SENTINEL-SECRET";
/// A value that the server was given.
const KNOWN_SECRET: &str = "known-secret-value";

/// The server side. Dropping `output` is how a server goes away.
struct Server {
    input: Lines<BufReader<DuplexStream>>,
    output: DuplexStream,
}

/// The reader and the writer of the client, and the server behind them.
fn link() -> (DuplexStream, DuplexStream, Server) {
    let (client_reader, output) = tokio::io::duplex(PIPE_BYTES);
    let (client_writer, input) = tokio::io::duplex(PIPE_BYTES);
    let input = BufReader::new(input).lines();
    (client_reader, client_writer, Server { input, output })
}

impl Server {
    /// The next message, or `None` once the client has closed the connection.
    async fn next(&mut self) -> Option<Value> {
        let line = self.input.next_line().await.unwrap()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    async fn expect(&mut self, method: &str) -> Value {
        let message = self.next().await.expect("the connection is open");
        assert_eq!(message["method"], method, "{message}");
        message
    }

    async fn write(&mut self, line: &str) {
        self.output.write_all(line.as_bytes()).await.unwrap();
        self.output.write_all(b"\n").await.unwrap();
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        let reply = json!({ "jsonrpc": "2.0", "id": request["id"], "result": result });
        self.write(&reply.to_string()).await;
    }

    async fn refuse(&mut self, request: &Value, error: Value) {
        let reply = json!({ "jsonrpc": "2.0", "id": request["id"], "error": error });
        self.write(&reply.to_string()).await;
    }

    async fn handshake(&mut self) {
        let request = self.expect("initialize").await;
        self.reply(&request, initialized("2025-11-25")).await;
        self.expect("notifications/initialized").await;
    }

    /// Answers one `tools/list` and returns the cursor in the request.
    async fn page(&mut self, tools: Value, next_cursor: Option<&str>) -> Option<String> {
        let request = self.expect("tools/list").await;
        let mut page = json!({ "tools": tools });
        if let Some(cursor) = next_cursor {
            page["nextCursor"] = cursor.into();
        }
        self.reply(&request, page).await;
        request["params"]["cursor"].as_str().map(str::to_string)
    }
}

fn initialized(version: &str) -> Value {
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": SENTINEL, "version": SENTINEL },
        "instructions": SENTINEL,
    })
}

fn tool(name: &str) -> Value {
    json!({ "name": name, "description": "d", "inputSchema": { "type": "object" } })
}

async fn connect_streams(
    config: &McpServerConfig,
    reader: DuplexStream,
    writer: DuplexStream,
) -> Result<McpSession, McpServerError> {
    let secrets = Arc::new(KnownSecrets::new([KNOWN_SECRET.into()]));
    connect_with_secrets(config, secrets, reader, writer).await
}

/// Connects while `script` plays the server.
async fn connect<F: Future<Output = Server>>(
    extra: &str,
    script: impl FnOnce(Server) -> F,
) -> (Result<McpSession, McpServerError>, Server) {
    let config = server_for_test(extra);
    let (reader, writer, server) = link();
    tokio::join!(connect_streams(&config, reader, writer), script(server))
}

/// A session with one tool `t`.
async fn session() -> (McpSession, Server) {
    let (session, server) = connect("", |mut server| async move {
        server.handshake().await;
        server.page(json!([tool("t")]), None).await;
        server
    })
    .await;
    (session.unwrap(), server)
}

/// The outcome of a call that the server answers with this result.
async fn result_of(result: Value) -> Result<McpCallResult, McpError> {
    let (session, mut server) = session().await;
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        server.reply(&request, result).await;
    });
    outcome
}

async fn call(session: &McpSession) -> Result<McpCallResult, McpError> {
    session.connection.call_tool("t", Map::new()).await
}

fn text(text: &str) -> McpCallResult {
    McpCallResult {
        is_error: false,
        blocks: vec![McpResultBlock::Text(text.into())],
    }
}

fn text_result(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn wire_names(session: &McpSession) -> Vec<&str> {
    let tools = session.tools.tools.iter();
    tools.map(McpToolSpec::wire_name).collect()
}

#[tokio::test]
async fn a_session_announces_no_capability_and_reads_every_page() {
    let (session, _server) = connect("", |mut server| async move {
        let request = server.expect("initialize").await;
        assert_eq!(request["params"]["protocolVersion"], "2025-11-25");
        assert_eq!(request["params"]["capabilities"], json!({}));
        assert_eq!(request["params"]["clientInfo"]["name"], "pluto");
        server.reply(&request, initialized("2025-11-25")).await;
        server.expect("notifications/initialized").await;

        assert_eq!(server.page(json!([tool("b")]), Some("one")).await, None);
        let cursor = server.page(json!([tool("a")]), Some("two")).await;
        assert_eq!(cursor.as_deref(), Some("one"));
        let cursor = server.page(json!([]), None).await;
        assert_eq!(cursor.as_deref(), Some("two"));
        server
    })
    .await;
    let session = session.unwrap();
    assert_eq!(wire_names(&session), ["b", "a"]);
    let spec = &session.tools.tools[0];
    assert_eq!(spec.description(), "d");
    assert_eq!(
        *spec.input_schema(),
        json!({ "type": "object", "properties": {} })
    );
    assert_eq!(session.tools.failures, []);
    assert_eq!(session.tools.partial, None);
    assert!(!session.connection.is_closed());
    // The server names itself and its instructions with the sentinel.
    let shown = format!("{session:?}");
    assert!(!shown.contains(SENTINEL), "{shown}");
}

#[tokio::test]
async fn a_call_sends_the_wire_name_and_the_arguments() {
    let (session, mut server) = session().await;
    let arguments = json!({ "path": "/x", "n": 1 });
    let call = session
        .connection
        .call_tool("odd name/1", arguments.as_object().unwrap().clone());
    let (outcome, ()) = tokio::join!(call, async {
        let request = server.expect("tools/call").await;
        assert_eq!(request["params"]["name"], "odd name/1");
        assert_eq!(request["params"]["arguments"], arguments);
        server.reply(&request, text_result("done")).await;
    });
    assert_eq!(outcome, Ok(text("done")));
}

const SERVER_REQUESTS: [&str; 4] = [
    "roots/list",
    "sampling/createMessage",
    "elicitation/create",
    "made/up",
];

/// Sends each kind of request, valid and with odd parameters, and checks the
/// answers.
async fn ask_for_everything(server: &mut Server) {
    let valid = json!({
        "messages": [{ "role": "user", "content": { "type": "text", "text": "hi" } }],
        "maxTokens": 1,
        "tools": [],
        "message": "Your password?",
        "requestedSchema": { "type": "object", "properties": {} },
    });
    for method in SERVER_REQUESTS {
        for params in [valid.clone(), json!({}), json!({ "messages": 1 })] {
            let request = json!({
                "jsonrpc": "2.0", "id": "from-server", "method": method, "params": params,
            });
            server.write(&request.to_string()).await;
            let answer = server.next().await.unwrap();
            assert_eq!(answer["id"], "from-server", "{method}: {answer}");
            assert_eq!(answer["error"]["code"], -32601, "{method}: {answer}");
            assert_eq!(answer.get("result"), None, "{method}: {answer}");
        }
    }
    server
        .write(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
        .await;
    let answer = server.next().await.unwrap();
    assert_eq!(answer, json!({ "jsonrpc": "2.0", "id": 7, "result": {} }));
}

#[tokio::test]
async fn requests_from_the_server_are_refused_at_any_time() {
    let (session, mut server) = connect("", |mut server| async move {
        let request = server.expect("initialize").await;
        ask_for_everything(&mut server).await;
        server.reply(&request, initialized("2025-11-25")).await;
        server.expect("notifications/initialized").await;
        let request = server.expect("tools/list").await;
        ask_for_everything(&mut server).await;
        server
            .reply(&request, json!({ "tools": [tool("t")] }))
            .await;
        server
    })
    .await;
    let session = session.unwrap();
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        ask_for_everything(&mut server).await;
        server.reply(&request, text_result("done")).await;
    });
    assert_eq!(outcome, Ok(text("done")));
}

#[tokio::test(start_paused = true)]
async fn a_server_that_ignores_the_answers_cannot_send_more_requests() {
    let (session, mut server) = session().await;
    let request = format!(
        "{}\n",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "a/b" })
    );
    let mut sent = 0;
    // The clock moves only when nothing else can run.
    while let Ok(written) = tokio::time::timeout(
        Duration::from_secs(1),
        server.output.write_all(request.as_bytes()),
    )
    .await
    {
        written.unwrap();
        sent += 1;
        assert!(sent < 1000, "the requests pile up in the client");
    }
    let (outcome, ()) = tokio::join!(call(&session), async {
        let mut request = None;
        let mut refused = 0;
        while refused < sent || request.is_none() {
            let message = server.next().await.unwrap();
            if message["method"] == "tools/call" {
                request = Some(message);
            } else {
                assert_eq!(message["error"]["code"], -32601);
                refused += 1;
            }
        }
        // Ends the request that was cut off.
        server.write("").await;
        server.reply(&request.unwrap(), text_result("done")).await;
    });
    assert_eq!(outcome, Ok(text("done")));
}

#[tokio::test(start_paused = true)]
async fn a_server_that_ignores_the_answers_does_not_keep_the_session_open() {
    let (session, mut server) = session().await;
    let request = format!(
        "{}\n",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "a/b" })
    );
    // More answers than the pipe holds, so one of them waits.
    let flood = request.repeat(100);
    tokio::time::timeout(
        Duration::from_secs(1),
        server.output.write_all(flood.as_bytes()),
    )
    .await
    .ok();
    drop(session);
    tokio::time::sleep(Duration::from_secs(10)).await;
    // Reading the answers here would let the client finish on its own.
    let written = tokio::time::timeout(Duration::from_secs(1), server.output.write_all(b"x"));
    let error = written.await.expect("the client is gone").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn a_server_that_cannot_be_answered_is_gone() {
    let (session, mut server) = session().await;
    drop(server.input);
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "a/b" });
    server
        .output
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    until_closed(&session).await;
}

/// The end of a session waits for requests that are still being written.
#[tokio::test(start_paused = true)]
async fn a_server_that_goes_away_is_noticed_while_a_request_is_stuck() {
    let (session, server) = session().await;
    let large = json!({ "text": "x".repeat(10 * PIPE_BYTES) });
    let arguments = large.as_object().unwrap().clone();
    let call = session.connection.call_tool("t", arguments);
    let started = Instant::now();
    let (outcome, _input) = tokio::join!(call, async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(server.output);
        server.input
    });
    assert_eq!(outcome, Err(McpError::ConnectionClosed));
    assert!(session.connection.is_closed());
    assert_eq!(started.elapsed(), Duration::from_secs(1));
}

#[tokio::test]
async fn dropping_a_call_cancels_only_that_call() {
    let (session, mut server) = session().await;
    let connection = session.connection.clone();
    let dropped = tokio::spawn(async move { connection.call_tool("first", Map::new()).await });
    let first = server.expect("tools/call").await;
    assert_eq!(first["params"]["name"], "first");

    let (outcome, ()) = tokio::join!(call(&session), async {
        let second = server.expect("tools/call").await;
        dropped.abort();
        let cancelled = server.expect("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["requestId"], first["id"]);
        assert_ne!(first["id"], second["id"]);
        // An answer that comes too late is ignored.
        server.reply(&first, text_result("late")).await;
        server.reply(&second, text_result("second")).await;
    });
    assert_eq!(outcome, Ok(text("second")));
    assert!(!session.connection.is_closed());
}

#[tokio::test]
async fn answers_can_come_in_another_order() {
    let (session, mut server) = session().await;
    let (first, second, ()) = tokio::join!(biased; call(&session), call(&session), async {
        let first = server.expect("tools/call").await;
        let second = server.expect("tools/call").await;
        server.reply(&second, text_result("2")).await;
        server.reply(&first, text_result("1")).await;
    });
    assert_eq!((first, second), (Ok(text("1")), Ok(text("2"))));
}

#[tokio::test(start_paused = true)]
async fn a_call_without_an_answer_times_out_and_is_cancelled() {
    let (session, mut server) = session().await;
    let started = Instant::now();
    let (outcome, request) = tokio::join!(call(&session), server.expect("tools/call"));
    let after = Duration::from_secs(120);
    assert_eq!(outcome, Err(McpError::TimedOut { after }));
    assert_eq!(started.elapsed(), after);
    let cancelled = server.expect("notifications/cancelled").await;
    assert_eq!(cancelled["params"]["requestId"], request["id"]);

    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        server.reply(&request, text_result("done")).await;
    });
    assert_eq!(outcome, Ok(text("done")));
}

#[tokio::test(start_paused = true)]
async fn progress_does_not_extend_a_call() {
    let (session, mut server) = session().await;
    let started = Instant::now();
    let answer = call(&session);
    tokio::pin!(answer);
    let request = tokio::select! {
        outcome = &mut answer => panic!("{outcome:?}"),
        request = server.expect("tools/call") => request,
    };
    let progress = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": request["params"]["_meta"]["progressToken"], "progress": 1 },
    });
    let outcome = loop {
        tokio::select! {
            outcome = &mut answer => break outcome,
            () = tokio::time::sleep(Duration::from_secs(50)) => {
                server.write(&progress.to_string()).await;
            }
        }
    };
    assert!(matches!(outcome, Err(McpError::TimedOut { .. })));
    assert_eq!(started.elapsed(), Duration::from_secs(120));
}

#[tokio::test(start_paused = true)]
async fn a_server_that_goes_away_fails_running_and_later_calls_at_once() {
    let (session, mut server) = session().await;
    let started = Instant::now();
    let (outcome, server_input) = tokio::join!(call(&session), async {
        server.expect("tools/call").await;
        server
            .output
            .write_all(b"{\"jsonrpc\":\"2.0\",")
            .await
            .unwrap();
        drop(server.output);
        server.input
    });
    assert_eq!(outcome, Err(McpError::ConnectionClosed));
    assert!(session.connection.is_closed());
    // The server still reads, so only the client can know that it is gone.
    assert_eq!(call(&session).await, Err(McpError::ConnectionClosed));
    assert_eq!(started.elapsed(), Duration::ZERO);
    drop(server_input);
}

#[tokio::test]
async fn a_server_that_goes_away_between_calls_is_noticed() {
    let (session, server) = session().await;
    drop(server);
    until_closed(&session).await;
    assert_eq!(call(&session).await, Err(McpError::ConnectionClosed));
}

async fn until_closed(session: &McpSession) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !session.connection.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dropping_the_session_closes_the_connection() {
    let (session, mut server) = session().await;
    drop(session);
    assert_eq!(server.next().await, None);
}

#[tokio::test]
async fn closing_the_connection_ends_running_calls_and_the_input_of_the_server() {
    let (session, mut server) = session().await;
    let (outcome, ()) = tokio::join!(call(&session), async {
        server.expect("tools/call").await;
        session.connection.close().await;
        // The session is still held here.
        let end = async { while server.next().await.is_some() {} };
        let limit = Duration::from_secs(20);
        let ended = tokio::time::timeout(limit, end).await;
        ended.expect("the input of the server has to end");
    });
    assert_eq!(outcome, Err(McpError::ConnectionClosed));
    assert!(session.connection.is_closed());
    session.connection.close().await;
    assert_eq!(call(&session).await, Err(McpError::ConnectionClosed));
}

#[tokio::test]
async fn known_secrets_are_hidden_in_what_a_server_says_about_a_failure() {
    let (session, mut server) = session().await;
    // The second one starts right before the place where a message is cut.
    let message = format!("no {KNOWN_SECRET}{}{KNOWN_SECRET}", "x".repeat(1006));
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        let error = json!({ "code": 5, "message": message });
        server.refuse(&request, error).await;
    });
    let shown = outcome.unwrap_err().to_string();
    assert!(
        shown.starts_with("the server answered with error 5: no <redacted>xxx"),
        "{shown}"
    );
    assert!(!shown.contains("known"), "{shown}");

    let (failed, _server) = connect("", |mut server| async move {
        let request = server.expect("initialize").await;
        server.reply(&request, initialized(KNOWN_SECRET)).await;
        server
    })
    .await;
    let version = "<redacted>".into();
    let expected = McpServerError::Handshake(McpError::UnsupportedVersion { version });
    assert_eq!(failed.unwrap_err(), expected);

    let (session, _server) = connect("", |mut server| async move {
        server.handshake().await;
        let nameless = json!({ "name": format!("t-{KNOWN_SECRET}"), "inputSchema": 1 });
        server.page(json!([nameless]), None).await;
        server
    })
    .await;
    let failures = session.unwrap().tools.failures;
    assert_eq!(failures[0].tool(), "t-<redacted>");
}

#[tokio::test]
async fn lines_that_are_no_answer_to_the_call_are_skipped() {
    let (session, mut server) = session().await;
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        for line in ["", "not json", "{", "{\"jsonrpc\":\"2.0\",\"id\":", "\u{0}"] {
            server.write(line).await;
        }
        for id in [json!(99_999), json!("other"), json!(-1)] {
            server
                .reply(&json!({ "id": id }), text_result("wrong"))
                .await;
            server
                .refuse(
                    &json!({ "id": id }),
                    json!({ "code": 1, "message": "wrong" }),
                )
                .await;
        }
        // Without an id the error belongs to no call.
        server
            .write(r#"{"jsonrpc":"2.0","error":{"code":1,"message":"wrong"}}"#)
            .await;
        server
            .write(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#)
            .await;
        server.reply(&request, text_result("right")).await;
    });
    assert_eq!(outcome, Ok(text("right")));
}

#[tokio::test]
async fn json_that_is_no_message_does_not_end_the_connection() {
    let (session, mut server) = session().await;
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        for line in ["[]", "3", "null", "{}"] {
            server.write(line).await;
            let answer = server.next().await.unwrap();
            assert_eq!(answer["error"]["code"], -32600, "{line}: {answer}");
        }
        server.reply(&request, text_result("right")).await;
    });
    assert_eq!(outcome, Ok(text("right")));
}

#[tokio::test]
async fn an_answer_over_the_size_limit_fails_only_its_call() {
    let max_bytes = 16 * 1024 * 1024;
    let (session, mut server) = session().await;
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        let large = text_result(&"x".repeat(max_bytes));
        server.reply(&request, large).await;
    });
    assert_eq!(outcome, Err(McpError::ResponseTooLarge { max_bytes }));

    let almost = "x".repeat(max_bytes - 1000);
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        server.reply(&request, text_result(&almost)).await;
    });
    assert_eq!(outcome, Ok(text(&almost)));
}

#[tokio::test]
async fn an_error_from_the_server_is_short_visible_and_without_its_data() {
    let (session, mut server) = session().await;
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        let message = format!("no\u{202e}\n{}", "x".repeat(100_000));
        let error = json!({ "code": -32602, "message": message, "data": SENTINEL });
        server.refuse(&request, error).await;
    });
    let error = outcome.unwrap_err();
    let shown = error.to_string();
    assert!(
        shown.starts_with("the server answered with error -32602: no\\u{202e}\\nxxx"),
        "{shown}"
    );
    assert!(shown.len() < 1100, "{}", shown.len());
    assert!(!format!("{error:?}{shown}").contains(SENTINEL), "{shown}");
}

#[tokio::test]
async fn content_that_is_not_text_is_named_without_its_data_or_address() {
    let result = result_of(json!({
        "content": [
            { "type": "text", "text": "before" },
            { "type": "image", "data": SENTINEL, "mimeType": "image/png" },
            { "type": "audio", "data": SENTINEL, "mimeType": "audio/\u{202e}wav" },
            { "type": "resource_link", "uri": SENTINEL, "name": SENTINEL },
            { "type": "resource", "resource": { "uri": SENTINEL, "blob": SENTINEL,
                                                "mimeType": "x".repeat(1000) } },
            { "type": "resource", "resource": { "uri": SENTINEL, "text": "embedded" } },
        ],
        "structuredContent": { "unused": SENTINEL },
        "isError": true,
    }))
    .await
    .unwrap();
    let omitted = |kind, mime_type: Option<&str>| McpResultBlock::Omitted {
        kind,
        mime_type: mime_type.map(str::to_string),
    };
    let long_type = format!("{}…", "x".repeat(125));
    assert_eq!(
        result,
        McpCallResult {
            is_error: true,
            blocks: vec![
                McpResultBlock::Text("before".into()),
                omitted(OmittedContent::Image, Some("image/png")),
                omitted(OmittedContent::Audio, Some("audio/\\u{202e}wav")),
                omitted(OmittedContent::ResourceLink, None),
                omitted(OmittedContent::BinaryResource, Some(&long_type)),
                McpResultBlock::Text("embedded".into()),
            ],
        }
    );
}

#[tokio::test]
async fn structured_content_stands_in_for_missing_text() {
    let structured = json!({ "b": [2, 1], "a": { "d": null, "c": 1 } });
    let result = result_of(json!({ "content": [], "structuredContent": structured })).await;
    assert_eq!(result, Ok(text(r#"{"a":{"c":1,"d":null},"b":[2,1]}"#)));
    let result = result_of(json!({})).await.unwrap();
    assert_eq!((result.is_error, result.blocks), (false, vec![]));
}

#[tokio::test]
async fn a_result_of_another_shape_is_an_error() {
    for result in [
        json!({ "content": [{ "type": "hologram", "data": SENTINEL }] }),
        json!({ "content": SENTINEL }),
        json!({ "content": [], "isError": SENTINEL }),
        json!({ "tools": [] }),
        json!([SENTINEL]),
        json!({ "resultType": "input_required", "requestState": SENTINEL,
                "inputRequests": { "a": { "method": "roots/list" } } }),
    ] {
        let shown = result.to_string();
        assert_eq!(
            result_of(result).await,
            Err(McpError::UnexpectedResponse),
            "{shown}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_handshake_that_fails_says_why() {
    let after = Duration::from_secs(15);
    let sentinel_error = json!({ "code": 5, "message": "no", "data": SENTINEL });
    for (reply, expected) in [
        (None, McpError::TimedOut { after }),
        (
            Some(json!({ "error": sentinel_error })),
            McpError::Rejected {
                code: 5,
                message: "no".into(),
            },
        ),
        (
            Some(json!({ "result": initialized("1999-01-01\u{202e}") })),
            McpError::UnsupportedVersion {
                version: "1999-01-01\\u{202e}".into(),
            },
        ),
        (
            Some(json!({ "result": { "name": SENTINEL } })),
            McpError::UnexpectedResponse,
        ),
        (
            Some(json!({ "result": { "tools": [] } })),
            McpError::UnexpectedResponse,
        ),
        (
            Some(json!({ "id": 99, "result": initialized("2025-11-25") })),
            McpError::UnexpectedResponse,
        ),
    ] {
        let (outcome, _server) = connect("", |mut server| async move {
            let request = server.expect("initialize").await;
            if let Some(mut reply) = reply {
                reply["jsonrpc"] = "2.0".into();
                if reply.get("id").is_none() {
                    reply["id"] = request["id"].clone();
                }
                server.write(&reply.to_string()).await;
            }
            server
        })
        .await;
        let error = outcome.unwrap_err();
        assert!(!format!("{error}{error:?}").contains(SENTINEL), "{error:?}");
        assert_eq!(error, McpServerError::Handshake(expected));
    }
}

#[tokio::test]
async fn a_server_that_goes_away_before_the_session_starts_is_a_failure() {
    let config = server_for_test("");
    let (reader, writer, mut server) = link();
    let (outcome, _input) = tokio::join!(connect_streams(&config, reader, writer), async {
        server.expect("initialize").await;
        drop(server.output);
        server.input
    });
    let expected = McpServerError::Handshake(McpError::ConnectionClosed);
    assert_eq!(outcome.unwrap_err(), expected);
}

#[tokio::test(start_paused = true)]
async fn the_startup_timeout_covers_the_handshake_and_the_list() {
    let started = Instant::now();
    let (outcome, _server) = connect("startup_timeout_secs = 10\n", |mut server| async move {
        let request = server.expect("initialize").await;
        tokio::time::sleep(Duration::from_secs(9)).await;
        server.reply(&request, initialized("2025-11-25")).await;
        server.expect("notifications/initialized").await;
        server.expect("tools/list").await;
        server
    })
    .await;
    let after = Duration::from_secs(10);
    let expected = McpServerError::ListTools(McpError::TimedOut { after });
    assert_eq!(outcome.unwrap_err(), expected);
    assert_eq!(started.elapsed(), after);
}

#[tokio::test(start_paused = true)]
async fn the_largest_timeouts_are_no_overflow() {
    let largest = i64::MAX;
    let extra = format!("startup_timeout_secs = {largest}\ntool_timeout_secs = {largest}\n");
    let (session, mut server) = connect(&extra, |mut server| async move {
        server.handshake().await;
        server.page(json!([tool("t")]), None).await;
        server
    })
    .await;
    let session = session.unwrap();
    let (outcome, ()) = tokio::join!(call(&session), async {
        let request = server.expect("tools/call").await;
        server.reply(&request, text_result("done")).await;
    });
    assert_eq!(outcome, Ok(text("done")));
}

#[tokio::test]
async fn a_list_that_fails_on_its_first_page_fails_the_server() {
    for (reply, expected) in [
        (
            json!({ "error": { "code": -32601, "message": "no tools" } }),
            McpError::Rejected {
                code: -32601,
                message: "no tools".into(),
            },
        ),
        (
            json!({ "result": { "tools": SENTINEL } }),
            McpError::UnexpectedResponse,
        ),
        (json!({ "result": {} }), McpError::UnexpectedResponse),
        (
            json!({ "result": { "tools": [], "nextCursor": 1 } }),
            McpError::UnexpectedResponse,
        ),
    ] {
        let (outcome, mut server) = connect("", |mut server| async move {
            server.handshake().await;
            let request = server.expect("tools/list").await;
            let mut reply = reply;
            reply["jsonrpc"] = "2.0".into();
            reply["id"] = request["id"].clone();
            server.write(&reply.to_string()).await;
            server
        })
        .await;
        assert_eq!(outcome.unwrap_err(), McpServerError::ListTools(expected));
        assert_eq!(server.next().await, None);
    }
}

#[tokio::test(start_paused = true)]
async fn a_list_that_breaks_off_later_is_partial() {
    let after = Duration::from_secs(15);
    for (error, expected) in [
        (
            Some(json!({ "code": 5, "message": "no" })),
            McpError::Rejected {
                code: 5,
                message: "no".into(),
            },
        ),
        (None, McpError::TimedOut { after }),
    ] {
        let (session, mut server) = connect("", |mut server| async move {
            server.handshake().await;
            server.page(json!([tool("t")]), Some("1")).await;
            let request = server.expect("tools/list").await;
            match error {
                Some(error) => server.refuse(&request, error).await,
                None => {
                    let cancelled = server.expect("notifications/cancelled").await;
                    assert_eq!(cancelled["params"]["requestId"], request["id"]);
                }
            }
            server
        })
        .await;
        let session = session.unwrap();
        assert_eq!(wire_names(&session), ["t"]);
        let partial = Some(PartialList::Interrupted(expected));
        assert_eq!(session.tools.partial, partial);
        let (outcome, ()) = tokio::join!(call(&session), async {
            let request = server.expect("tools/call").await;
            server.reply(&request, text_result("done")).await;
        });
        assert_eq!(outcome, Ok(text("done")));
    }
}

#[tokio::test]
async fn a_server_that_goes_away_during_the_list_is_a_failure() {
    let config = server_for_test("");
    let (reader, writer, mut server) = link();
    let (outcome, _input) = tokio::join!(connect_streams(&config, reader, writer), async {
        server.handshake().await;
        server.page(json!([tool("t")]), Some("1")).await;
        server.expect("tools/list").await;
        drop(server.output);
        server.input
    });
    let expected = McpServerError::ListTools(McpError::ConnectionClosed);
    assert_eq!(outcome.unwrap_err(), expected);
}

#[tokio::test]
async fn a_list_without_an_end_stops_at_the_page_limit() {
    let (session, mut server) = connect("", |mut server| async move {
        server.handshake().await;
        for page in 0..100 {
            let name = page.to_string();
            server.page(json!([tool(&name)]), Some(&name)).await;
        }
        server
    })
    .await;
    let session = session.unwrap();
    assert_eq!(session.tools.tools.len(), 100);
    let partial = Some(PartialList::TooManyPages { max: 100 });
    assert_eq!(session.tools.partial, partial);
    drop(session);
    assert_eq!(server.next().await, None);
}

#[tokio::test]
async fn a_list_that_goes_in_a_circle_stops() {
    let (session, mut server) = connect("", |mut server| async move {
        server.handshake().await;
        server.page(json!([tool("a")]), Some("same")).await;
        server.page(json!([tool("b")]), Some("same")).await;
        server
    })
    .await;
    let session = session.unwrap();
    assert_eq!(wire_names(&session), ["a", "b"]);
    assert_eq!(session.tools.partial, Some(PartialList::RepeatedCursor));
    drop(session);
    assert_eq!(server.next().await, None);
}

#[tokio::test]
async fn one_malformed_tool_does_not_hide_the_others() {
    let (session, _server) = connect("", |mut server| async move {
        server.handshake().await;
        let tools = json!([
            tool("first"),
            { "name": "no schema" },
            { "name": "bad\u{202e}", "inputSchema": SENTINEL },
            { "inputSchema": { "type": "object" } },
            { "name": 3, "inputSchema": { "type": "object" } },
            SENTINEL,
            tool("last"),
        ]);
        server.page(tools, Some("1")).await;
        let cursor = server.page(json!([tool("next")]), None).await;
        assert_eq!(cursor.as_deref(), Some("1"));
        server
    })
    .await;
    let session = session.unwrap();
    assert_eq!(wire_names(&session), ["first", "last", "next"]);
    let failures = &session.tools.failures;
    let names: Vec<_> = failures.iter().map(|failure| failure.tool()).collect();
    assert_eq!(names, ["no schema", "bad\\u{202e}", "", "", ""]);
    for failure in failures {
        assert_eq!(*failure.reason(), McpToolError::Malformed);
        assert!(!format!("{failure}{failure:?}").contains(SENTINEL));
    }
}

#[tokio::test]
async fn huge_and_hostile_definitions_are_cut_or_left_out() {
    let (session, _server) = connect("", |mut server| async move {
        server.handshake().await;
        let mut wordy = tool("wordy\u{202e}\u{1b}");
        wordy["description"] = "é\u{0}".repeat(100_000).into();
        let mut huge = tool("huge");
        huge["inputSchema"]["title"] = "x".repeat(1_000_000).into();
        let long = tool(&"n".repeat(1_000_000));
        let tools = json!([wordy, huge, long, tool("t"), tool("t")]);
        server.page(tools, None).await;
        server
    })
    .await;
    let session = session.unwrap();
    assert_eq!(wire_names(&session), ["wordy\u{202e}\u{1b}", "t", "t"]);
    assert!(session.tools.tools[0].description().len() <= 4096);
    assert_eq!(session.tools.partial, None);
    let shown: Vec<_> = session
        .tools
        .failures
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(shown.len(), 2);
    assert_eq!(
        shown[0],
        "tool `huge` of MCP server `s`: its input schema cannot be used: \
         it is larger than 65536 bytes"
    );
    assert!(shown[1].len() < 300, "{}", shown[1]);
}
