//! Scripted mock engine for TUI development (`pluto --mock`).
//!
//! Replaces `AgentRunner::run_loop` on the channel boundary: it consumes
//! `AgentInput`s and emits canned `AgentEvent` sequences, so the CLI's event
//! loop, live-region rendering, cementing, spinner, and cancel path can be
//! exercised deterministically — without providers, API keys, or a real DB.
//!
//! The mock honors the same channel contract as the real engine:
//! - Events are emitted via `AgentRunner::emit` (the real `event_tx`).
//! - Prompts arrive as `AgentInput::Prompt`; cancel as `CancelRequested`.
//! - On cancel mid-script: stop emitting immediately. The real engine saves
//!   partial text and returns to `Idle` without emitting a terminal event,
//!   so the mock does the same — the UI handles the local reset.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use tokio::sync::mpsc;

use pluto_engine::agent::AgentRunner;
use pluto_engine::agent::{AgentEvent, AgentInput, ToolBatchCall, ToolStatus};

use std::sync::Arc;

use crate::ui::contract::PromptDispatch;
use crate::ui::contract::UiCommand;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockMode {
    BuiltIn,
    Fixture(PathBuf),
    Playback(PathBuf),
    /// Play every bundled fixture back-to-back as one timeline.
    /// Selected by `--mock-playback-all`.
    PlaybackAll,
}

/// Parses mock-related command-line arguments. Unrelated positional arguments
/// are ignored so this remains compatible with the existing CLI invocation.
pub fn parse_mode(args: &[String]) -> Result<Option<MockMode>> {
    let mut mode = None;
    let mut index = 0;

    while index < args.len() {
        let argument = args[index].as_str();
        let parsed = match argument {
            "--mock" => Some(MockMode::BuiltIn),
            "--mock-fixture" => {
                let path = args
                    .get(index + 1)
                    .context("--mock-fixture requires a JSONL path")?;
                index += 1;
                Some(MockMode::Fixture(PathBuf::from(path)))
            }
            "--mock-playback" => {
                let path = args
                    .get(index + 1)
                    .context("--mock-playback requires a JSONL path")?;
                index += 1;
                Some(MockMode::Playback(PathBuf::from(path)))
            }
            "--mock-playback-all" => Some(MockMode::PlaybackAll),
            value if value.starts_with("--mock-fixture=") => Some(MockMode::Fixture(
                PathBuf::from(value.strip_prefix("--mock-fixture=").unwrap()),
            )),
            value if value.starts_with("--mock-playback=") => Some(MockMode::Playback(
                PathBuf::from(value.strip_prefix("--mock-playback=").unwrap()),
            )),
            _ => None,
        };

        if let Some(parsed) = parsed
            && mode.replace(parsed).is_some()
        {
            bail!("only one mock mode may be specified")
        }
        index += 1;
    }

    Ok(mode)
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FixtureLine {
    pub at_ms: u64,
    #[serde(flatten)]
    pub action: FixtureAction,
}

/// Tool result status in a fixture. Absent defaults to `ok`.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MockStatus {
    #[default]
    Ok,
    Err,
}

impl From<MockStatus> for ToolStatus {
    fn from(status: MockStatus) -> Self {
        match status {
            MockStatus::Ok => ToolStatus::Ok,
            MockStatus::Err => ToolStatus::Err,
        }
    }
}

/// One call in a fixture's `tool_batch` roster. Mirrors the engine's
/// `ToolBatchCall`, which deliberately stays serde-free; the mock owns the
/// wire shape.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MockBatchCall {
    pub id: String,
    pub name: String,
}

