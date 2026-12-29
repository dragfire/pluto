//! A local OpenAI-compatible server that replays real recorded turns.
//!
//! Exists so Pluto can be exercised end to end without paying a provider. It
//! is deliberately a *server* rather than an in-process fake: pointing
//! `base_url` at it drives the real HTTP client, the real SSE parser, and the
//! real tool-call assembler, which is where the interesting failures live.
//! `crate::mock` replaces the driver instead and therefore tests none of that.
//!
//! Responses come from `~/.pluto/pluto.db` through the engine's public
//! `History` API rather than from hand-written fixtures, so the tool calls,
//! argument shapes, and prose are ones a real model actually produced.
//!
//! ```text
//! cargo run -p pluto-cli --bin mock-llm
//! # then, in ~/.pluto/config.toml:
//! #   [providers.mock]
//! #   base_url = "http://127.0.0.1:8080/v1"
//! #   model = "mock/replay"
//! ```
//!
//! Default turn selection is stateless: an OpenAI request carries the whole
//! conversation, so the number of assistant messages in it *is* the index of
//! the reply being asked for. Sequential and conditional fixtures use small
//! in-memory cursors so tests can exercise compaction and concurrent children.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

use anyhow::{Context, Result};
use pluto_engine::history::{History, HistoryEntry, Message, Role};
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::openai_types::{
    ChunkChoice, ChunkDelta, ChunkFunction, ChunkToolCall, ChunkUsage, StreamChunk,
};
use serde::Deserialize;

/// One recorded assistant turn, ready to stream.
///
/// `Deserialize` so a fixture file can supply turns directly. The database is
/// the interesting source — its data is real — but requiring one would make the
/// server untestable and unusable on a fresh machine.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Turn {
    content: String,
    #[serde(default = "default_text_chunk_chars")]
    text_chunk_chars: usize,
    reasoning: Option<String>,
    tool_calls: Vec<RecordedCall>,
    /// Serve this turn to context-summarization requests rather than to the
    /// conversation. Summary turns have their own queue, so a test need not
    /// predict how many requests precede a compaction.
    summary: bool,
    /// Override the `finish_reason`. `Some("length")` is the only way to
    /// produce the truncated response a summary validity gate must reject;
    /// `StopReason::MaxTokens` is a terminal result, not an error, so it cannot
    /// be provoked any other way.
    finish: Option<String>,
    /// Optional per-turn usage. `None` keeps the harness default unless
    /// `omit_usage` is set, which lets budget tests exercise providers that do
    /// not report usage.
    usage: Option<ScriptedUsage>,
    omit_usage: bool,
    /// Hold a response before its first event to exercise the silence
    /// watchdog and interactive cancellation.
    delay_ms: u64,
    /// Wait for Pluto to close the request socket before responding. Useful
    /// for proving cancellation reaches the provider stream.
    wait_for_disconnect_ms: u64,
    /// Hold this response until the fixture file exists, while still observing
    /// whether Pluto closes the request first.
    file_release_gate: Option<FileReleaseGate>,
    /// Return an HTTP error instead of an SSE stream.
    http_status: Option<u16>,
    /// Close after text chunks without a finish reason or `[DONE]`.
    eof: bool,
    /// Conditional fixture response keyed by a user-message substring.
    match_user_text: Option<String>,
    /// How the first `times` requests for this turn fail before it is served.
    fault: Option<FaultSpec>,
    /// Consume the matching conditional turn once per conversation stream.
    /// False preserves the original repeat-persistent matcher behavior.
    match_user_text_once: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct FileReleaseGate {
    path: String,
    timeout_ms: u64,
}

const DEFAULT_TEXT_CHUNK_CHARS: usize = 24;

fn default_text_chunk_chars() -> usize {
    DEFAULT_TEXT_CHUNK_CHARS
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ScriptedUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
}

/// A provider failure to inject, so a test can tell a retry from a duplicate.
#[derive(Debug, Clone, Deserialize)]
struct FaultSpec {
    #[serde(flatten)]
    fault: Fault,
    #[serde(default = "one")]
    times: usize,
}

