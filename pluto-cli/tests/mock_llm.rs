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

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, Command};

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
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(fixture: &std::path::Path) -> Server {
    // `--port 0` and read back the port the OS assigned. Choosing one here and
    // passing it in races with every other process on the machine.
    let mut child = Command::new(env!("CARGO_BIN_EXE_mock-llm"))
        .args(["--port", "0", "--fixture"])
        .arg(fixture)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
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
            panic!("mock-llm did not announce a port; said {announcement:?}")
        });
    Server { child, port }
}

/// Ask for the reply that follows `assistant_turns` assistant messages.
fn request(port: u16, assistant_turns: usize) -> Vec<StreamEvent> {
    let mut messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
    for index in 0..assistant_turns {
        messages
            .push(serde_json::json!({"role": "assistant", "content": format!("reply {index}")}));
        messages.push(serde_json::json!({"role": "user", "content": "continue"}));
    }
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

    let reader = BufReader::new(stream);
    let mut parser = OpenAiParser::new();
    let mut events = Vec::new();
    let mut in_body = false;
    for line in reader.lines().map_while(Result::ok) {
        if !in_body {
            if line.trim().is_empty() {
                in_body = true;
            }
            continue;
        }
        if let Some(data) = line.strip_prefix("data: ") {
            events.extend(
                parser
                    .parse_event(SseEvent {
                        event: "message".to_string(),
                        data: data.to_string(),
                        id: String::new(),
                        retry: None,
                    })
                    .expect("the engine parses the mock's chunks"),
            );
        }
    }
    events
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