impl From<MockBatchCall> for ToolBatchCall {
    fn from(call: MockBatchCall) -> Self {
        ToolBatchCall {
            id: call.id,
            name: call.name,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FixtureAction {
    Prompt {
        text: String,
    },
    TextChunk {
        text: String,
    },
    ReasoningChunk {
        text: String,
    },
    /// The batch roster the real engine emits before spawning a batch's calls.
    /// A fixture that dispatches three or more calls to the same groupable
    /// tool should announce them here, or the TUI will not hold and group
    /// their results the way a real run does.
    ToolBatch {
        calls: Vec<MockBatchCall>,
    },
    ToolStarted {
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        #[serde(default, rename = "status")]
        status: Option<MockStatus>,
    },
    StreamUsage {
        input_tokens: u64,
        output_tokens: u64,
        /// Defaulted so existing fixtures stay valid: a fixture that predates
        /// cache accounting means "no cache activity", which is exactly zero.
        #[serde(default)]
        cached_input_tokens: u64,
        #[serde(default)]
        cache_write_tokens: u64,
    },
    #[serde(rename = "turn_complete")]
    PromptTurnComplete,
    Error {
        message: String,
    },
    Cancel,
    Quit,
}

impl FixtureAction {
    pub(crate) fn agent_event(&self) -> Option<AgentEvent> {
        match self {
            Self::TextChunk { text } => Some(AgentEvent::TextChunk(text.clone())),
            Self::ReasoningChunk { text } => Some(AgentEvent::ReasoningChunk(text.clone())),
            Self::ToolBatch { calls } => Some(AgentEvent::ToolBatch {
                issuing_message_id: 1.into(),
                calls: calls.iter().cloned().map(Into::into).collect(),
            }),
            Self::ToolStarted { id, name, args } => Some(AgentEvent::ToolStarted {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
            }),
            Self::ToolResult {
                id,
                name,
                output,
                status,
            } => Some(AgentEvent::ToolResult {
                id: id.clone(),
                name: name.clone(),
                output: output.clone(),
                status: (*status).map(Into::into).unwrap_or(ToolStatus::Ok),
            }),
            Self::StreamUsage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cache_write_tokens,
            } => Some(AgentEvent::StreamUsage {
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
                cached_input_tokens: *cached_input_tokens,
                cache_write_tokens: *cache_write_tokens,
            }),
            Self::PromptTurnComplete => Some(AgentEvent::PromptTurnComplete {
                response: String::new(),
            }),
            Self::Error { message } => Some(AgentEvent::Error(message.clone())),
            Self::Prompt { .. } | Self::Cancel | Self::Quit => None,
        }
    }
}

#[derive(Debug, Clone)]
struct FixtureSegment {
    base_at_ms: u64,
    lines: Vec<FixtureLine>,
}

pub fn load_fixture(path: &Path) -> Result<Vec<FixtureLine>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read mock fixture {}", path.display()))?;
    parse_fixture(&content, path.display().to_string())
}

/// Absolute directory containing the bundled fixtures, resolved from the
/// crate manifest at compile time so `--mock-playback-all` works regardless
/// of the process working directory.
pub(crate) const FIXTURES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures");

/// Bundled fixture file names, in run order, shared by `--mock-playback-all`
/// and the `all_bundled_fixtures_parse` test so the list can't drift.
pub const ALL_FIXTURES: &[&str] = &[
    "complex.jsonl",
    "batch-reads.jsonl",
    // `debug-and-fix` carries the long tool-driven session and `review-session`
    // carries cancellation mid-dump; a third multi-turn research fixture and a
    // standalone cancel fixture only replayed what these two already cover.
    "debug-and-fix.jsonl",
    "review-session.jsonl",
    "markdown-rendering.jsonl",
    "syntax-highlighting.jsonl",
    "palette-showcase.jsonl",
    "long-headlines.jsonl",
    "stress-mix.jsonl",
];

/// Fixtures deliberately kept out of [`ALL_FIXTURES`], with the reason. The
/// combined timeline requires every fixture but the last to end in `Quit`, so
/// a fixture written *without* one cannot join it — but it still has to parse,
/// which `every_fixture_file_is_accounted_for` enforces against this list.
#[cfg(test)]
const UNREGISTERED_FIXTURES: &[&str] = &[
    // Ends without `Quit` on purpose: the tmux reflow tests need the alt
    // screen to stay up after the last event so the capture can resize it.
    "resize-reflow.jsonl",
    // The same timeline with the turn held open, so the model-switch test can
    // land a rejection while the assistant stream is still live. Same reason
    // for staying out of the combined timeline: no `Quit`.
    "model-switch.jsonl",
    // Leaves an unfinished task list open and never quits: the tmux panel test
    // ends the session itself with Ctrl+C, because what it asserts is what the
    // *exit* cemented. A fixture-driven `Quit` would take a different path out.
    "task-panel.jsonl",
];

/// Load every bundled fixture and splice them into a single playable
/// timeline: timestamps are rebased onto a shared monotonic clock and every
/// `Quit` except the last is dropped, since the first `Quit` would otherwise
/// terminate `play_automated`.
pub fn load_all_fixtures() -> Result<Vec<FixtureLine>> {
    let mut combined: Vec<FixtureLine> = Vec::new();
    let mut offset: u64 = 0;
    let count = ALL_FIXTURES.len();

    for (index, name) in ALL_FIXTURES.iter().enumerate() {
        let path = Path::new(FIXTURES_DIR).join(name);
        let mut fixture = load_fixture(&path)?;
        let base = fixture.first().map(|line| line.at_ms).unwrap_or(0);
        let max = fixture.iter().map(|line| line.at_ms).max().unwrap_or(base);

        if index + 1 < count {
            // Drop the terminating Quit from every fixture except the last so
            // playback flows across the seam instead of stopping early.
            if matches!(fixture.last().map(|l| &l.action), Some(FixtureAction::Quit)) {
                fixture.pop();
            }
        }

        for line in &mut fixture {
            line.at_ms = offset + (line.at_ms - base);
        }
        combined.extend(fixture);
        offset += max - base + 1;
    }

    Ok(combined)
}

fn parse_fixture(content: &str, source: String) -> Result<Vec<FixtureLine>> {
    let mut fixture = Vec::new();
    let mut previous_at_ms = None;

    for (index, line) in content.lines().enumerate() {
        let line_number = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let entry: FixtureLine = serde_json::from_str(line)
            .with_context(|| format!("invalid fixture entry at {source}:{line_number}"))?;
        if let Some(previous) = previous_at_ms
            && entry.at_ms < previous
        {
            bail!("fixture timestamps must be nondecreasing at {source}:{line_number}");
        }
        previous_at_ms = Some(entry.at_ms);
        fixture.push(entry);
    }

    if fixture.is_empty() {
        bail!("mock fixture {source} is empty")
    }
    Ok(fixture)
}

fn segments(fixture: &[FixtureLine]) -> Vec<FixtureSegment> {
    let mut output = Vec::new();
    let mut current = None;

    for line in fixture {
        if let FixtureAction::Prompt { .. } = line.action {
            if let Some(segment) = current.take() {
                output.push(segment);
            }
            current = Some(FixtureSegment {
                base_at_ms: line.at_ms,
                lines: Vec::new(),
            });
            continue;
        }

        let segment = current.get_or_insert_with(|| FixtureSegment {
            base_at_ms: line.at_ms,
            lines: Vec::new(),
        });
        segment.lines.push(line.clone());
    }

    if let Some(segment) = current {
        output.push(segment);
    }
    output
}

async fn send_control(control_tx: &mpsc::Sender<UiCommand>, control: UiCommand) -> bool {
    control_tx.send(control).await.is_ok()
}

async fn play_line(
    runner: &Arc<AgentRunner>,
    line: &FixtureLine,
    control_tx: &mpsc::Sender<UiCommand>,
) -> bool {
    match &line.action {
        FixtureAction::Prompt { text } => {
            if runner.prompt(text.clone()).await.is_err() {
                return false;
            }
            send_control(
                control_tx,
                UiCommand::Prompt {
                    text: text.clone(),
                    dispatch: PromptDispatch::AlreadySubmitted,
                },
            )
            .await
        }
        FixtureAction::Cancel => {
            if runner.cancel().await.is_err() {
                return false;
            }
            send_control(control_tx, UiCommand::Cancel).await
        }
        FixtureAction::Quit => send_control(control_tx, UiCommand::Quit).await,
        action => match action.agent_event() {
            Some(event) => runner.emit(event).await.is_ok(),
            None => true,
        },
    }
}

async fn drain_inputs(mut input_rx: mpsc::Receiver<AgentInput>) {
    while input_rx.recv().await.is_some() {}
}

async fn play_automated(
    runner: Arc<AgentRunner>,
    fixture: Vec<FixtureLine>,
    input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    let _input_drain = tokio::spawn(drain_inputs(input_rx));
    let base_at_ms = fixture.first().map(|line| line.at_ms).unwrap_or(0);
    let started = tokio::time::Instant::now();

    for line in &fixture {
        let delay = line.at_ms.saturating_sub(base_at_ms);
        tokio::time::sleep_until(started + Duration::from_millis(delay)).await;
        if !play_line(&runner, line, &control_tx).await {
            return;
        }
        if matches!(line.action, FixtureAction::Quit) {
            return;
        }
    }

    let _ = send_control(&control_tx, UiCommand::Quit).await;
}

pub async fn playback_fixture(
    runner: Arc<AgentRunner>,
    path: PathBuf,
    input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    match load_fixture(&path) {
        Ok(fixture) => play_automated(runner, fixture, input_rx, control_tx).await,
        Err(error) => {
            if let Err(send) = runner.emit(AgentEvent::Error(error.to_string())).await {
                tracing::warn!(%send, "could not surface a mock error to the transcript");
            }
            let _ = send_control(&control_tx, UiCommand::Quit).await;
        }
    }
}

/// Play every bundled fixture back-to-back as a single timeline. Delegates to
/// the same `play_automated` loop; a load failure surfaces as an agent error
/// followed by quit, mirroring `playback_fixture`.
pub async fn playback_all_fixtures(
    runner: Arc<AgentRunner>,
    input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    match load_all_fixtures() {
        Ok(fixture) if !fixture.is_empty() => {
            play_automated(runner, fixture, input_rx, control_tx).await
        }
        Ok(_) => {
            if let Err(send) = runner
                .emit(AgentEvent::Error(
                    "no bundled mock fixtures to play".to_string(),
                ))
                .await
            {
                tracing::warn!(%send, "could not surface a mock error to the transcript");
            }
            let _ = send_control(&control_tx, UiCommand::Quit).await;
        }
        Err(error) => {
            if let Err(send) = runner.emit(AgentEvent::Error(error.to_string())).await {
                tracing::warn!(%send, "could not surface a mock error to the transcript");
            }
            let _ = send_control(&control_tx, UiCommand::Quit).await;
        }
    }
}

async fn play_interactive_segment(
    runner: &Arc<AgentRunner>,
    segment: &FixtureSegment,
    input_rx: &mut mpsc::Receiver<AgentInput>,
    control_tx: &mpsc::Sender<UiCommand>,
) -> InteractiveOutcome {
    let started = tokio::time::Instant::now();
    for line in &segment.lines {
        let delay = line.at_ms.saturating_sub(segment.base_at_ms);
        tokio::select! {
            incoming = input_rx.recv() => match incoming {
                Some(AgentInput::CancelRequested) => return InteractiveOutcome::Cancelled,
                Some(AgentInput::Prompt(_)) => {}
                Some(_) => {}
                None => return InteractiveOutcome::Stop,
            },
            _ = tokio::time::sleep_until(started + Duration::from_millis(delay)) => {}
        }
        if !play_line(runner, line, control_tx).await {
            return InteractiveOutcome::Stop;
        }
        if matches!(line.action, FixtureAction::Quit) {
            return InteractiveOutcome::Stop;
        }
    }
    InteractiveOutcome::Completed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractiveOutcome {
    Completed,
    Cancelled,
    Stop,
}

pub async fn fixture_engine(
    runner: Arc<AgentRunner>,
    path: PathBuf,
    mut input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    let fixture = match load_fixture(&path) {
        Ok(fixture) => fixture,
        Err(error) => {
            if let Err(send) = runner.emit(AgentEvent::Error(error.to_string())).await {
                tracing::warn!(%send, "could not surface a mock error to the transcript");
            }
            let _ = send_control(&control_tx, UiCommand::Quit).await;
            return;
        }
    };
    let fixture_segments = segments(&fixture);
    if fixture_segments.is_empty() {
        if let Err(send) = runner
            .emit(AgentEvent::Error(
                "mock fixture has no replayable events".to_string(),
            ))
            .await
        {
            tracing::warn!(%send, "could not surface a mock error to the transcript");
        }
        return;
    }

    let mut segment_index = 0;
    while let Some(input) = input_rx.recv().await {
        if !matches!(input, AgentInput::Prompt(_)) {
            continue;
        }
        let segment = &fixture_segments[segment_index % fixture_segments.len()];
        segment_index += 1;
        match play_interactive_segment(&runner, segment, &mut input_rx, &control_tx).await {
            InteractiveOutcome::Completed => {}
            InteractiveOutcome::Cancelled => {
                if runner.emit(AgentEvent::PromptTurnCancelled).await.is_err() {
                    return;
                }
            }
            InteractiveOutcome::Stop => return,
        }
    }
}

/// Delay between built-in scripted events — slow enough to watch the live
/// region redraw and to have a cancel window mid-script.
const CHUNK_DELAY: Duration = Duration::from_millis(30);

/// The canned scripts the mock cycles through, one per prompt, round-robin.
/// Enough variety to exercise every `Screen`/`AgentEvent` path:
/// streaming, reasoning, tool calls, errors, and turn completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockScript {
    /// Plain answer: `TextChunk`*N → `StreamUsage` → `PromptTurnComplete`.
    StreamingReply,
    /// Reasoning then answer: `ReasoningChunk`*N → `TextChunk`*N →
    /// `StreamUsage` → `PromptTurnComplete`. Exercises the reason→assistant
    /// switch (cement reasoning, start streaming).
    ReasoningThenReply,
    /// Tool call flow: `TextChunk`*few → `ToolStarted` → `ToolResult` →
    /// `TextChunk`*few → `PromptTurnComplete`. Exercises cement-on-tool-start
    /// and the ToolRunning spinner.
    ToolCall,
    /// A tool ran and the model then closed without answering:
    /// `ToolStarted` → `ToolResult` → `ReasoningChunk` → `Notice`. Exercises
    /// the notice terminating a turn that has cemented tool rails above it. Left
    /// unannounced, this shape ends silently and reads as a hung UI.
    ToolCallThenNoReply,
    /// Mid-stream failure: `TextChunk`*few → `Error`. Exercises the
    /// discard-and-show-error path.
    Failure,
}

impl MockScript {
    /// The full round-robin order. `mock_engine` indexes into this with a
    /// counter incremented per prompt.
    pub const ALL: &'static [MockScript] = &[
        MockScript::StreamingReply,
        MockScript::ReasoningThenReply,
        MockScript::ToolCall,
        MockScript::ToolCallThenNoReply,
        MockScript::Failure,
    ];
}

