//! The mock server must produce a stream the *real* parser accepts.
//!
//! Spawns the actual binary and reads it over TCP rather than calling its
//! internals, because the whole point of a server (over an in-process fake) is
//! the HTTP and SSE framing — which is exactly what unit-testing its functions
//! would skip.
//!
//! Driven from a fixture, not from `~/.pluto/pluto.db`: a test that read the
//! developer's own history would pass or fail based on what they happened to do
//! yesterday.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::Duration;

use pluto_engine::providers::eventsource_stream::Event as SseEvent;
use pluto_engine::providers::openai::OpenAiParser;
use pluto_engine::providers::{SseStreamParser, StreamEvent};

/// A fixture whose turn 1 carries a tool call with arguments long enough to be
/// split across several stream chunks — the case the assembler exists for.
const FIXTURE: &str = r#"[
  { "content": "Hello, I can help with that.", "reasoning": "A greeting needs no tools." },
  {
    "content": "Let me look at the workspace.",
    "reasoning": "I should list the directory before answering.",
    "tool_calls": [
      {
        "id": "call-abc123",
        "name": "list_directory",
        "args": "{\"absolute_path\": \"/Users/example/dev/project\", \"max_depth\": 2}"
      }
    ]
  }
]"#;

struct Server {
    child: Child,
    port: u16,
    stderr_events: Receiver<String>,
    stderr_reader: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.stderr_reader.take()
            && let Err(error) = reader.join()
        {
            eprintln!("mock-llm stderr reader panicked: {error:?}");
        }
    }
}

impl Server {
    fn wait_for_selected_turn(&self, index: usize) {
        let selected = format!("-> turn {index}");
        let mut observed = Vec::new();
        loop {
            match self.stderr_events.recv_timeout(Duration::from_secs(10)) {
                Ok(event) if event.starts_with(&selected) => return,
                Ok(event) => observed.push(event),
                Err(error) => {
                    panic!("waiting for {selected:?}: {error}; observed {observed:#?}")
                }
            }
        }
    }
}

fn start(fixture: &std::path::Path) -> Server {
    start_with_order(fixture, false)
}

fn start_in_order(fixture: &std::path::Path) -> Server {
    start_with_order(fixture, true)
}

fn start_with_order(fixture: &std::path::Path, sequential: bool) -> Server {
    // `--port 0` and read back the port the OS assigned. Choosing one here and
    // passing it in races with every other process on the machine.
    let mut command = Command::new(env!("CARGO_BIN_EXE_mock-llm"));
    command.args(["--port", "0"]);
    if sequential {
        command.arg("--sequential");
    }
    let mut child = command
        .arg("--fixture")
        .arg(fixture)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn mock-llm");

    // The announcement is written after `bind`, so reading it is the readiness
    // wait — no polling, and no fixed sleep to be flaky or slow.
    let stdout = child.stdout.take().expect("piped stdout");
    let mut announcement = String::new();
    BufReader::new(stdout)
        .read_line(&mut announcement)
        .expect("read port announcement");
    let port = announcement
        .trim()
        .strip_prefix("listening 127.0.0.1:")
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or_else(|| {
            let _ = child.kill();
            let mut stderr = String::new();
            match child.stderr.take() {
                Some(mut pipe) => {
                    if let Err(error) = pipe.read_to_string(&mut stderr) {
                        stderr.push_str(&format!(" (failed to read stderr: {error})"));
                    }
                }
                None => stderr.push_str("<stderr pipe unavailable>"),
            }
            panic!("mock-llm did not announce a port; said {announcement:?}; stderr: {stderr}")
        });
    let stderr = child.stderr.take().expect("piped stderr");
    let (stderr_tx, stderr_events) = mpsc::channel();
    let stderr_reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if stderr_tx.send(line).is_err() {
                break;
            }
        }
    });
    Server {
        child,
        port,
        stderr_events,
        stderr_reader: Some(stderr_reader),
    }
}

/// Ask for the reply that follows `assistant_turns` assistant messages.
fn request(port: u16, assistant_turns: usize) -> Vec<StreamEvent> {
    let mut messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
    for index in 0..assistant_turns {
        messages
            .push(serde_json::json!({"role": "assistant", "content": format!("reply {index}")}));
        messages.push(serde_json::json!({"role": "user", "content": "continue"}));
    }
    let response = request_with_messages(port, messages);
    assert_eq!(
        response.status, 200,
        "unexpected HTTP status: {response:#?}"
    );
    assert!(
        response.parser_error.is_none(),
        "the engine rejected the mock stream: {response:#?}"
    );
    response.events
}