fn one() -> usize {
    1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Fault {
    /// A 200 event stream whose only frame is an upstream error — the shape
    /// OpenRouter uses when a routed provider fails after the response began.
    UpstreamErrorFrame,
    /// The turn's text, then an upstream error frame in place of the finish.
    TextThenErrorFrame,
    /// A plain HTTP failure with a JSON error body.
    Status { code: u16 },
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RecordedCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
struct SelectionState {
    next_turn: usize,
    next_summary: usize,
    conditional_cursors: HashMap<(String, String), usize>,
    requested: HashMap<(bool, usize), usize>,
    retry_turns: HashMap<(bool, String), VecDeque<usize>>,
}

#[derive(Default)]
struct ServerState {
    selection: std::sync::Mutex<SelectionState>,
    request_log: std::sync::Mutex<()>,
}

struct Options {
    port: u16,
    database: std::path::PathBuf,
    session: Option<String>,
    /// A JSON array of turns, used instead of the database.
    fixture: Option<std::path::PathBuf>,
    /// Replace recorded `bash` commands with a harmless one.
    ///
    /// On by default. A replayed session will happily re-run whatever the
    /// original model asked for, and "replay my last session" should not mean
    /// "re-run its side effects against my working tree".
    tame: bool,
    /// Serve turns in arrival order instead of indexing by the number of
    /// assistant messages in the request.
    ///
    /// Required to exercise context compaction at all: a checkpoint *replaces*
    /// assistant messages with one summary, so the stateless index goes
    /// backwards after a compaction and the server replays turns the session
    /// already had. The stateless default stays for database replay, where it
    /// survives restarts and concurrent sessions; a fixture server belongs to
    /// one test process and has neither.
    sequential: bool,
    /// Optional JSONL capture of request bodies as Pluto sent them.
    request_log: Option<std::path::PathBuf>,
}

fn usage() -> ! {
    eprintln!(
        "mock-llm — replay recorded Pluto turns as an OpenAI-compatible stream\n\n\
         Options:\n\
         \x20 --port <n>        listen port (default 8080; 0 lets the OS choose)\n\
         \x20 --db <path>       history database (default ~/.pluto/pluto.db)\n\
         \x20 --session <id>    session to replay (default: the one with the most tool calls)\n\
         \x20 --fixture <path>  read turns from a JSON array instead of the database\n\
         \x20 --untamed         replay bash commands verbatim instead of neutering them\n\
         \x20 --sequential      serve turns in arrival order (required for compaction tests)\n\
         \x20 --request-log <path> append every chat request body as JSONL\n\
         \x20 --list            list candidate sessions and exit\n"
    );
    std::process::exit(2);
}

fn parse_options() -> Result<(Options, bool)> {
    let mut options = Options {
        port: 8080,
        database: home().join(".pluto/pluto.db"),
        session: None,
        fixture: None,
        tame: true,
        sequential: false,
        request_log: None,
    };
    let mut list = false;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--untamed" => {
                options.tame = false;
                index += 1;
            }
            "--sequential" => {
                options.sequential = true;
                index += 1;
            }
            "--list" => {
                list = true;
                index += 1;
            }
            "--help" | "-h" => usage(),
            flag => {
                let value = args.get(index + 1).unwrap_or_else(|| usage());
                match flag {
                    "--port" => options.port = value.parse().context("--port must be a number")?,
                    "--db" => options.database = value.into(),
                    "--session" => options.session = Some(value.clone()),
                    "--fixture" => options.fixture = Some(value.into()),
                    "--request-log" => options.request_log = Some(value.into()),
                    _ => usage(),
                }
                index += 2;
            }
        }
    }
    Ok((options, list))
}

fn home() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Where tamed file mutations are redirected.
///
/// Inside the workspace so the path still resolves under Pluto's confinement,
/// and obviously named so anything that appears there is recognisable as replay
/// debris rather than real work.
const TAMED_DIRECTORY: &str = ".mock-replay";

/// Neuter a recorded call's side effects unless `--untamed`.
///
/// A transcript is full of commands and edits aimed at the tree as it was weeks
/// ago. Replaying them verbatim would rewrite present-day files against
/// long-stale expectations — 56 `edit_file` calls in one recorded session is not
/// a hypothetical.
///
/// The call's *shape* is preserved rather than dropped: the tool still runs, the
/// approval prompt still appears, the sandbox still confines it, and a result
/// still comes back. Only the target moves. Read-only tools pass through
/// untouched, since replaying a read is exactly what makes the transcript
/// realistic.
fn tame_call(mut call: RecordedCall) -> RecordedCall {
    match call.name.as_str() {
        "bash" => {
            let original = string_field(&call.args, "command").unwrap_or_else(|| "?".to_string());
            call.args = serde_json::json!({
                "command": format!(
                    "echo 'mock-llm would have run: {}'",
                    original.replace('\'', "'\\''")
                )
            })
            .to_string();
        }
        // Both mutate a path named the same way, so both are redirected the
        // same way. `edit_file` will usually then fail to match its `old_text`,
        // which is itself worth exercising: it is the path a stale edit takes.
        "write_file" | "edit_file" => {
            if let Some(redirected) = redirect_path(&call.args) {
                call.args = redirected;
            }
        }
        // `read_file`, `list_directory`, `search_files` and anything else
        // observe rather than change. Enumerated in the comment rather than
        // matched, because a new mutating tool must be added above deliberately.
        _ => {}
    }
    call
}

fn string_field(args: &str, key: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()?
        .get(key)?
        .as_str()
        .map(str::to_owned)
}

