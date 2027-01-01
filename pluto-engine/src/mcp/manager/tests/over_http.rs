use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::json;

use super::*;
use crate::mcp_http::{self, HttpFixture, HttpRequest, SESSION, Server, Wire};

const HEADERS: &str = "headers = { Authorization = \"${env:MY_TOKEN}\", X-Mode = \"fast\" }";
/// So that a test ends soon, and a call that should not time out does not.
const SHORT: &str = "startup_timeout_secs = 1\ntool_timeout_secs = 1";
const SLOW_MACHINE: Duration = Duration::from_secs(10);
const CALLED: &str = "called over HTTP";
const MIB: usize = 1024 * 1024;

/// A server that behaves, except where `instead` says that it has answered.
fn server_but(
    server: Server,
    instead: impl Fn(&HttpRequest, &mut Wire) -> bool + Send + Sync + 'static,
) -> HttpFixture {
    HttpFixture::start(move |request, wire| {
        if !instead(request, wire) {
            server.reply(request, wire);
        }
    })
}

/// A server that does `first` with the first call only.
fn server_with_a_bad_call(
    first: impl Fn(&HttpRequest, &mut Wire) + Send + Sync + 'static,
) -> HttpFixture {
    let calls = AtomicUsize::new(0);
    server_but(Server::default(), move |request, wire| {
        let is_first = is(request, "tools/call") && calls.fetch_add(1, Ordering::SeqCst) == 0;
        if is_first {
            first(request, wire);
        }
        is_first
    })
}

fn is(request: &HttpRequest, rpc: &str) -> bool {
    request.rpc().as_deref() == Some(rpc)
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let waiting = async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let done = tokio::time::timeout(SLOW_MACHINE, waiting).await;
    assert!(done.is_ok(), "timed out: {what}");
}

fn text_of(result: Result<McpCallResult, McpError>) -> String {
    let result = result.expect("a result");
    let [McpResultBlock::Text(text)] = result.blocks.as_slice() else {
        panic!("{:?}", result.blocks);
    };
    text.clone()
}

fn is_closed(runtime: &McpRuntime) -> bool {
    runtime.servers[0].session.connection.is_closed()
}

/// Returns how long it took.
async fn shut_down(runtime: &McpRuntime) -> Duration {
    let started = StdInstant::now();
    let shutdown = tokio::time::timeout(2 * SHUTDOWN_LIMIT, runtime.manager.shutdown());
    assert_eq!(shutdown.await.expect("shutdown ends"), []);
    started.elapsed()
}