#[derive(Debug)]
struct ParsedResponse {
    status: u16,
    events: Vec<StreamEvent>,
    parser_error: Option<String>,
}

fn request_with_messages(port: u16, messages: Vec<serde_json::Value>) -> ParsedResponse {
    let body = serde_json::json!({
        "model": "mock/replay",
        "stream": true,
        "messages": messages,
    })
    .to_string();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .expect("write request");
    stream.flush().expect("flush");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .expect("read status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("HTTP response has a status code");
    let mut header = String::new();
    loop {
        header.clear();
        if reader.read_line(&mut header).expect("read response header") == 0
            || header.trim().is_empty()
        {
            break;
        }
    }

    let mut parser = OpenAiParser::new();
    let mut events = Vec::new();
    let mut parser_error = None;
    for line in reader.lines().map_while(Result::ok) {
        if let Some(data) = line.strip_prefix("data: ") {
            match parser.parse_event(SseEvent {
                event: "message".to_string(),
                data: data.to_string(),
                id: String::new(),
                retry: None,
            }) {
                Ok(parsed) => events.extend(parsed),
                Err(error) => {
                    parser_error = Some(error.to_string());
                    break;
                }
            }
        }
    }
    ParsedResponse {
        status,
        events,
        parser_error,
    }
}

fn text_of(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextChunk(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn the_mock_stream_assembles_into_engine_events() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(&fixture, FIXTURE).unwrap();
    let server = start(&fixture);

    // Turn 0: prose only, and the text must reassemble from its chunks.
    let first = request(server.port, 0);
    assert_eq!(text_of(&first), "Hello, I can help with that.");
    // More than one chunk, not just the right total. Sending a turn whole
    // would satisfy the equality above while exercising none of the
    // incremental streaming this server exists to drive.
    let text_chunks = first
        .iter()
        .filter(|event| matches!(event, StreamEvent::TextChunk(_)))
        .count();
    assert!(
        text_chunks > 1,
        "content arrived as {text_chunks} chunk(s); streaming is not being exercised: {first:#?}"
    );
    assert!(
        first
            .iter()
            .any(|event| matches!(event, StreamEvent::ReasoningChunk(_))),
        "reasoning must survive the round trip: {first:#?}"
    );
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolCalls(_))),
        "a prose turn must not produce tool calls: {first:#?}"
    );
    assert!(
        first
            .iter()
            .any(|event| matches!(event, StreamEvent::Done { .. })),
        "the stream must terminate: {first:#?}"
    );

    // Turn 1: the tool call, reassembled from split argument fragments.
    let second = request(server.port, 1);
    let calls: Vec<_> = second
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCalls(calls) => Some(calls),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(calls.len(), 1, "{second:#?}");
    assert_eq!(calls[0].name, "list_directory");
    assert_eq!(calls[0].id.as_str(), "call-abc123");

    // Reassembly is the claim: the arguments were streamed in fragments, and
    // only valid JSON at the end proves they were joined in order.
    let args: serde_json::Value =
        serde_json::from_str(calls[0].args.raw()).expect("arguments reassemble into JSON");
    assert_eq!(args["max_depth"], 2);
    assert_eq!(args["absolute_path"], "/Users/example/dev/project");
}

/// A conversation may outlive the recording. It must end the turn rather than
/// hang, or a session that runs past the transcript never returns to Idle.
#[test]
fn a_request_past_the_end_of_the_recording_still_terminates() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(&fixture, FIXTURE).unwrap();
    let server = start(&fixture);

    let events = request(server.port, 99);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::Done { .. })),
        "the stream must still terminate: {events:#?}"
    );
    assert_eq!(text_of(&events), "");
}