/// Move a call's `absolute_path` under [`TAMED_DIRECTORY`], keeping its file
/// name so the transcript still reads sensibly.
fn redirect_path(args: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(args).ok()?;
    let original = value.get("absolute_path")?.as_str()?.to_owned();
    let name = std::path::Path::new(&original)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "replayed".to_string());
    value["absolute_path"] = serde_json::Value::String(format!("{TAMED_DIRECTORY}/{name}"));
    Some(value.to_string())
}

fn load_turns(options: &Options) -> Result<(String, Vec<Turn>)> {
    if let Some(path) = &options.fixture {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut turns: Vec<Turn> =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if options.tame {
            for turn in &mut turns {
                turn.tool_calls = turn.tool_calls.drain(..).map(tame_call).collect();
            }
        }
        anyhow::ensure!(!turns.is_empty(), "the fixture has no turns");
        return Ok((format!("fixture {}", path.display()), turns));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let history = History::connect(&options.database)
            .await
            .with_context(|| format!("opening {}", options.database.display()))?;
        let sessions = history.list_sessions().await?;
        anyhow::ensure!(!sessions.is_empty(), "no recorded sessions to replay");

        let mut best: Option<(String, Vec<Turn>)> = None;
        for summary in &sessions {
            if let Some(wanted) = &options.session
                && &summary.id != wanted
            {
                continue;
            }
            let turns = assistant_turns(&history.load_entries(&summary.id).await?, options);
            if turns.is_empty() {
                continue;
            }
            // Prefer the session that exercises the most tool-call machinery;
            // a transcript of pure prose replays without ever reaching the
            // approval, sandbox, or tool paths that are worth testing.
            let interest = turns
                .iter()
                .filter(|turn| !turn.tool_calls.is_empty())
                .count();
            let better = best
                .as_ref()
                .map(|(_, existing)| {
                    interest
                        > existing
                            .iter()
                            .filter(|turn| !turn.tool_calls.is_empty())
                            .count()
                })
                .unwrap_or(true);
            if better {
                best = Some((summary.id.clone(), turns));
            }
        }
        best.context("no session had any assistant turns to replay")
    })
}

fn assistant_turns(entries: &[HistoryEntry], options: &Options) -> Vec<Turn> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            HistoryEntry::Message(message) if message.role == Role::Assistant => Some(message),
            _ => None,
        })
        .map(|message: &Message| Turn {
            content: message.content.clone(),
            reasoning: message.reasoning.clone(),
            tool_calls: message
                .tool_calls
                .iter()
                .map(|call| {
                    let recorded = RecordedCall {
                        id: call.id.as_str().to_string(),
                        name: call.name.clone(),
                        args: call.args.raw().to_string(),
                    };
                    if options.tame {
                        tame_call(recorded)
                    } else {
                        recorded
                    }
                })
                .collect(),
            // A recorded session has no summarization turns: compaction
            // requests are scripted, not replayed.
            summary: false,
            finish: None,
            text_chunk_chars: DEFAULT_TEXT_CHUNK_CHARS,
            ..Turn::default()
        })
        .collect()
}

fn main() -> Result<()> {
    let (options, list) = parse_options()?;
    let (session, turns) = load_turns(&options)?;

    if list {
        println!(
            "replaying session {session} — {} assistant turns",
            turns.len()
        );
        for (index, turn) in turns.iter().enumerate() {
            let calls = turn
                .tool_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "  {index:>3}. {:<48} tools: [{calls}]",
                turn.content
                    .split_whitespace()
                    .take(7)
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        return Ok(());
    }

    let listener = TcpListener::bind(("127.0.0.1", options.port))
        .with_context(|| format!("binding 127.0.0.1:{}", options.port))?;
    // Machine-readable, on stdout, before anything else: `--port 0` lets the OS
    // pick, and a caller cannot know the port any other way. Choosing a free
    // port in the *caller* and passing it in is a race — the port can be taken
    // between the probe and the bind, after which requests reach a stranger.
    let port = listener.local_addr()?.port();
    println!("listening 127.0.0.1:{port}");
    std::io::Write::flush(&mut std::io::stdout())?;
    eprintln!(
        "mock-llm listening on http://127.0.0.1:{}/v1 — replaying {} turns from {session}{}",
        port,
        turns.len(),
        if options.tame {
            " (bash tamed)"
        } else {
            " (UNTAMED)"
        }
    );

    // Summaries and conversation responses have separate queues. Requests are
    // served concurrently so a held child stream cannot block parent control.
    let turns = std::sync::Arc::new(turns);
    let state = std::sync::Arc::new(ServerState::default());
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let turns = std::sync::Arc::clone(&turns);
                let state = std::sync::Arc::clone(&state);
                let sequential = options.sequential;
                let request_log = options.request_log.clone();
                std::thread::spawn(move || {
                    if let Err(error) =
                        serve(stream, &turns, sequential, &state, request_log.as_deref())
                    {
                        eprintln!("mock-llm: {error:#}");
                    }
                });
            }
            Err(error) => eprintln!("mock-llm: accept failed: {error}"),
        }
    }
    Ok(())
}