/// Builds the event sequence for a script. Pure data — no timing, no I/O.
///
/// Chunk text should be split mid-word/mid-markdown in places (e.g. a
/// `**bold**` span split across two chunks, a multi-line code block across
/// several) to stress the renderer's accumulation and line accounting.
fn events_for(script: MockScript) -> Vec<AgentEvent> {
    match script {
        MockScript::StreamingReply => vec![
            AgentEvent::TextChunk("Here is a **streamed".to_string()),
            AgentEvent::TextChunk(
                " response** with a long line that wraps across narrow terminals.\n\n".to_string(),
            ),
            AgentEvent::TextChunk("The renderer stores the screen as values.".to_string()),
            AgentEvent::StreamUsage {
                input_tokens: 12,
                output_tokens: 18,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            },
            AgentEvent::PromptTurnComplete {
                response: String::new(),
            },
        ],
        MockScript::ReasoningThenReply => vec![
            AgentEvent::ReasoningChunk("I will inspect the request first. ".to_string()),
            AgentEvent::ReasoningChunk("Then I will produce a concise answer.".to_string()),
            AgentEvent::TextChunk(
                "The reasoning block was cemented before this answer.".to_string(),
            ),
            AgentEvent::StreamUsage {
                input_tokens: 20,
                output_tokens: 14,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            },
            AgentEvent::PromptTurnComplete {
                response: String::new(),
            },
        ],
        MockScript::ToolCall => vec![
            AgentEvent::TextChunk("I will check the directory.".to_string()),
            AgentEvent::ToolStarted {
                id: "mock-tool-1".to_string(),
                name: "bash".to_string(),
                args: "ls".to_string(),
            },
            AgentEvent::ToolResult {
                id: "mock-tool-1".to_string(),
                name: "bash".to_string(),
                output: "Cargo.toml\npluto-cli\npluto-engine".to_string(),
                status: ToolStatus::Ok,
            },
            AgentEvent::TextChunk("The tool completed successfully.".to_string()),
            AgentEvent::StreamUsage {
                input_tokens: 16,
                output_tokens: 12,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            },
            AgentEvent::PromptTurnComplete {
                response: String::new(),
            },
        ],
        MockScript::ToolCallThenNoReply => vec![
            AgentEvent::ToolStarted {
                id: "mock-tool-2".to_string(),
                name: "read_file".to_string(),
                args: "src/command.rs".to_string(),
            },
            AgentEvent::ToolResult {
                id: "mock-tool-2".to_string(),
                name: "read_file".to_string(),
                output: "no such file: src/command.rs".to_string(),
                status: ToolStatus::Err,
            },
            AgentEvent::ReasoningChunk("The file is not where I expected.".to_string()),
            AgentEvent::StreamUsage {
                input_tokens: 22,
                output_tokens: 9,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            },
            AgentEvent::Notice("the model request ended without a reply".to_string()),
        ],
        MockScript::Failure => vec![
            AgentEvent::TextChunk("This answer will be interrupted while streaming.".to_string()),
            AgentEvent::Error("mock provider disconnected".to_string()),
        ],
    }
}