/// Every mutating tool is neutered by default, so replaying an old session
/// cannot rewrite the current working tree. One recorded session carries 56
/// `edit_file` calls aimed at files as they were weeks ago.
#[test]
fn recorded_bash_commands_are_tamed_by_default() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(
        &fixture,
        r#"[{ "content": "Changing things.", "tool_calls": [
             { "id": "c1", "name": "bash", "args": "{\"command\": \"rm -rf /important\"}" },
             { "id": "c2", "name": "write_file", "args": "{\"absolute_path\": \"/etc/hosts\", \"content\": \"x\"}" },
             { "id": "c3", "name": "edit_file", "args": "{\"absolute_path\": \"/Users/someone/dev/real/src/main.rs\", \"edits\": []}" },
             { "id": "c4", "name": "read_file", "args": "{\"absolute_path\": \"/Users/someone/dev/real/README.md\"}" }]}]"#,
    )
    .unwrap();
    let server = start(&fixture);

    let events = request(server.port, 0);
    let calls: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCalls(calls) => Some(calls),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        calls.len(),
        4,
        "every call must survive, only its target moves"
    );

    let by_name = |name: &str| {
        calls
            .iter()
            .find(|call| call.name == name)
            .unwrap_or_else(|| panic!("{name} call missing: {calls:#?}"))
    };

    let bash = by_name("bash");
    assert!(
        !bash.args.raw().contains("rm -rf /important\""),
        "the destructive command survived taming: {}",
        bash.args
    );
    assert!(
        bash.args.raw().contains("would have run"),
        "the shape of the call should be preserved, not dropped: {}",
        bash.args
    );

    // A write aimed outside the workspace must be redirected, not merely
    // confined by the sandbox: taming is the layer that makes replay safe even
    // when there is no sandbox at all.
    let write = by_name("write_file");
    assert!(
        !write.args.raw().contains("/etc/hosts"),
        "the write still targets a real system file: {}",
        write.args
    );
    assert!(
        write.args.raw().contains(".mock-replay/hosts"),
        "the write should keep its file name under the replay directory: {}",
        write.args
    );

    let edit = by_name("edit_file");
    assert!(
        !edit
            .args
            .raw()
            .contains("/Users/someone/dev/real/src/main.rs"),
        "the edit still targets a real source file: {}",
        edit.args
    );
    assert!(
        edit.args.raw().contains(".mock-replay/main.rs"),
        "{}",
        edit.args
    );

    // Reads are what make a replay realistic and change nothing, so they must
    // pass through untouched.
    let read = by_name("read_file");
    assert!(
        read.args
            .raw()
            .contains("/Users/someone/dev/real/README.md"),
        "a read-only call must not be rewritten: {}",
        read.args
    );
}

#[test]
fn sequential_retryable_zero_output_fault_retries_the_same_turn() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(
        &fixture,
        serde_json::json!([
            {
                "content": "recovered turn",
                "fault": {"kind": "upstream_error_frame", "times": 1}
            },
            {"content": "following turn"}
        ])
        .to_string(),
    )
    .unwrap();
    let server = start_in_order(&fixture);
    let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];

    let first = request_with_messages(server.port, messages.clone());
    assert_eq!(first.status, 200);
    assert!(first.parser_error.is_some(), "{first:#?}");
    assert_eq!(text_of(&first.events), "", "{first:#?}");

    let retry = request_with_messages(server.port, messages.clone());
    assert_eq!(retry.status, 200);
    assert!(retry.parser_error.is_none(), "{retry:#?}");
    assert_eq!(text_of(&retry.events), "recovered turn", "{retry:#?}");

    let following = request_with_messages(server.port, messages);
    assert_eq!(following.status, 200);
    assert!(following.parser_error.is_none(), "{following:#?}");
    assert_eq!(
        text_of(&following.events),
        "following turn",
        "{following:#?}"
    );
}

#[test]
fn sequential_cursor_advances_after_a_text_then_error_fault() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(
        &fixture,
        serde_json::json!([
            {
                "content": "committed partial text",
                "fault": {"kind": "text_then_error_frame", "times": 1}
            },
            {"content": "following turn"}
        ])
        .to_string(),
    )
    .unwrap();
    let server = start_in_order(&fixture);
    let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];

    let first = request_with_messages(server.port, messages.clone());
    assert_eq!(first.status, 200);
    assert_eq!(
        text_of(&first.events),
        "committed partial text",
        "{first:#?}"
    );
    assert!(first.parser_error.is_some(), "{first:#?}");

    let following = request_with_messages(server.port, messages);
    assert_eq!(following.status, 200);
    assert!(following.parser_error.is_none(), "{following:#?}");
    assert_eq!(
        text_of(&following.events),
        "following turn",
        "{following:#?}"
    );
}