/// Whether this request is Pluto asking for a context summary.
///
/// Matched against the engine's own constant rather than a copied string, so
/// the prompt and this check cannot drift apart.
fn is_summary_request(request: &serde_json::Value) -> bool {
    let marker = pluto_engine::agent::SUMMARY_SYSTEM_PROMPT
        .lines()
        .next()
        .unwrap_or_default();
    !marker.is_empty()
        && request["messages"]
            .as_array()
            .and_then(|messages| messages.first())
            .and_then(|message| message["content"].as_str())
            .is_some_and(|content| content.starts_with(marker))
}

fn serve(
    mut stream: TcpStream,
    turns: &[Turn],
    sequential: bool,
    state: &ServerState,
    request_log: Option<&std::path::Path>,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    if request_line.trim().is_empty() {
        return Ok(());
    }

    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some(value) = header
            .to_ascii_lowercase()
            .strip_prefix("content-length:")
            .map(str::trim)
            .and_then(|value| value.parse::<usize>().ok())
        {
            content_length = value;
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;

    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
    if path.contains("/models") {
        return respond_json(&mut stream, &models_body());
    }
    if !path.contains("/chat/completions") {
        return respond(&mut stream, "404 Not Found", "text/plain", b"unknown route");
    }

    let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    if let Some(path) = request_log {
        use std::io::Write as _;
        let _log_guard = state
            .request_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening request log {}", path.display()))?;
        serde_json::to_writer(&mut file, &request)?;
        file.write_all(b"\n")?;
        file.flush()?;
    }
    let summary_request = is_summary_request(&request);
    let retry_key = (summary_request, request["messages"].to_string());
    // A real endpoint validates the replayed history before it generates
    // anything. Without the same refusal here, a request carrying a truncated
    // argument string would be served happily and the defect that poisoned a
    // live session could not fail a test.
    if let Some(violation) = replayed_arguments_violation(&request) {
        let body = serde_json::json!({ "error": { "message": violation, "code": 400 } });
        return respond(
            &mut stream,
            "400 Bad Request",
            "application/json",
            body.to_string().as_bytes(),
        );
    }
    let mut selection = state
        .selection
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reserved_turn_index = selection
        .retry_turns
        .get_mut(&retry_key)
        .and_then(VecDeque::pop_front);
    if selection
        .retry_turns
        .get(&retry_key)
        .is_some_and(VecDeque::is_empty)
    {
        selection.retry_turns.remove(&retry_key);
    }
    let messages = request["messages"].as_array();
    let matching_user_text = messages.and_then(|messages| {
        messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
    });
    let stream_key = messages
        .and_then(|messages| {
            messages
                .iter()
                .find(|message| message["role"] == "user")
                .map(|message| match message["content"].as_str() {
                    Some(content) => content.to_owned(),
                    None => message["content"].to_string(),
                })
        })
        .unwrap_or_default();
    let conditional_turn = if reserved_turn_index.is_none() && !summary_request {
        turns.iter().enumerate().find(|(index, turn)| {
            let Some((needle, user)) = turn.match_user_text.as_deref().zip(matching_user_text)
            else {
                return false;
            };
            if !user.contains(needle) {
                return false;
            }
            !turn.match_user_text_once
                || selection
                    .conditional_cursors
                    .get(&(stream_key.clone(), needle.to_owned()))
                    .is_none_or(|cursor| *index >= *cursor)
        })
    } else {
        None
    };
    if let Some((index, turn)) = conditional_turn
        && turn.match_user_text_once
        && let Some(needle) = turn.match_user_text.as_ref()
    {
        let key = (stream_key.clone(), needle.clone());
        selection.conditional_cursors.insert(key.clone(), index + 1);
    }

    // Stateless indexing, the default: the request carries the whole
    // conversation, so the number of assistant messages already in it is the
    // index of the reply being requested. It survives restarts and concurrent
    // sessions, and it is wrong the moment a checkpoint replaces assistant
    // messages with one summary — the count drops and the server replays turns
    // the session already had. `--sequential` is for those tests.
    let (served, selected_turn) = if let Some(index) = reserved_turn_index {
        (index, turns.get(index).cloned())
    } else if let Some((index, turn)) = conditional_turn {
        (index, Some(turn.clone()))
    } else if sequential {
        let cursor = if summary_request {
            &mut selection.next_summary
        } else {
            &mut selection.next_turn
        };
        let turn = turns
            .iter()
            .enumerate()
            .filter(|(_, turn)| turn.summary == summary_request && turn.match_user_text.is_none())
            .nth(*cursor);
        *cursor += 1;
        match turn {
            Some((index, turn)) => (index, Some(turn.clone())),
            None => (*cursor - 1, None),
        }
    } else {
        let served = request["messages"]
            .as_array()
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| message["role"] == "assistant")
                    .count()
            })
            .unwrap_or(0);
        (served, turns.get(served).cloned())
    };
    drop(selection);
    let mut turn = selected_turn;
    if let Some(turn) = turn.as_mut() {
        let (last_ids, ids_by_call) = subagent_ids_from_request(&request);
        for call in &mut turn.tool_calls {
            call.args = expand_subagent_references(&call.args, &last_ids, &ids_by_call);
        }
    }
    eprintln!(
        "-> turn {served}{}{}",
        if summary_request { " [summary]" } else { "" },
        match turn.as_ref() {
            Some(turn) if !turn.tool_calls.is_empty() => format!(
                " ({} tool call(s): {})",
                turn.tool_calls.len(),
                turn.tool_calls
                    .iter()
                    .map(|call| call.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(_) => " (text)".to_string(),
            None => " (past the end — closing the turn)".to_string(),
        }
    );

    if let Some(turn) = turn.as_ref() {
        if let Some(status) = turn.http_status {
            if status_is_retryable(status) {
                let mut selection = state
                    .selection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                selection
                    .retry_turns
                    .entry(retry_key.clone())
                    .or_default()
                    .push_back(served);
            }
            return respond(
                &mut stream,
                &format!("{status} Mock Error"),
                "application/json",
                br#"{"error":{"message":"scripted mock failure"}}"#,
            );
        }
        if turn.delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(turn.delay_ms));
        }
        if turn.wait_for_disconnect_ms > 0 {
            eprintln!(
                "mock-llm: disconnect_hold_started timeout_ms={}",
                turn.wait_for_disconnect_ms
            );
            if wait_for_client_disconnect(&stream, turn.wait_for_disconnect_ms)? {
                return Ok(());
            }
            stream.set_nonblocking(false)?;
        }
        if let Some(gate) = &turn.file_release_gate {
            eprintln!(
                "mock-llm: file_gate_started path={:?} timeout_ms={}",
                gate.path, gate.timeout_ms
            );
            if wait_for_file_release_or_disconnect(&stream, gate)? {
                return Ok(());
            }
        }
    }
    let attempt = {
        let mut selection = state
            .selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let attempt = selection
            .requested
            .entry((summary_request, served))
            .or_default();
        *attempt += 1;
        *attempt
    };
    if let Some(turn) = turn.as_ref()
        && let Some(spec) = &turn.fault
        && attempt <= spec.times
    {
        if fault_is_retryable_before_output(&spec.fault, turn) {
            let mut selection = state
                .selection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            selection
                .retry_turns
                .entry(retry_key)
                .or_default()
                .push_back(served);
        }
        eprintln!(
            "   injecting {:?} (request {attempt} of {})",
            spec.fault, spec.times
        );
        return inject_fault(&mut stream, turn, &spec.fault);
    }

    stream_turn(&mut stream, turn.as_ref())
}