/// A URL at which nothing listens.
fn dead_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/mcp", listener.local_addr().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_answers_as_json_or_a_stream_with_or_without_a_session() {
    for (session, streamed) in [(false, false), (false, true), (true, false), (true, true)] {
        let fixture = HttpFixture::serving(Server { session, streamed });
        let runtime = start_one(fixture.entry("a", HEADERS)).await;

        assert_eq!(states(&runtime), ["a: connected, 0 (http)"]);
        assert_eq!(runtime.servers[0].session.tools.tools.len(), 1);
        assert_eq!(text_of(call(&runtime).await), CALLED);
        shut_down(&runtime).await;

        let requests = fixture.requests();
        for (index, request) in requests.iter().enumerate() {
            assert_eq!(request.path, "/mcp");
            assert_eq!(request.header("authorization"), Some(SECRET));
            assert_eq!(request.header("x-mode"), Some("fast"));
            let expected = (session && index > 0).then_some(SESSION);
            assert_eq!(request.header("mcp-session-id"), expected, "{request:?}");
        }
        assert_eq!(fixture.received("initialize").len(), 1);
        assert_eq!(fixture.received("tools/call").len(), 1);
        assert_eq!(fixture.with_method("DELETE").len(), usize::from(session));
        // The stream on which a server can send at any time is not asked for.
        assert_eq!(fixture.with_method("GET").len(), 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_cannot_be_reached_costs_only_itself() {
    let fixture = McpFixture::new();
    let entries = [
        fixture.entry("a", "", ""),
        mcp_http::entry("b", &dead_url(), ""),
    ];
    let runtime = start(&entries).await;

    assert_eq!(names(&runtime), ["a"]);
    let [failure] = runtime.failures.as_slice() else {
        panic!("{:?}", runtime.failures);
    };
    assert_eq!(
        failure.to_string(),
        "MCP server `b` (config.toml): the session could not be started: \
         the server cannot be reached"
    );
    assert!(call(&runtime).await.is_ok());
    shut_down(&runtime).await;
}

/// Ways to keep a client waiting for the answer to a request.
fn stall(way: usize, wire: &mut Wire) {
    let pause = Duration::from_millis(50);
    match way {
        0 => wire.hold(),
        1 => {
            wire.begin_events();
            wire.repeat(b": still here\n\n", pause);
        }
        2 => {
            wire.begin(200, &[("Content-Type", "application/json")]);
            wire.repeat(b" ", pause);
        }
        _ => {
            wire.begin_events();
            wire.hold();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_ends_with_its_timeout_however_the_server_delays() {
    for (method, step) in [
        ("initialize", "the session could not be started"),
        (
            "notifications/initialized",
            "the session could not be started",
        ),
        ("tools/list", "the tools could not be listed"),
    ] {
        for way in 0..4 {
            // The head of a stream is an answer to a notification.
            if method == "notifications/initialized" && way != 0 {
                continue;
            }
            let fixture = server_but(Server::default(), move |request, wire| {
                let stalls = is(request, method);
                if stalls {
                    stall(way, wire);
                }
                stalls
            });
            let started = StdInstant::now();
            let failure = failure_of(fixture.entry("a", SHORT)).await;

            assert_eq!(
                failure.to_string(),
                format!("{step}: the server did not answer within 1 s"),
                "{method} {way}"
            );
            assert!(started.elapsed() < SLOW_MACHINE);
            eventually("the request is given up", || fixture.hung_up() > 0).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_fails_ends_the_request_that_resumes_an_answer() {
    let fixture = server_but(Server::default(), |request, wire| {
        if is(request, "tools/list") {
            broken_stream(wire);
        } else if request.method == "GET" {
            wire.hold();
        } else {
            return false;
        }
        true
    });

    let failure = failure_of(fixture.entry("a", "startup_timeout_secs = 2")).await;

    assert_eq!(
        failure.to_string(),
        "the tools could not be listed: the server did not answer within 2 s"
    );
    assert_eq!(fixture.with_method("GET").len(), 1);
    eventually("the request is given up", || fixture.hung_up() > 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_ends_with_its_timeout_however_the_server_delays() {
    for way in 0..4 {
        let fixture = server_with_a_bad_call(move |_, wire| stall(way, wire));
        let runtime = start_one(fixture.entry("a", SHORT)).await;

        let started = StdInstant::now();
        let error = call(&runtime).await.unwrap_err();

        let after = Duration::from_secs(1);
        assert_eq!(error, McpError::TimedOut { after }, "{way}");
        assert!(started.elapsed() < SLOW_MACHINE);
        eventually("the server is told", || {
            fixture.received("notifications/cancelled").len() == 1
        })
        .await;
        eventually("the request is given up", || fixture.hung_up() > 0).await;
        assert!(!is_closed(&runtime));
        assert_eq!(text_of(call(&runtime).await), CALLED);
        assert_eq!(fixture.received("tools/call").len(), 2);
        shut_down(&runtime).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_tells_the_server_and_leaves_it_usable() {
    let fixture = server_with_a_bad_call(|_, wire| wire.hold());
    let runtime = start_one(fixture.entry("a", "")).await;
    let connection = Arc::clone(&runtime.servers[0].session.connection);
    let running = tokio::spawn(async move { connection.call_tool("t", Map::new()).await });
    eventually("the call arrives", || {
        !fixture.received("tools/call").is_empty()
    })
    .await;

    running.abort();

    eventually("the server is told", || {
        !fixture.received("notifications/cancelled").is_empty()
    })
    .await;
    let cancelled = fixture.received("notifications/cancelled");
    let call_id = fixture.received("tools/call")[0].message()["id"].clone();
    assert_eq!(cancelled[0].message()["params"]["requestId"], call_id);
    eventually("the request is given up", || fixture.hung_up() > 0).await;
    assert_eq!(text_of(call(&runtime).await), CALLED);
    shut_down(&runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_is_not_sent_again() {
    type Bad = fn(&HttpRequest, &mut Wire);
    let cases: [(Bad, McpError); 9] = [
        (|_, _| {}, McpError::Interrupted),
        (
            |_, wire| wire.respond(503, &[], "busy"),
            McpError::HttpStatus { status: 503 },
        ),
        (
            |_, wire| wire.respond(429, &[("Retry-After", "0")], ""),
            McpError::HttpStatus { status: 429 },
        ),
        (
            |_, wire| wire.respond(404, &[], "no such page"),
            McpError::HttpStatus { status: 404 },
        ),
        (|_, wire| wire.begin_events(), McpError::Interrupted),
        (
            |_, wire| wire.respond(200, &[("Content-Type", "text/html")], "<p>"),
            McpError::UnexpectedResponse,
        ),
        (
            |_, wire| wire.respond(401, &[], "who are you"),
            McpError::Unauthorized { status: 401 },
        ),
        (
            |_, wire| wire.respond(401, &[("WWW-Authenticate", "Bearer realm=\"x\"")], ""),
            McpError::Unauthorized { status: 401 },
        ),
        (
            |_, wire| {
                let challenge = "Bearer error=\"insufficient_scope\", scope=\"admin\"";
                wire.respond(403, &[("WWW-Authenticate", challenge)], "");
            },
            McpError::Unauthorized { status: 403 },
        ),
    ];
    for (bad, expected) in cases {
        let fixture = server_with_a_bad_call(bad);
        let runtime = start_one(fixture.entry("a", "")).await;

        assert_eq!(call(&runtime).await.unwrap_err(), expected);
        // It could be reached, whatever it did then.
        assert_eq!(states(&runtime), ["a: connected, 0 (http)"], "{expected}");
        assert_eq!(text_of(call(&runtime).await), CALLED, "{expected}");
        assert_eq!(fixture.received("tools/call").len(), 2, "{expected}");
        assert_eq!(fixture.received("initialize").len(), 1);
        shut_down(&runtime).await;
    }
}

/// An answer that breaks off after an event that it can be resumed after.
fn broken_stream(wire: &mut Wire) {
    wire.begin_events();
    wire.send(b"id: 7\nretry: 0\ndata: \n\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_answer_is_resumed_without_sending_the_call_again() {
    let call_id = Arc::new(Mutex::new(json!(null)));
    let seen = Arc::clone(&call_id);
    let server = Server {
        session: true,
        streamed: true,
    };
    let fixture = server_but(server, move |request, wire| {
        if is(request, "tools/call") {
            *seen.try_lock().unwrap() = request.message()["id"].clone();
            broken_stream(wire);
            return true;
        }
        let resumes = request.method == "GET";
        if resumes {
            let result = json!({ "content": [{ "type": "text", "text": "resumed" }] });
            let id = seen.try_lock().unwrap().clone();
            wire.begin_events();
            wire.event(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }
        resumes
    });
    let runtime = start_one(fixture.entry("a", HEADERS)).await;

    assert_eq!(text_of(call(&runtime).await), "resumed");

    assert_eq!(fixture.received("tools/call").len(), 1);
    let [get] = &fixture.with_method("GET")[..] else {
        panic!("{:?}", fixture.requests());
    };
    assert_eq!(get.header("last-event-id"), Some("7"));
    assert_eq!(get.header("mcp-session-id"), Some(SESSION));
    assert_eq!(get.header("authorization"), Some(SECRET));
    shut_down(&runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resuming_that_fails_is_given_up_after_a_few_attempts() {
    let fixture = server_but(Server::default(), |request, wire| {
        if is(request, "tools/call") {
            broken_stream(wire);
        } else if request.method == "GET" {
            wire.respond(500, &[], "");
        } else {
            return false;
        }
        true
    });
    let runtime = start_one(fixture.entry("a", "")).await;

    assert_eq!(call(&runtime).await.unwrap_err(), McpError::Interrupted);

    let attempts = fixture.with_method("GET").len();
    assert!((1..=4).contains(&attempts), "{attempts}");
    assert_eq!(fixture.received("tools/call").len(), 1);
    assert!(!is_closed(&runtime));
    shut_down(&runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_cannot_make_resuming_busy_or_endless() {
    // Each attempt succeeds and breaks off again, so no count of failures ends it.
    let fixture = server_but(Server::default(), |request, wire| {
        let breaks = is(request, "tools/call") || request.method == "GET";
        if breaks {
            broken_stream(wire);
        }
        breaks
    });
    let runtime = start_one(fixture.entry("a", "tool_timeout_secs = 3")).await;

    let after = Duration::from_secs(3);
    assert_eq!(
        call(&runtime).await.unwrap_err(),
        McpError::TimedOut { after }
    );

    // One every half a second at most.
    let attempts = fixture.with_method("GET").len();
    assert!((2..=7).contains(&attempts), "{attempts}");
    // Longer than the pause between two attempts.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let later = fixture.with_method("GET").len();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(fixture.with_method("GET").len(), later);
    assert_eq!(fixture.received("tools/call").len(), 1);
    shut_down(&runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_forgot_the_session_is_closed() {
    let server = Server {
        session: true,
        streamed: false,
    };
    let fixture = server_but(server, |request, wire| {
        let forgot = is(request, "tools/call");
        if forgot {
            wire.respond(404, &[], "unknown session");
        }
        forgot
    });
    let runtime = start_one(fixture.entry("a", "")).await;

    assert_eq!(call(&runtime).await.unwrap_err(), McpError::SessionEnded);

    assert!(is_closed(&runtime));
    assert_eq!(states(&runtime), ["a: closed, 0 (http)"]);
    let requests = fixture.requests().len();
    assert_eq!(
        call(&runtime).await.unwrap_err(),
        McpError::ConnectionClosed
    );
    assert_eq!(fixture.requests().len(), requests);
    assert_eq!(fixture.received("initialize").len(), 1);
    assert_eq!(fixture.received("tools/call").len(), 1);
    shut_down(&runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_cannot_be_reached_for_a_call_is_tried_again_at_the_next() {
    for session in [false, true] {
        let calls = AtomicUsize::new(0);
        let server = Server {
            session,
            streamed: false,
        };
        let mut fixture = server_but(server, move |request, wire| {
            // The first call that arrives gets an error, which also reaches it.
            let fails = is(request, "tools/call") && calls.fetch_add(1, Ordering::SeqCst) == 0;
            if fails {
                wire.respond(503, &[], "");
            }
            fails
        });
        let runtime = start_one(fixture.entry("a", "")).await;

        fixture.go_away();
        for _ in 0..2 {
            assert_eq!(call(&runtime).await.unwrap_err(), McpError::Unreachable);
            assert!(!is_closed(&runtime));
            assert_eq!(states(&runtime), ["a: unreached, 0 (http)"]);
        }
        assert_eq!(fixture.received("tools/call").len(), 0);

        fixture.come_back();
        let status = 503;
        assert_eq!(
            call(&runtime).await.unwrap_err(),
            McpError::HttpStatus { status }
        );
        assert_eq!(states(&runtime), ["a: connected, 0 (http)"]);
        assert_eq!(text_of(call(&runtime).await), CALLED);
        assert_eq!(fixture.received("tools/call").len(), 2);
        assert_eq!(fixture.received("initialize").len(), 1);

        fixture.go_away();
        assert_eq!(call(&runtime).await.unwrap_err(), McpError::Unreachable);
        fixture.come_back();
        // The session is ended although the last request did not get there.
        shut_down(&runtime).await;
        assert_eq!(fixture.with_method("DELETE").len(), usize::from(session));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_does_not_wait_for_a_server_that_is_gone() {
    let mut fixture = HttpFixture::serving(Server {
        session: true,
        streamed: false,
    });
    let runtime = start_one(fixture.entry("a", "")).await;
    fixture.go_away();

    assert!(shut_down(&runtime).await < SLOW_MACHINE);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_request_is_sent_on_a_connection_that_has_been_used() {
    // A server that has closed an idle connection looks like this to the client.
    let fixture = HttpFixture::start(|request, wire| {
        wire.keep_open();
        Server::default().reply(request, wire);
    });
    let runtime = start_one(fixture.entry("a", "")).await;

    for _ in 0..3 {
        assert_eq!(text_of(call(&runtime).await), CALLED);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shut_down(&runtime).await;
}

#[test]
fn a_header_value_is_not_in_the_debug_output_of_the_headers() {
    let entry = mcp_http::entry("a", "http://127.0.0.1:9/mcp", HEADERS);
    let set = servers(&[entry]);
    let McpTransport::StreamHttp(server) = set.servers[0].1.transport() else {
        panic!("{set:?}");
    };
    let headers = crate::mcp::http::resolve_headers(server, &user()).unwrap();

    assert_eq!(headers.values.len(), 2);
    let shown = format!("{:?}", headers.values);
    assert!(!shown.contains(SECRET), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_within_its_limit_whatever_the_server_does() {
    let session = Server {
        session: true,
        streamed: false,
    };
    // Never answers the request to end the session.
    let silent = server_but(session, |request, wire| {
        let ends = request.method == "DELETE";
        if ends {
            wire.hold();
        }
        ends
    });
    let runtime = start_one(silent.entry("a", "")).await;
    assert!(shut_down(&runtime).await < SHUTDOWN_LIMIT + Duration::from_secs(1));
    assert_eq!(silent.with_method("DELETE").len(), 1);

    // In a call, with an answer that says nothing or never stops.
    for floods in [false, true] {
        let busy = server_but(session, move |request, wire| {
            let called = is(request, "tools/call");
            if called {
                wire.begin_events();
                if floods {
                    let notification = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/message",
                        "params": { "level": "info", "data": "x" },
                    });
                    let event = format!("data: {notification}\n\n");
                    wire.repeat(event.as_bytes(), Duration::ZERO);
                } else {
                    wire.hold();
                }
            }
            called
        });
        let runtime = start_one(busy.entry("a", "")).await;
        let connection = Arc::clone(&runtime.servers[0].session.connection);
        let running = tokio::spawn(async move { connection.call_tool("t", Map::new()).await });
        eventually("the call arrives", || {
            !busy.received("tools/call").is_empty()
        })
        .await;

        let took = shut_down(&runtime).await;

        assert!(
            took < SHUTDOWN_LIMIT + Duration::from_secs(1),
            "{floods} {took:?}"
        );
        let ended = tokio::time::timeout(SLOW_MACHINE, running).await;
        assert!(ended.expect("the call ends").unwrap().is_err());
        if !floods {
            assert!(took < Duration::from_secs(3), "{took:?}");
            assert_eq!(busy.with_method("DELETE").len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_of_the_server_is_refused_while_the_call_goes_on() {
    let answered = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&answered);
    let fixture = server_but(Server::default(), move |request, wire| {
        let message = request.message();
        if is(request, "tools/call") {
            wire.begin_events();
            for number in 0..20 {
                let id = format!("theirs-{number}");
                wire.event(&json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }));
            }
            while !seen.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let result = json!({ "content": [{ "type": "text", "text": "done" }] });
            wire.event(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }));
        } else if request.method == "POST" && message["method"].is_null() {
            // An answer to a request of the server, which is never accepted.
            seen.store(true, Ordering::SeqCst);
            wire.hold();
        } else {
            return false;
        }
        true
    });
    let runtime = start_one(fixture.entry("a", "tool_timeout_secs = 3")).await;

    assert_eq!(text_of(call(&runtime).await), "done");

    let requests = fixture.requests();
    let answers: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "POST" && request.rpc().is_none())
        .map(HttpRequest::message)
        .collect();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["id"], "theirs-0");
    assert_eq!(answers[0]["error"]["code"], -32601);
    shut_down(&runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_to_another_server_is_not_followed() {
    let other = HttpFixture::serving(Server::default());
    let elsewhere = other.url();
    for moved in ["initialize", "tools/list", "tools/call", "DELETE", "GET"] {
        let location = elsewhere.clone();
        let session = Server {
            session: true,
            streamed: false,
        };
        let fixture = server_but(session, move |request, wire| {
            let redirects = is(request, moved) || request.method == moved;
            if redirects {
                wire.respond(307, &[("Location", &location)], "");
            } else if moved == "GET" && is(request, "tools/call") {
                broken_stream(wire);
                return true;
            }
            redirects
        });
        let entry = fixture.entry("a", HEADERS);
        if moved == "initialize" || moved == "tools/list" {
            let failure = failure_of(entry).await.to_string();
            let expected = "the server redirects to another place (HTTP 307), \
                            which is not followed";
            assert!(failure.ends_with(expected), "{failure}");
        } else {
            let runtime = start_one(entry).await;
            let result = call(&runtime).await;
            match moved {
                "tools/call" => {
                    let status = 307;
                    assert_eq!(result.unwrap_err(), McpError::Redirected { status });
                }
                "GET" => assert_eq!(result.unwrap_err(), McpError::Interrupted),
                _ => assert_eq!(text_of(result), CALLED),
            }
            shut_down(&runtime).await;
        }
        let asked = fixture.requests();
        assert!(
            asked.iter().any(|it| is(it, moved) || it.method == moved),
            "{moved}"
        );
    }
    let received = other.requests();
    assert!(received.is_empty(), "{received:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_on_the_same_server_is_followed_if_it_keeps_the_message() {
    for (status, followed) in [
        (307, true),
        (308, true),
        (301, false),
        (302, false),
        (303, false),
    ] {
        let fixture = server_but(Server::default(), move |request, wire| {
            let moved = request.path == "/mcp" && is(request, "tools/call");
            if moved {
                wire.respond(status, &[("Location", "/new")], "");
            }
            moved
        });
        let runtime = start_one(fixture.entry("a", HEADERS)).await;

        let result = call(&runtime).await;

        let calls = fixture.received("tools/call");
        let paths: Vec<_> = calls.iter().map(|call| call.path.as_str()).collect();
        if followed {
            assert_eq!(text_of(result), CALLED, "{status}");
            assert_eq!(paths, ["/mcp", "/new"]);
            assert_eq!(calls[1].header("authorization"), Some(SECRET));
        } else {
            assert_eq!(result.unwrap_err(), McpError::Redirected { status });
            assert_eq!(paths, ["/mcp"]);
        }
        shut_down(&runtime).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_cannot_redirect_in_circles() {
    let fixture = HttpFixture::start(|_, wire| wire.respond(307, &[("Location", "/mcp")], ""));
    let failure = failure_of(fixture.entry("a", "")).await;
    assert!(failure.to_string().contains("HTTP 307"), "{failure}");
    assert_eq!(fixture.requests().len(), 4);
}

/// Sends `prefix`, then `part` until it is `total` bytes or the client is gone.
fn pour(wire: &mut Wire, prefix: &[u8], part: u8, total: usize) {
    wire.send(prefix);
    let chunk = vec![part; 64 * 1024];
    for _ in 0..total.div_ceil(chunk.len()) {
        if !wire.send(&chunk) {
            return;
        }
    }
    wire.hold();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_is_too_large_is_not_read_to_its_end() {
    let too_large = McpError::ResponseTooLarge {
        max_bytes: 16 * MIB,
    };
    type Flood = fn(&mut Wire);
    let cases: [Flood; 4] = [
        |wire| {
            let length = (17 * MIB).to_string();
            let headers = [
                ("Content-Type", "application/json"),
                ("Content-Length", length.as_str()),
            ];
            wire.begin(200, &headers);
            wire.hold();
        },
        |wire| {
            wire.begin(200, &[("Content-Type", "application/json")]);
            pour(wire, b"\"", b'x', 64 * MIB);
        },
        |wire| {
            wire.begin_events();
            pour(wire, b"data: ", b'x', 64 * MIB);
        },
        |wire| {
            wire.begin_events();
            let line = format!("data: {}\n", "x".repeat(MIB));
            for _ in 0..64 {
                if !wire.send(line.as_bytes()) {
                    return;
                }
            }
            wire.hold();
        },
    ];
    for (case, flood) in cases.into_iter().enumerate() {
        let fixture = server_with_a_bad_call(move |_, wire| flood(wire));
        let runtime = start_one(fixture.entry("a", "")).await;

        let started = StdInstant::now();
        assert_eq!(call(&runtime).await.unwrap_err(), too_large, "{case}");

        assert!(started.elapsed() < SLOW_MACHINE);
        assert!(!is_closed(&runtime), "{case}");
        assert_eq!(text_of(call(&runtime).await), CALLED, "{case}");
        shut_down(&runtime).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_answer_and_the_start_have_the_same_limit() {
    let fixture = server_but(Server::default(), |request, wire| {
        if is(request, "tools/call") {
            broken_stream(wire);
        } else if request.method == "GET" {
            wire.begin_events();
            pour(wire, b"data: ", b'x', 64 * MIB);
        } else {
            return false;
        }
        true
    });
    let runtime = start_one(fixture.entry("a", "tool_timeout_secs = 8")).await;
    let max_bytes = 16 * MIB;
    assert_eq!(
        call(&runtime).await.unwrap_err(),
        McpError::ResponseTooLarge { max_bytes }
    );
    shut_down(&runtime).await;

    for events in [false, true] {
        let fixture = server_but(Server::default(), move |request, wire| {
            let first = is(request, "initialize");
            if first && events {
                wire.begin_events();
                pour(wire, b"data: ", b'x', 64 * MIB);
            } else if first {
                wire.begin(200, &[("Content-Type", "application/json")]);
                pour(wire, b"\"", b'x', 64 * MIB);
            }
            first
        });
        let started = StdInstant::now();
        let failure = failure_of(fixture.entry("a", "startup_timeout_secs = 8")).await;
        assert!(
            !matches!(
                failure,
                McpServerError::Handshake(McpError::TimedOut { .. })
            ),
            "{events} {failure}"
        );
        assert!(started.elapsed() < Duration::from_secs(8));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_message_within_the_limit_arrives() {
    for streamed in [false, true] {
        let server = Server {
            session: false,
            streamed,
        };
        let fixture = server_but(server, move |request, wire| {
            let called = is(request, "tools/call");
            if called {
                let text = "x".repeat(15 * MIB);
                let result = json!({ "content": [{ "type": "text", "text": text }] });
                let id = request.message()["id"].clone();
                let answer = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                server.answer(&answer, &[], wire);
            }
            called
        });
        let runtime = start_one(fixture.entry("a", "")).await;
        assert_eq!(text_of(call(&runtime).await).len(), 15 * MIB);
        shut_down(&runtime).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_header_can_name_variables_inside_other_text() {
    let fixture = HttpFixture::serving(Server::default());
    let headers = "headers = { Authorization = \"Bearer ${env:MY_TOKEN}\", \
                   X-Pair = \"${env:MY_TOKEN}:${env:OTHER_TOKEN};\" }";
    let runtime = start_one(fixture.entry("a", headers)).await;
    shut_down(&runtime).await;

    let request = &fixture.requests()[0];
    let bearer = format!("Bearer {SECRET}");
    assert_eq!(request.header("authorization"), Some(bearer.as_str()));
    let pair = format!("{SECRET}:{UNRELATED_SECRET};");
    assert_eq!(request.header("x-pair"), Some(pair.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_header_value_is_read_when_the_server_starts() {
    let fixture = HttpFixture::serving(Server::default());
    for value in ["${env:NOT_SET}", "Bearer ${env:NOT_SET}"] {
        let entry = fixture.entry("a", &format!("headers = {{ X-A = \"{value}\" }}"));
        assert_eq!(
            failure_of(entry).await.to_string(),
            "the environment variable `NOT_SET` is not set"
        );
    }

    let user = UserEnvironment::from_pairs(&[("TWO_LINES", "SECRET-first\nsecond")]);
    let entry = fixture.entry("a", "headers = { X-A = \"${env:TWO_LINES}\" }");
    let workspace = tempfile::tempdir().unwrap();
    let runtime =
        McpRuntime::start_for(servers(&[entry]), Vec::new(), workspace.path(), &user).await;
    let [failure] = runtime.failures.as_slice() else {
        panic!("{:?}", runtime.failures);
    };
    assert_eq!(
        failure.reason().to_string(),
        "the value of the header `x-a` contains characters that a header cannot hold"
    );
    assert_eq!(fixture.requests().len(), 0);
}

#[test]
fn no_secret_of_an_http_server_is_in_an_error_a_log_or_debug_output() {
    const BEARER: &str = "SECRET-after-the-scheme";
    const IN_PATH: &str = "SECRET-in-the-path";
    const IN_QUERY: &str = "SECRET-in-the-query";
    const IN_BODY: &str = "SECRET-only-the-server-has";
    const INSIDE: &str = "SECRET-inside-other-text";
    let secrets = [SECRET, BEARER, IN_PATH, IN_QUERY, IN_BODY, INSIDE];
    let mut shown = String::new();
    let captured = crate::log_capture::capture(|| {
        let tokio = tokio::runtime::Runtime::new().unwrap();
        tokio.block_on(async {
            let session = Server {
                session: true,
                streamed: true,
            };
            // Quotes what it got back in each way that a server has.
            let echo = |status: u16| {
                server_but(session, move |request, wire| {
                    let sent = request.header("authorization").unwrap_or_default();
                    let token = sent.trim_start_matches("Bearer ");
                    let quoted = format!("bad {token} at {}", request.path);
                    if is(request, "initialize") && status > 0 {
                        let target = format!("http://127.0.0.1:9/{token}");
                        let headers = [("Location", target.as_str())];
                        wire.respond(status, &headers, &format!("{quoted} {IN_BODY}"));
                    } else if is(request, "tools/call") || is(request, "initialize") && status == 0
                    {
                        let error = json!({ "code": -32000, "message": quoted });
                        let id = request.message()["id"].clone();
                        let answer = json!({ "jsonrpc": "2.0", "id": id, "error": error });
                        session.answer(&answer, &[], wire);
                    } else if request.method == "DELETE" {
                        wire.respond(500, &[], &quoted);
                    } else {
                        return false;
                    }
                    true
                })
            };
            let good = server_but(session, move |request, wire| {
                let called = is(request, "tools/call");
                if called {
                    let sent = request.header("authorization").unwrap_or_default();
                    let error = json!({ "code": -32000, "message": format!("bad {sent}") });
                    let id = request.message()["id"].clone();
                    let answer = json!({ "jsonrpc": "2.0", "id": id, "error": error });
                    session.answer(&answer, &[], wire);
                } else if request.method == "DELETE" {
                    wire.respond(
                        500,
                        &[],
                        request.header("authorization").unwrap_or_default(),
                    );
                }
                called || request.method == "DELETE"
            });
            let refusals = [0, 302, 401, 500].map(echo);
            let bearer = "headers = { Authorization = \"${env:BEARER}\" }";
            let with_url = |server: &HttpFixture| {
                let url = server
                    .url()
                    .replace("/mcp", &format!("/{IN_PATH}?key={IN_QUERY}"));
                mcp_http::entry("z", &url, "headers = { Authorization = \"${env:BEARER}\" }")
            };
            let mut entries = vec![good.entry("a", HEADERS)];
            for (index, server) in refusals.iter().enumerate() {
                entries.push(server.entry(&format!("b{index}"), bearer));
            }
            entries.push(with_url(&refusals[0]));
            entries.push(mcp_http::entry("dead", &dead_url(), bearer));
            // Quotes a header, and what a variable put into it.
            let quoting = server_but(session, move |request, wire| {
                let first = is(request, "initialize");
                if first {
                    let sent = request.header("x-key").unwrap_or_default();
                    let inside = sent.trim_start_matches("key=").trim_end_matches(";v=1");
                    let message = format!("only {inside}, all {sent}");
                    let error = json!({ "code": -32000, "message": message });
                    let id = request.message()["id"].clone();
                    let answer = json!({ "jsonrpc": "2.0", "id": id, "error": error });
                    session.answer(&answer, &[], wire);
                }
                first
            });
            entries.push(quoting.entry("y", "headers = { X-Key = \"key=${env:KEY};v=1\" }"));

            let user = UserEnvironment::from_pairs(&[
                ("MY_TOKEN", SECRET),
                ("BEARER", &format!("Bearer {BEARER}")),
                ("KEY", INSIDE),
            ]);
            let set = servers(&entries);
            let workspace = tempfile::tempdir().unwrap();
            let runtime =
                McpRuntime::start_for(set.clone(), Vec::new(), workspace.path(), &user).await;

            assert_eq!(names(&runtime), ["a"]);
            let error = call(&runtime).await.unwrap_err();
            shown.push_str(&format!("{error}\n{error:?}\n"));
            for failure in &runtime.failures {
                shown.push_str(&format!("{failure}\n{failure:?}\n"));
            }
            shut_down(&runtime).await;
            shown.push_str(&format!("{runtime:?}{set:?}"));
        });
    });
    for expected in [
        "the server answered with error -32000: bad <redacted>",
        "`z` (config.toml): the session could not be started: \
         the server answered with error -32000: bad <redacted> at /<redacted>?key=<redacted>\n",
        "`b1` (config.toml): the session could not be started: the server redirects",
        "the server refused the credentials (HTTP 401)",
        "the server answered with HTTP status 500",
        "the server cannot be reached",
        "the server answered with error -32000: only <redacted>, all <redacted>",
    ] {
        assert!(shown.contains(expected), "{expected}\n{shown}");
    }
    let (logged, by_the_library) = split_log(&captured);
    // Not even the library gets the body of a response that is an error.
    assert!(!by_the_library.contains(IN_BODY), "{by_the_library}");
    for text in [shown, logged] {
        for secret in secrets {
            assert!(!text.contains(secret), "{secret}\n{text}");
        }
    }
}