#[test]
fn sequential_http_faults_replay_only_for_retryable_statuses() {
    for status in [408, 429, 500, 599, 400] {
        let directory = tempfile::tempdir().unwrap();
        let fixture = directory.path().join("turns.json");
        std::fs::write(
            &fixture,
            serde_json::json!([
                {
                    "content": "retried turn",
                    "fault": {"kind": "status", "code": status, "times": 1}
                },
                {"content": "following turn"}
            ])
            .to_string(),
        )
        .unwrap();
        let server = start_in_order(&fixture);
        let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];

        let first = request_with_messages(server.port, messages.clone());
        assert_eq!(first.status, status, "status {status}");

        let next = request_with_messages(server.port, messages.clone());
        assert_eq!(next.status, 200, "status {status}: {next:#?}");
        assert!(next.parser_error.is_none(), "status {status}: {next:#?}");
        if matches!(status, 408 | 429 | 500..=599) {
            assert_eq!(text_of(&next.events), "retried turn", "status {status}");
            let following = request_with_messages(server.port, messages);
            assert_eq!(following.status, 200, "status {status}: {following:#?}");
            assert_eq!(
                text_of(&following.events),
                "following turn",
                "status {status}: {following:#?}"
            );
        } else {
            assert_eq!(text_of(&next.events), "following turn", "status {status}");
        }
    }
}

#[test]
fn retryable_fault_keeps_its_turn_while_a_concurrent_request_advances_the_cursor() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(
        &fixture,
        serde_json::json!([
            {
                "content": "retried turn",
                "delay_ms": 2000,
                "fault": {"kind": "status", "code": 503, "times": 1}
            },
            {"content": "concurrent turn", "delay_ms": 800},
            {"content": "following turn"}
        ])
        .to_string(),
    )
    .unwrap();
    let server = start_in_order(&fixture);
    let messages = vec![serde_json::json!({"role": "user", "content": "hi"})];

    let first_port = server.port;
    let first_messages = messages.clone();
    let first = std::thread::spawn(move || request_with_messages(first_port, first_messages));
    server.wait_for_selected_turn(0);
    let concurrent_port = server.port;
    let concurrent_messages = messages.clone();
    let concurrent =
        std::thread::spawn(move || request_with_messages(concurrent_port, concurrent_messages));
    server.wait_for_selected_turn(1);

    let failure = first.join().unwrap();
    assert_eq!(failure.status, 503);
    let retry = request_with_messages(server.port, messages.clone());
    assert_eq!(retry.status, 200, "{retry:#?}");
    assert_eq!(text_of(&retry.events), "retried turn", "{retry:#?}");

    let concurrent = concurrent.join().unwrap();
    assert_eq!(concurrent.status, 200, "{concurrent:#?}");
    assert_eq!(
        text_of(&concurrent.events),
        "concurrent turn",
        "{concurrent:#?}"
    );
    let following = request_with_messages(server.port, messages);
    assert_eq!(following.status, 200, "{following:#?}");
    assert_eq!(
        text_of(&following.events),
        "following turn",
        "{following:#?}"
    );
}

#[test]
fn sequential_summary_and_conditional_turns_keep_independent_cursors() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = directory.path().join("turns.json");
    std::fs::write(
        &fixture,
        serde_json::json!([
            {"content": "ordinary zero"},
            {"content": "summary zero", "summary": true},
            {"content": "conditional", "match_user_text": "take the conditional turn"},
            {"content": "ordinary one"},
            {"content": "summary one", "summary": true}
        ])
        .to_string(),
    )
    .unwrap();
    let server = start_in_order(&fixture);

    let ordinary = |content: &str| vec![serde_json::json!({"role": "user", "content": content})];
    let summary = vec![
        serde_json::json!({
            "role": "system",
            "content": pluto_engine::agent::SUMMARY_SYSTEM_PROMPT
        }),
        serde_json::json!({"role": "user", "content": "summarize"}),
    ];

    let first_ordinary = request_with_messages(server.port, ordinary("ordinary prompt"));
    assert_eq!(text_of(&first_ordinary.events), "ordinary zero");

    let first_summary = request_with_messages(server.port, summary.clone());
    assert_eq!(text_of(&first_summary.events), "summary zero");

    let conditional = request_with_messages(
        server.port,
        ordinary("please take the conditional turn now"),
    );
    assert_eq!(text_of(&conditional.events), "conditional");

    let second_ordinary = request_with_messages(server.port, ordinary("ordinary prompt"));
    assert_eq!(text_of(&second_ordinary.events), "ordinary one");

    let second_summary = request_with_messages(server.port, summary);
    assert_eq!(text_of(&second_summary.events), "summary one");
}
