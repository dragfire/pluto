//! End-to-end headless coverage for background shell commands (`bash` with
//! `run_in_background: true`, `bash_output`, and shutdown cleanup).
//!
//! Uses the real `pluto run` binary against scripted OpenAI SSE endpoints so
//! HTTP, SSE assembly, tool dispatch, background supervision, and process
//! group cleanup all run for real.

#![cfg(unix)]

#[path = "support/mock_llm.rs"]
mod mock_llm;

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mock_llm::{Headless, MockLlm, Turn};
use serde_json::{Value, json};

enum LlmReply {
    Text(String),
    Tool {
        id: &'static str,
        name: &'static str,
        args: Value,
    },
}

/// Minimal blocking HTTP/SSE server whose reply is a pure function of the
/// request JSON, so a test can extract a runtime-generated `task_id` from a
/// tool-result message and feed it into the next tool call.
struct DynamicLlmServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl DynamicLlmServer {
    fn start(respond: impl Fn(&Value) -> LlmReply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock LLM listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("listener local addr");
        let base_url = format!("http://{addr}/v1/chat/completions");
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let respond = Arc::new(respond);

        let handle = std::thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_connection(stream, &server_requests, respond.as_ref());
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for DynamicLlmServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_connection(
    mut stream: TcpStream,
    requests: &Arc<Mutex<Vec<Value>>>,
    respond: &dyn Fn(&Value) -> LlmReply,
) -> io::Result<()> {
    // Accepted sockets can inherit O_NONBLOCK on BSD/macOS.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
        if head.len() > 64 * 1024 {
            return Ok(());
        }
    }
    let head_text = String::from_utf8_lossy(&head);
    let content_len = head_text
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_len];
    stream.read_exact(&mut body)?;

    let body_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let reply = respond(&body_json);
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(body_json);

    let payload = render_sse(&reply);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
         Cache-Control: no-cache\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn sse_chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let chunk = json!({
        "id": "chatcmpl-bg-test",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock/replay",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    });
    format!("data: {chunk}\n\n")
}

fn render_sse(reply: &LlmReply) -> String {
    let mut out = String::new();
    match reply {
        LlmReply::Text(text) => {
            let chars: Vec<char> = text.chars().collect();
            for piece in chars.chunks(24) {
                let text: String = piece.iter().collect();
                out.push_str(&sse_chunk(json!({"content": text}), None));
            }
            out.push_str(&sse_chunk(json!({}), Some("stop")));
        }
        LlmReply::Tool { id, name, args } => {
            out.push_str(&sse_chunk(
                json!({"tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": ""},
                }]}),
                None,
            ));
            let encoded = args.to_string();
            let chars: Vec<char> = encoded.chars().collect();
            for piece in chars.chunks(16) {
                let piece: String = piece.iter().collect();
                out.push_str(&sse_chunk(
                    json!({"tool_calls": [{
                        "index": 0,
                        "function": {"arguments": piece},
                    }]}),
                    None,
                ));
            }
            out.push_str(&sse_chunk(json!({}), Some("tool_calls")));
        }
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn is_bg_task_id(value: &str) -> bool {
    value.strip_prefix("bg_").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Spawning with `run_in_background: true` returns `task_id` immediately and
/// `bash_output` reads the completed job's stdout back into the conversation.
#[test]
fn headless_background_bash_output_roundtrip() {
    let server = DynamicLlmServer::start(|body| {
        let messages = body["messages"].as_array();
        let last_tool = messages.and_then(|msgs| msgs.iter().rev().find(|m| m["role"] == "tool"));

        let Some(tool_message) = last_tool else {
            return LlmReply::Tool {
                id: "call-bg-spawn",
                name: "bash",
                args: json!({
                    "command": "sleep 0.2; printf bg-marker-42",
                    "run_in_background": true,
                    "execution": "host",
                }),
            };
        };

        let content = tool_message["content"].as_str().unwrap_or("");
        let parsed: Value = serde_json::from_str(content).unwrap_or(Value::Null);
        if let Some(stdout) = parsed.get("stdout").and_then(Value::as_str) {
            return LlmReply::Text(format!("FINAL:{stdout}"));
        }
        if let Some(task_id) = parsed
            .get("task_id")
            .and_then(Value::as_str)
            .filter(|id| is_bg_task_id(id))
        {
            return LlmReply::Tool {
                id: "call-bg-output",
                name: "bash_output",
                args: json!({
                    "task_id": task_id,
                    "max_bytes": 4096,
                    "wait_secs": 10,
                }),
            };
        }
        LlmReply::Text(format!("UNEXPECTED_TOOL_RESULT:{content}"))
    });

    let run = Headless::from_base_url(&server.base_url)
        .arg("--yolo")
        .run("run a background command and report its output");

    assert_eq!(run.exit_code, 0, "{}", run.summary());
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );

    let spawn_result = run
        .tool_result("bash")
        .unwrap_or_else(|| panic!("bash never produced a result:\n{}", run.summary()));
    assert_eq!(spawn_result.status, "ok", "{}", run.summary());
    let spawn_json: Value = serde_json::from_str(spawn_result.output)
        .unwrap_or_else(|e| panic!("bash spawn result not JSON ({e}): {}", spawn_result.output));
    assert_eq!(spawn_json["status"], "running", "{}", run.summary());
    assert_eq!(spawn_json["mode"], "background", "{}", run.summary());
    let task_id = spawn_json["task_id"].as_str().expect("task_id string");
    assert!(is_bg_task_id(task_id), "unexpected task_id: {task_id}");

    let output_result = run
        .tool_result("bash_output")
        .unwrap_or_else(|| panic!("bash_output never ran:\n{}", run.summary()));
    assert_eq!(output_result.status, "ok", "{}", run.summary());
    let output_json: Value = serde_json::from_str(output_result.output).unwrap_or_else(|e| {
        panic!(
            "bash_output result not JSON ({e}): {}",
            output_result.output
        )
    });
    assert_eq!(output_json["task_id"], task_id, "{}", run.summary());
    // Tail-mode wait_secs wakes on post-baseline output or exit (both allowed here).
    assert_eq!(output_json["wait_timed_out"], false, "{}", run.summary());
    assert!(
        matches!(output_json["status"].as_str(), Some("running" | "exited")),
        "{}",
        run.summary()
    );
    assert!(
        output_json["stdout"]
            .as_str()
            .is_some_and(|s| s.contains("bg-marker-42")),
        "background stdout missing marker:\n{}",
        run.summary()
    );

    assert!(
        run.assistant_text().contains("FINAL:bg-marker-42"),
        "final answer did not include the marker read via bash_output:\n{}",
        run.summary()
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "expected exactly three model requests");
}

fn pid_signalable(pid: i32) -> bool {
    // SAFETY: signal 0 probes existence/permission without delivering a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn kill_group_hard(pgid: i32) {
    // SAFETY: negative pid targets only the process group created for the job.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
        libc::kill(pgid, libc::SIGKILL);
    }
}