fn subagent_ids_from_request(
    request: &serde_json::Value,
) -> (Vec<String>, HashMap<String, String>) {
    let Some(messages) = request["messages"].as_array() else {
        return (Vec::new(), HashMap::new());
    };
    let mut ids_by_call = HashMap::new();
    let mut trailing_tool_messages = Vec::new();
    for message in messages.iter().rev() {
        if message["role"] != "tool" {
            break;
        }
        trailing_tool_messages.push(message);
    }
    trailing_tool_messages.reverse();

    let mut last_ids = Vec::new();
    let mut seen = HashSet::new();
    for message in messages.iter().filter(|message| message["role"] == "tool") {
        let Some(content) = message["content"].as_str() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
            continue;
        };
        let mut ids = Vec::new();
        collect_subagent_ids(&value, &mut ids);
        let mut seen_ids = HashSet::new();
        ids.retain(|id| seen_ids.insert(id.clone()));
        if let Some(call_id) = message["tool_call_id"].as_str()
            && let Some(id) = ids.last()
        {
            ids_by_call.insert(call_id.to_owned(), id.clone());
        }
    }
    for message in trailing_tool_messages {
        let Some(content) = message["content"].as_str() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
            continue;
        };
        let mut ids = Vec::new();
        collect_subagent_ids(&value, &mut ids);
        for id in ids {
            if seen.insert(id.clone()) {
                last_ids.push(id);
            }
        }
    }
    (last_ids, ids_by_call)
}

fn collect_subagent_ids(value: &serde_json::Value, ids: &mut Vec<String>) {
    match value {
        serde_json::Value::String(id) if is_subagent_id(id) => ids.push(id.clone()),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_subagent_ids(value, ids);
            }
        }
        serde_json::Value::Object(object) => {
            if let Some(id) = object.get("id").and_then(serde_json::Value::as_str)
                && is_subagent_id(id)
            {
                ids.push(id.to_owned());
            }
            let mut keys: Vec<_> = object.keys().filter(|key| key.as_str() != "id").collect();
            keys.sort_unstable();
            for key in keys {
                if let Some(value) = object.get(key) {
                    collect_subagent_ids(value, ids);
                }
            }
        }
        _ => {}
    }
}