/// The mock actor loop. Drop-in replacement for the `run_loop` spawn in
/// `run_app`: same inputs, same event channel (via `runner.emit`).
///
/// The per-chunk `CHUNK_DELAY` is awaited through a `select!` against the input
/// channel rather than slept through, so `CancelRequested` lands within one
/// delay instead of after the whole script — cancel latency is one of the
/// things these fixtures exist to exercise.
///
/// A `Prompt` arriving mid-script is dropped, matching the real FSM's
/// non-idle behaviour; a mock that queued it would test a path that does not
/// exist.
pub async fn mock_engine(runner: Arc<AgentRunner>, mut input_rx: mpsc::Receiver<AgentInput>) {
    let mut script_index = 0usize;

    while let Some(input) = input_rx.recv().await {
        if !matches!(input, AgentInput::Prompt(_)) {
            continue;
        }
        let mut pending = std::collections::VecDeque::new();
        let mut pending_bytes = 0usize;
        let mut cancelled = false;
        loop {
            let script = MockScript::ALL[script_index % MockScript::ALL.len()];
            script_index += 1;
            let mut terminal_failure = false;
            for event in events_for(script) {
                let should_emit = tokio::select! {
                    incoming = input_rx.recv() => {
                        match incoming {
                            Some(AgentInput::CancelRequested) => {
                                cancelled = true;
                                false
                            }
                            Some(AgentInput::Steer(request)) => {
                                let reason = if pending.len() >= pluto_engine::agent::MAX_PENDING_STEERS {
                                    Some(pluto_engine::agent::SteerRejection::QueueLimit)
                                } else if pending_bytes.saturating_add(request.text.len())
                                    > pluto_engine::agent::MAX_PENDING_STEER_BYTES
                                {
                                    Some(pluto_engine::agent::SteerRejection::ByteLimit)
                                } else {
                                    None
                                };
                                if let Some(reason) = reason {
                                    if runner.emit(AgentEvent::SteerRejected { id: request.id, reason }).await.is_err() {
                                        return;
                                    }
                                } else {
                                    pending_bytes += request.text.len();
                                    if runner.emit(AgentEvent::SteerQueued { id: request.id.clone() }).await.is_err() {
                                        return;
                                    }
                                    pending.push_back(request);
                                }
                                true
                            }
                            Some(_) => true,
                            None => return,
                        }
                    }
                    _ = tokio::time::sleep(CHUNK_DELAY) => true,
                };

                if !should_emit {
                    break;
                }
                if matches!(event, AgentEvent::Error(_) | AgentEvent::Notice(_)) {
                    terminal_failure = true;
                }
                if matches!(event, AgentEvent::PromptTurnComplete { .. }) && !pending.is_empty() {
                    continue;
                }
                if runner.emit(event).await.is_err() {
                    return;
                }
            }

            if cancelled || terminal_failure {
                let reason = if cancelled {
                    pluto_engine::agent::SteerRejection::PromptTurnCancelled
                } else {
                    pluto_engine::agent::SteerRejection::PromptTurnTerminated
                };
                while let Some(request) = pending.pop_front() {
                    if runner
                        .emit(AgentEvent::SteerRejected {
                            id: request.id,
                            reason,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                if cancelled && runner.emit(AgentEvent::PromptTurnCancelled).await.is_err() {
                    return;
                }
                break;
            }
            if pending.is_empty() {
                break;
            }
            while let Some(request) = pending.pop_front() {
                if runner
                    .emit(AgentEvent::SteerApplied { id: request.id })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            pending_bytes = 0;
        }
    }
}

/// Spawn the mock driver for a given mode as a background task. This is the
/// single seam `run_app` uses — all mode knowledge (including which modes
/// need the UI control channel) lives here rather than in `main.rs`.
pub fn spawn(
    mode: MockMode,
    runner: Arc<AgentRunner>,
    input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) -> tokio::task::JoinHandle<()> {
    match mode {
        // Built-in cycling needs no UI control channel (it never drives
        // prompt/cancel/quit), so drop the sender to keep the loop honest.
        MockMode::BuiltIn => {
            drop(control_tx);
            tokio::spawn(async move {
                mock_engine(runner, input_rx).await;
            })
        }
        MockMode::Fixture(path) => tokio::spawn(async move {
            fixture_engine(runner, path, input_rx, control_tx).await;
        }),
        MockMode::Playback(path) => tokio::spawn(async move {
            playback_fixture(runner, path, input_rx, control_tx).await;
        }),
        MockMode::PlaybackAll => tokio::spawn(async move {
            playback_all_fixtures(runner, input_rx, control_tx).await;
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ALL_FIXTURES, FIXTURES_DIR, FixtureAction, MockMode, MockScript, UNREGISTERED_FIXTURES,
        events_for, fixture_engine, load_all_fixtures, load_fixture, mock_engine, parse_fixture,
        parse_mode, segments,
    };
    use crate::ui::toolview::call_target;
    use pluto_engine::agent::{AgentCatalog, AgentEvent, AgentInput, AgentRunner};
    use pluto_engine::config::EngineConfig;
    use pluto_engine::history::History;
    use pluto_engine::runtime::{self, RuntimeOptions};
    use pluto_tui::markdown;
    use pluto_tui::render::Span;
    use pluto_tui::theme::Theme;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[test]
    fn every_mock_script_has_a_complete_event_sequence() {
        for script in MockScript::ALL {
            let events = events_for(*script);
            assert!(!events.is_empty());
            assert!(
                matches!(
                    events.last(),
                    Some(
                        AgentEvent::PromptTurnComplete { .. }
                            | AgentEvent::Notice(_)
                            | AgentEvent::Error(_)
                    )
                ),
                "{script:?} must end on a terminal event"
            );
        }
    }

    async fn mock_runner() -> (
        Arc<AgentRunner>,
        mpsc::Receiver<AgentInput>,
        mpsc::Receiver<AgentEvent>,
    ) {
        let store = Arc::new(History::in_memory().await.unwrap());
        let catalog = Arc::new(AgentCatalog::builder().with_builtins().build());
        // Outside this repository, whose own AGENTS.md would enter the prompt.
        let workspace = tempfile::tempdir().unwrap();
        let parts = runtime::build(
            &EngineConfig::default(),
            RuntimeOptions::new(store, workspace.path(), catalog, "build", "unused")
                .without_providers(),
        )
        .await
        .unwrap();
        (parts.runner, parts.input_rx, parts.event_rx)
    }

    #[tokio::test]
    async fn built_in_mock_cancellation_emits_once_and_advances_script() {
        let (runner, input_rx, mut event_rx) = mock_runner().await;
        let task = tokio::spawn(mock_engine(Arc::clone(&runner), input_rx));
        runner.prompt("first".into()).await.unwrap();
        assert!(matches!(
            event_rx.recv().await,
            Some(AgentEvent::TextChunk(_))
        ));
        runner.cancel().await.unwrap();
        assert_eq!(event_rx.recv().await, Some(AgentEvent::PromptTurnCancelled));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), event_rx.recv())
                .await
                .is_err()
        );

        runner.prompt("second".into()).await.unwrap();
        assert!(matches!(
            event_rx.recv().await,
            Some(AgentEvent::ReasoningChunk(_))
        ));
        task.abort();
    }

    #[tokio::test]
    async fn fixture_mock_cancellation_emits_once_and_advances_segment() {
        let fixture_dir = tempfile::tempdir().unwrap();
        let fixture = fixture_dir.path().join("interactive.jsonl");
        std::fs::write(
            &fixture,
            concat!(
                "{\"at_ms\":0,\"kind\":\"prompt\",\"text\":\"one\"}\n",
                "{\"at_ms\":10,\"kind\":\"text_chunk\",\"text\":\"first-start\"}\n",
                "{\"at_ms\":1000,\"kind\":\"text_chunk\",\"text\":\"first-tail\"}\n",
                "{\"at_ms\":1100,\"kind\":\"turn_complete\"}\n",
                "{\"at_ms\":1200,\"kind\":\"prompt\",\"text\":\"two\"}\n",
                "{\"at_ms\":1210,\"kind\":\"text_chunk\",\"text\":\"second-start\"}\n",
                "{\"at_ms\":2200,\"kind\":\"turn_complete\"}\n"
            ),
        )
        .unwrap();
        let (runner, input_rx, mut event_rx) = mock_runner().await;
        let (control_tx, _control_rx) = mpsc::channel(8);
        let task = tokio::spawn(fixture_engine(
            Arc::clone(&runner),
            fixture,
            input_rx,
            control_tx,
        ));
        runner.prompt("first".into()).await.unwrap();
        assert_eq!(
            event_rx.recv().await,
            Some(AgentEvent::TextChunk("first-start".into()))
        );
        runner.cancel().await.unwrap();
        assert_eq!(event_rx.recv().await, Some(AgentEvent::PromptTurnCancelled));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), event_rx.recv())
                .await
                .is_err()
        );

        runner.prompt("second".into()).await.unwrap();
        assert_eq!(
            event_rx.recv().await,
            Some(AgentEvent::TextChunk("second-start".into()))
        );
        task.abort();
    }

    #[test]
    fn parses_absolute_timestamps_and_splits_prompt_segments() {
        let fixture = parse_fixture(
            r#"
            {"at_ms":0,"kind":"prompt","text":"first"}
            {"at_ms":100,"kind":"text_chunk","text":"one"}
            {"at_ms":200,"kind":"turn_complete"}
            {"at_ms":500,"kind":"prompt","text":"second"}
            {"at_ms":650,"kind":"error","message":"failed"}
            "#,
            "test fixture".to_string(),
        )
        .unwrap();

        let prompt_count = fixture
            .iter()
            .filter(|line| matches!(line.action, FixtureAction::Prompt { .. }))
            .count();
        let fixture_segments = segments(&fixture);

        assert_eq!(prompt_count, 2);
        assert_eq!(fixture_segments.len(), 2);
        assert_eq!(fixture_segments[0].base_at_ms, 0);
        assert_eq!(fixture_segments[1].base_at_ms, 500);
        assert_eq!(fixture_segments[0].lines[0].at_ms, 100);
    }

    #[test]
    fn bundled_complex_fixture_parses() {
        let fixture = parse_fixture(
            include_str!("../fixtures/complex.jsonl"),
            "complex.jsonl".to_string(),
        )
        .unwrap();

        assert!(fixture.len() > 10);
        assert!(matches!(fixture[0].action, FixtureAction::Prompt { .. }));
        assert!(matches!(
            fixture.last().unwrap().action,
            FixtureAction::Quit
        ));
    }

    #[test]
    fn all_bundled_fixtures_parse() {
        for file in ALL_FIXTURES {
            let path = Path::new(FIXTURES_DIR).join(file);
            let fixture =
                load_fixture(&path).unwrap_or_else(|error| panic!("{file} failed: {error}"));
            assert!(fixture.len() > 5, "{file} too short");
            assert!(!fixture.is_empty());
        }
    }

    /// `long-headlines.jsonl` exists to drive `toolview`'s target elision: a
    /// command past `MAX_TARGET_COLUMNS`, a deep path whose *directory* is the
    /// part that overruns, a scoped search, a failed call, and a short command
    /// for contrast. Shortening any of them would leave the fixture parsing
    /// happily while covering nothing, so the property it was written for is
    /// asserted rather than left to a reader's eye.
    #[test]
    fn the_long_headline_fixture_overruns_the_column_budget() {
        let path = Path::new(FIXTURES_DIR).join("long-headlines.jsonl");
        let fixture = load_fixture(&path).unwrap();
        let targets: Vec<bool> = fixture
            .iter()
            .filter_map(|line| match &line.action {
                FixtureAction::ToolStarted { name, args, .. } => Some(
                    call_target(
                        name,
                        args,
                        &crate::ui::toolview::subagent::ChildIndex::default(),
                    )
                    .is_elided(),
                ),
                _ => None,
            })
            .collect();

        assert!(
            targets.iter().filter(|elided| **elided).count() >= 4,
            "fixture no longer drives the elision path: {targets:?}"
        );
        assert!(
            targets.contains(&false),
            "fixture lost its un-elided contrast row: {targets:?}"
        );
    }

    /// Every `tool_started` in every fixture must carry arguments the real tool
    /// would accept.
    ///
    /// Nothing else checks this: playback never runs a tool, so args are inert
    /// strings handed straight to the renderer, and a fixture can disagree with
    /// production indefinitely — including into an accepted golden.
    ///
    /// Validated against `Tool::schema()` itself, never a copy, so renaming an
    /// argument fails here instead of quietly aging the corpus.
    #[test]
    fn fixture_tool_calls_match_the_real_tool_schemas() {
        let registry = pluto_engine::tools::build_registry();
        let schemas: std::collections::HashMap<String, serde_json::Value> = registry
            .schemas()
            .into_iter()
            .filter_map(|schema| {
                let function = schema.get("function")?;
                let name = function.get("name")?.as_str()?.to_owned();
                Some((name, function.get("parameters")?.clone()))
            })
            .collect();
        assert!(
            schemas.contains_key("read_file"),
            "no tool schemas resolved: {:?}",
            schemas.keys().collect::<Vec<_>>()
        );

        let mut checked = 0usize;
        for entry in std::fs::read_dir(FIXTURES_DIR).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let fixture = load_fixture(&path).unwrap();
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            for line in &fixture {
                let FixtureAction::ToolStarted { name, args, .. } = &line.action else {
                    continue;
                };
                // A tool the engine does not define is an opaque call; the
                // fixture is free to shape its args however it likes.
                let Some(schema) = schemas.get(name.as_str()) else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) else {
                    // Bare non-JSON args are a legacy shape the renderer still
                    // handles; they are not claiming to match a schema.
                    continue;
                };
                let validator = jsonschema::validator_for(schema)
                    .unwrap_or_else(|error| panic!("{name} has an invalid schema: {error}"));
                assert!(
                    validator.is_valid(&parsed),
                    "{file}: {name} args {args} would be rejected by the real tool"
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "no fixture tool calls were validated");
    }

    /// `markdown-rendering.jsonl` is the only fixture that walks the heading
    /// ladder, and headings are the one block whose rank lives entirely in
    /// style and indent — nothing in the text says which level a row was. A
    /// fixture that quietly lost a level, or that regained a literal `#`,
    /// would still parse and still look plausible in playback, so the coverage
    /// is asserted here instead.
    #[test]
    fn the_markdown_fixture_walks_every_heading_level() {
        let path = Path::new(FIXTURES_DIR).join("markdown-rendering.jsonl");
        let fixture = load_fixture(&path).unwrap();
        // Chunks accumulate per turn, exactly as the live region assembles
        // them; concatenating across a turn boundary would glue one answer's
        // last line onto the next answer's first heading.
        let mut turns: Vec<String> = vec![String::new()];
        for line in &fixture {
            match &line.action {
                FixtureAction::TextChunk { text } => {
                    if let Some(turn) = turns.last_mut() {
                        turn.push_str(text);
                    }
                }
                FixtureAction::PromptTurnComplete => turns.push(String::new()),
                _ => {}
            }
        }
        turns.retain(|turn| !turn.trim().is_empty());

        for level in 1..=6 {
            let mark = format!("{} ", "#".repeat(level));
            assert!(
                turns
                    .iter()
                    .any(|turn| turn.lines().any(|line| line.starts_with(&mark))),
                "fixture no longer covers H{level}"
            );
        }

        let rows: Vec<_> = turns
            .iter()
            .flat_map(|turn| markdown::render(turn, 60, &Theme::dark()))
            .collect();
        for row in &rows {
            let text: String = row.iter().map(Span::text).collect();
            assert!(
                !text.contains('#'),
                "heading marks must not survive rendering: {text:?}"
            );
        }
        assert!(
            rows.iter().any(|row| {
                let text: String = row.iter().map(Span::text).collect();
                text.starts_with("  ") && text.trim() == "Compositor-Style Rendering"
            }),
            "fixture lost the indented H3 the renderer change was written for"
        );
    }

    /// Nothing globs the fixtures directory, so a file added there is dead
    /// weight until someone appends it to `ALL_FIXTURES` — and `resize-reflow`
    /// showed the other half of that: an unregistered fixture was never even
    /// parse-checked. Every file must be in one list or the other.
    #[test]
    fn every_fixture_file_is_accounted_for() {
        for entry in std::fs::read_dir(FIXTURES_DIR).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                ALL_FIXTURES.contains(&name.as_str())
                    || UNREGISTERED_FIXTURES.contains(&name.as_str()),
                "{name} is in fixtures/ but no list references it"
            );
            load_fixture(&path).unwrap_or_else(|error| panic!("{name} failed: {error}"));
        }

        for name in UNREGISTERED_FIXTURES {
            assert!(
                Path::new(FIXTURES_DIR).join(name).exists(),
                "{name} is excluded from the timeline but no longer exists"
            );
        }
    }

    #[test]
    fn combined_fixtures_are_one_monotonic_timeline() {
        let combined = load_all_fixtures().unwrap();
        assert!(!combined.is_empty());

        let mut previous = 0u64;
        let mut quit_count = 0usize;
        for line in &combined {
            assert!(line.at_ms >= previous, "timestamps must be nondecreasing");
            previous = line.at_ms;
            if matches!(line.action, FixtureAction::Quit) {
                quit_count += 1;
            }
        }
        assert_eq!(quit_count, 1, "only the final fixture keeps its Quit");
        assert!(matches!(
            combined.last().unwrap().action,
            FixtureAction::Quit
        ));
    }

    #[test]
    fn combined_fixtures_cover_all_registered_files() {
        let sizes: Vec<usize> = ALL_FIXTURES
            .iter()
            .map(|file| {
                load_fixture(&Path::new(FIXTURES_DIR).join(file))
                    .unwrap()
                    .len()
            })
            .collect();
        let combined = load_all_fixtures().unwrap();
        // 7 {Quit} removed except the final one kept.
        let expected = sizes.iter().sum::<usize>() - (ALL_FIXTURES.len() - 1);
        assert_eq!(combined.len(), expected);
    }

    #[test]
    fn rejects_non_monotonic_fixture_timestamps() {
        let error = parse_fixture(
            "{\"at_ms\":20,\"kind\":\"turn_complete\"}\n{\"at_ms\":10,\"kind\":\"quit\"}",
            "test fixture".to_string(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("nondecreasing"));
    }

    #[test]
    fn parses_each_mock_mode() {
        assert_eq!(
            parse_mode(&["--mock".to_string()]).unwrap(),
            Some(MockMode::BuiltIn)
        );
        assert_eq!(
            parse_mode(&["--mock-playback".to_string(), "demo.jsonl".to_string()]).unwrap(),
            Some(MockMode::Playback("demo.jsonl".into()))
        );
        assert_eq!(
            parse_mode(&["--mock-playback-all".to_string()]).unwrap(),
            Some(MockMode::PlaybackAll)
        );
        assert!(
            parse_mode(
                &["--mock", "--mock-fixture", "demo.jsonl"]
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            )
            .is_err()
        );
    }
}