/// A still-running background job survives the model turn ending, and `pluto
/// run` exit tears down the job's shell and process group rather than leaving
/// an orphaned loop behind.
#[test]
fn headless_exit_kills_running_background_process_tree() {
    let mock = MockLlm::serving(&[
        Turn::text("Starting background loop.").calling(
            "bash",
            "call-bg-loop",
            json!({
                "command": "echo $$ > bg.pid; while true; do sleep 0.2; done",
                "run_in_background": true,
                "execution": "host",
            }),
        ),
        Turn::text("started"),
    ]);

    let headless = Headless::new(&mock).arg("--yolo");
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        let run = headless.run("start the loop in background and return right away");
        let _ = tx.send(run);
    });

    let run = rx
        .recv_timeout(Duration::from_secs(25))
        .expect("pluto run hung on exit while a background loop was still running");
    let elapsed = started.elapsed();
    assert_eq!(run.exit_code, 0, "{}", run.summary());
    assert_eq!(
        run.terminal_status(),
        Some("completed"),
        "{}",
        run.summary()
    );
    assert!(
        run.assistant_text().contains("started"),
        "second model turn did not complete:\n{}",
        run.summary()
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "pluto run took {elapsed:?} to exit, expected under 20s:\n{}",
        run.summary()
    );

    let spawn_result = run
        .tool_result("bash")
        .unwrap_or_else(|| panic!("bash never produced a result:\n{}", run.summary()));
    assert_eq!(spawn_result.status, "ok", "{}", run.summary());
    let spawn_json: Value =
        serde_json::from_str(spawn_result.output).expect("background spawn JSON result");
    assert_eq!(spawn_json["status"], "running", "{}", run.summary());
    assert!(is_bg_task_id(spawn_json["task_id"].as_str().unwrap_or("")));

    let pid_path = run.workspace().join("bg.pid");
    let pid_deadline = Instant::now() + Duration::from_secs(2);
    let pid_text = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_path)
            && !text.trim().is_empty()
        {
            break text;
        }
        assert!(
            Instant::now() < pid_deadline,
            "bg.pid was never written in {:?}",
            run.workspace()
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let pid: i32 = pid_text
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("invalid pid {pid_text:?} in bg.pid: {e}"));
    assert!(pid > 1, "unexpected shell pid {pid}");

    // Process-group leader was launched with process_group(0), so pgid == pid.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && pid_signalable(pid) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let pid_still_alive = pid_signalable(pid);
    let group_alive = pid_signalable(-pid);
    if pid_still_alive || group_alive {
        kill_group_hard(pid);
    }
    assert!(
        !pid_still_alive,
        "background shell PID {pid} survived pluto run exit"
    );
    assert!(
        !group_alive,
        "background process group {pid} still exists after pluto run exit"
    );
}