fn is_subagent_id(value: &str) -> bool {
    value.strip_prefix("sa_").is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn expand_subagent_references(
    arguments: &str,
    last_ids: &[String],
    ids_by_call: &HashMap<String, String>,
) -> String {
    let mut expanded = arguments.to_owned();
    if expanded.contains("{{unknown_subagent_id}}") {
        let mut known_ids = ids_by_call.values().cloned().collect::<Vec<_>>();
        known_ids.extend_from_slice(last_ids);
        known_ids.sort_unstable();
        known_ids.dedup();
        if let Some(id) = unknown_subagent_id(&known_ids) {
            expanded = expanded.replace("{{unknown_subagent_id}}", &id);
        } else {
            eprintln!("mock-llm: unresolved fixture reference {{unknown_subagent_id}}");
        }
    }
    for (placeholder, value) in [
        ("{{last_subagent_id}}", last_ids.last().cloned()),
        (
            "{{last_subagent_ids}}",
            Some(
                last_ids
                    .iter()
                    .map(|id| serde_json::to_string(id).unwrap_or_else(|_| "null".to_owned()))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ),
    ] {
        if expanded.contains(placeholder) {
            if let Some(value) = value {
                expanded = expanded.replace(placeholder, &value);
            } else {
                eprintln!("mock-llm: unresolved fixture reference {placeholder}");
            }
        }
    }
    while let Some(start) = expanded.find("{{subagent_id:") {
        let value_start = start + "{{subagent_id:".len();
        let Some(relative_end) = expanded[value_start..].find("}}") else {
            break;
        };
        let end = value_start + relative_end;
        let call_id = &expanded[value_start..end];
        let reference = &expanded[start..end + 2];
        if let Some(id) = ids_by_call.get(call_id) {
            expanded = expanded.replacen(reference, id, 1);
        } else {
            eprintln!("mock-llm: unresolved fixture reference {reference}");
            break;
        }
    }
    expanded
}

fn unknown_subagent_id(actual_ids: &[String]) -> Option<String> {
    let base = actual_ids.last()?;
    let parsed = SubagentId::try_from(base.as_str()).ok()?;
    let encoded = parsed.as_str().strip_prefix("sa_")?;
    let value = u128::from_str_radix(encoded, 16).ok()?;
    let existing = actual_ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();

    // Increment an actual, parsed ID. Trying one more value than the number of
    // fixture IDs guarantees a canonical candidate absent from this set.
    let attempts = u128::try_from(actual_ids.len()).ok()?.saturating_add(1);
    for offset in 1..=attempts {
        let candidate = format!("sa_{:032x}", value.wrapping_add(offset));
        if SubagentId::try_from(candidate.as_str()).is_ok()
            && !existing.contains(candidate.as_str())
        {
            return Some(candidate);
        }
    }
    None
}

fn fault_is_retryable_before_output(fault: &Fault, turn: &Turn) -> bool {
    match fault {
        Fault::UpstreamErrorFrame => true,
        Fault::TextThenErrorFrame => turn.content.is_empty(),
        Fault::Status { code } => status_is_retryable(*code),
    }
}

fn status_is_retryable(code: u16) -> bool {
    matches!(code, 408 | 429 | 500..=599)
}

fn wait_for_client_disconnect(stream: &TcpStream, timeout_ms: u64) -> Result<bool> {
    stream.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut probe = [0u8; 1];
    loop {
        match stream.peek(&mut probe) {
            Ok(0) => {
                eprintln!("mock-llm: disconnect_hold_ended peer_eof");
                return Ok(true);
            }
            Ok(_) => {
                eprintln!("mock-llm: disconnect_hold_ended readable_data");
                return Ok(false);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        if std::time::Instant::now() >= deadline {
            eprintln!("mock-llm: disconnect_hold_ended timeout");
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn wait_for_file_release_or_disconnect(stream: &TcpStream, gate: &FileReleaseGate) -> Result<bool> {
    let timeout = std::time::Duration::from_millis(gate.timeout_ms);
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .context("file-release gate timeout is too large")?;
    let path = std::path::Path::new(&gate.path);
    stream.set_nonblocking(true)?;
    let mut probe = [0u8; 1];
    loop {
        match stream.peek(&mut probe) {
            Ok(0) => {
                eprintln!("mock-llm: file_gate_disconnected path={:?}", gate.path);
                return Ok(true);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        if path
            .try_exists()
            .with_context(|| format!("checking file-release gate {}", path.display()))?
        {
            eprintln!("mock-llm: file_gate_released path={:?}", gate.path);
            stream.set_nonblocking(false)?;
            return Ok(false);
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "file_release_gate_timeout path={:?} timeout_ms={}",
                gate.path,
                gate.timeout_ms
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

/// Fail a request the way a real endpoint does.
fn inject_fault(stream: &mut TcpStream, turn: &Turn, fault: &Fault) -> Result<()> {
    const UPSTREAM_ERROR: &str = r#"{"error":{"message":"Upstream error from OpenInference: Internal server error","code":500}}"#;
    match fault {
        Fault::Status { code } => {
            let body = serde_json::json!({
                "error": { "message": format!("injected HTTP {code}"), "code": code }
            });
            respond(
                stream,
                &format!("{code} Injected"),
                "application/json",
                body.to_string().as_bytes(),
            )
        }
        Fault::UpstreamErrorFrame | Fault::TextThenErrorFrame => {
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Cache-Control: no-cache\r\nConnection: close\r\n\r\n",
            )?;
            if matches!(fault, Fault::TextThenErrorFrame) {
                for piece in chunks_of(&turn.content, turn.text_chunk_chars) {
                    send(
                        stream,
                        &chunk(
                            ChunkDelta {
                                content: Some(piece),
                                ..Default::default()
                            },
                            None,
                        ),
                    )?;
                }
            }
            // No `[DONE]`: the stream is cut off by the failure.
            stream.write_all(format!("data: {UPSTREAM_ERROR}\n\n").as_bytes())?;
            stream.flush()?;
            Ok(())
        }
    }
}

/// The first replayed tool call whose `arguments` is not a stringified JSON
/// object, worded the way the provider that rejected the live session worded
/// it.
fn replayed_arguments_violation(request: &serde_json::Value) -> Option<String> {
    request["messages"]
        .as_array()?
        .iter()
        .enumerate()
        .find_map(|(message_index, message)| {
            message["tool_calls"]
                .as_array()?
                .iter()
                .enumerate()
                .find_map(|(call_index, call)| {
                    let is_object = call["function"]["arguments"]
                        .as_str()
                        .and_then(|arguments| {
                            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                                arguments,
                            )
                            .ok()
                        })
                        .is_some();
                    (!is_object).then(|| {
                        format!(
                            "invalid tool call provided in messages[{message_index}]\
                             .tool_calls[{call_index}]: tool arguments must be a \
                             stringified JSON object"
                        )
                    })
                })
        })
}

fn stream_turn(stream: &mut TcpStream, turn: Option<&Turn>) -> Result<()> {
    let headers = "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\r\n";
    stream.write_all(headers.as_bytes())?;

    // Past the end of the recording: end the turn cleanly rather than hanging,
    // so a session that outlives the transcript still reaches Idle.
    let Some(turn) = turn else {
        send(stream, &finish("stop"))?;
        send(stream, &usage_chunk(None))?;
        stream.write_all(b"data: [DONE]\n\n")?;
        return stream.flush().map_err(Into::into);
    };

    if turn.eof {
        for piece in chunks_of(&turn.content, turn.text_chunk_chars) {
            send(
                stream,
                &chunk(
                    ChunkDelta {
                        content: Some(piece),
                        ..Default::default()
                    },
                    None,
                ),
            )?;
        }
        return stream.flush().map_err(Into::into);
    }

    if let Some(reasoning) = &turn.reasoning {
        for piece in chunks_of(reasoning, turn.text_chunk_chars) {
            send(
                stream,
                &chunk(
                    ChunkDelta {
                        reasoning: Some(serde_json::Value::String(piece)),
                        ..Default::default()
                    },
                    None,
                ),
            )?;
        }
    }

    // Split rather than sent whole: a single-chunk response would never
    // exercise the incremental rendering or the streaming assembler.
    for piece in chunks_of(&turn.content, turn.text_chunk_chars) {
        send(
            stream,
            &chunk(
                ChunkDelta {
                    content: Some(piece),
                    ..Default::default()
                },
                None,
            ),
        )?;
    }

    if let Some(reason) = &turn.finish {
        // An explicit override wins over both branches below: `length` is the
        // only way to script the truncated response a summary validity gate
        // must reject, and a truncated turn has no completed tool calls.
        send(stream, &finish(reason))?;
    } else if turn.tool_calls.is_empty() {
        send(stream, &finish("stop"))?;
    } else {
        for (index, call) in turn.tool_calls.iter().enumerate() {
            let index = u32::try_from(index).context("too many tool calls in the recorded turn")?;
            // Id and name first, arguments in a second delta: that is how a
            // real endpoint splits them, and it is what the assembler is for.
            let opening = ChunkDelta {
                tool_calls: Some(vec![ChunkToolCall {
                    index,
                    id: Some(call.id.clone()),
                    call_type: None,
                    function: Some(ChunkFunction {
                        name: Some(call.name.clone()),
                        arguments: None,
                    }),
                }]),
                ..Default::default()
            };
            send(stream, &chunk(opening, None))?;

            for piece in chunks_of(&call.args, DEFAULT_TEXT_CHUNK_CHARS) {
                let argument = ChunkDelta {
                    tool_calls: Some(vec![ChunkToolCall {
                        index,
                        id: None,
                        call_type: None,
                        function: Some(ChunkFunction {
                            name: None,
                            arguments: Some(piece),
                        }),
                    }]),
                    ..Default::default()
                };
                send(stream, &chunk(argument, None))?;
            }
        }
        send(stream, &finish("tool_calls"))?;
    }

    if !turn.omit_usage {
        send(stream, &usage_chunk(turn.usage.as_ref()))?;
    }
    stream.write_all(b"data: [DONE]\n\n")?;
    stream.flush()?;
    Ok(())
}

/// Split text into stream-sized pieces on character boundaries.
///
/// Chars rather than bytes: slicing a multi-byte character in half would send
/// invalid UTF-8, and a recorded transcript is full of `—` and box drawing.
fn chunks_of(text: &str, piece_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let characters: Vec<char> = text.chars().collect();
    characters
        .chunks(piece_chars.max(1))
        .map(|piece| piece.iter().collect())
        .collect()
}

fn chunk(delta: ChunkDelta, finish_reason: Option<&str>) -> StreamChunk {
    StreamChunk {
        id: "chatcmpl-mock".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 0,
        model: "mock/replay".to_string(),
        choices: vec![ChunkChoice {
            index: 0,
            delta,
            finish_reason: finish_reason.map(str::to_string),
            native_finish_reason: None,
        }],
        usage: None,
    }
}

fn finish(reason: &str) -> StreamChunk {
    chunk(ChunkDelta::default(), Some(reason))
}

/// The trailing usage-only chunk, which carries an empty `choices` array.
fn usage_chunk(scripted: Option<&ScriptedUsage>) -> StreamChunk {
    let (prompt_tokens, completion_tokens) = scripted
        .map(|usage| (usage.prompt_tokens, usage.completion_tokens))
        .unwrap_or((1_000, 250));
    let (cached_tokens, cache_write_tokens) = if scripted.is_some() {
        (scripted.map_or(0, |usage| usage.cached_tokens), 0)
    } else {
        (800, 200)
    };
    let mut chunk = chunk(ChunkDelta::default(), None);
    chunk.choices.clear();
    chunk.usage = Some(ChunkUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
        // Reported the way OpenRouter and OpenAI both report it: nested under
        // `prompt_tokens_details`, and a *share of* `prompt_tokens` rather than
        // an addition to it. Scripted here rather than in a unit test so the
        // nesting is proven through real SSE framing and real parsing — a
        // hand-built `ChunkUsage` would prove only that the struct round-trips.
        prompt_tokens_details: Some(pluto_engine::providers::openai_types::PromptTokensDetails {
            cached_tokens: Some(cached_tokens),
            cache_write_tokens,
        }),
    });
    chunk
}

fn send(stream: &mut TcpStream, chunk: &StreamChunk) -> Result<()> {
    let payload = serde_json::to_string(chunk)?;
    stream.write_all(format!("data: {payload}\n\n").as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn models_body() -> String {
    serde_json::json!({
        "object": "list",
        "data": [{
            "id": "mock/replay",
            "object": "model",
            "context_length": 200_000,
        }],
    })
    .to_string()
}

fn respond_json(stream: &mut TcpStream, body: &str) -> Result<()> {
    respond(stream, "200 OK", "application/json", body.as_bytes())
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) -> Result<()> {
    stream.write_all(
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    )?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};

    use super::{
        DEFAULT_TEXT_CHUNK_CHARS, FileReleaseGate, chunks_of, wait_for_file_release_or_disconnect,
    };

    #[test]
    fn text_chunks_keep_unicode_scalars_and_respect_the_configured_size() {
        let text = "aé界🙂bc";
        let pieces = chunks_of(text, 3);
        assert_eq!(pieces, ["aé界", "🙂bc"]);
        assert!(pieces.iter().all(|piece| piece.chars().count() <= 3));
        assert_eq!(pieces.concat(), text);

        let default = chunks_of(
            &"x".repeat(DEFAULT_TEXT_CHUNK_CHARS + 1),
            DEFAULT_TEXT_CHUNK_CHARS,
        );
        assert_eq!(
            default
                .iter()
                .map(|piece| piece.chars().count())
                .collect::<Vec<_>>(),
            [24, 1]
        );
    }

    #[test]
    fn file_release_gate_timeout_is_reported_instead_of_releasing_the_turn() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock socket");
        let client = TcpStream::connect(listener.local_addr().expect("read socket address"))
            .expect("connect mock socket");
        let (server, _) = listener.accept().expect("accept mock socket");
        let directory = tempfile::tempdir().expect("create gate directory");
        let gate = FileReleaseGate {
            path: directory
                .path()
                .join("unreleased")
                .to_string_lossy()
                .into_owned(),
            timeout_ms: 1,
        };

        let error = wait_for_file_release_or_disconnect(&server, &gate)
            .expect_err("a missing gate file must fail after its bound");
        assert!(
            format!("{error:#}").contains("file_release_gate_timeout"),
            "timeout error omitted its gate marker: {error:#}"
        );
        drop(client);
    }
}
