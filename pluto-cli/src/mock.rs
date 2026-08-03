//! Scripted mock engine for TUI development (`pluto --mock`).
//!
//! Replaces `AgentRunner::run_loop` on the channel boundary: it consumes
//! `AgentInput`s and emits canned `AgentEvent` sequences, so the CLI's event
//! loop, live-region rendering, cementing, spinner, and cancel path can be
//! developed without providers, API keys, a real DB, or the engine FSM
//! (whose `transition`/`spawn_*` bodies are still `todo!()` scaffolding).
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
use pluto_engine::agent::{AgentEvent, AgentInput, ToolStatus};
use pluto_engine::store::HistoryStore;

use std::sync::Arc;

use crate::control::UiCommand;
use crate::ui::contract::PromptDispatch;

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
        input_tokens: u32,
        output_tokens: u32,
    },
    TurnComplete,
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
            } => Some(AgentEvent::StreamUsage {
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
            }),
            Self::TurnComplete => Some(AgentEvent::TurnComplete),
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
    "cancel-and-recover.jsonl",
    "debug-and-fix.jsonl",
    "multi-turn-research.jsonl",
    "review-session.jsonl",
    "markdown-rendering.jsonl",
    "stress-mix.jsonl",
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

async fn play_line<H: HistoryStore>(
    runner: &Arc<AgentRunner<H>>,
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

async fn play_automated<H: HistoryStore>(
    runner: Arc<AgentRunner<H>>,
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

pub async fn playback_fixture<H: HistoryStore>(
    runner: Arc<AgentRunner<H>>,
    path: PathBuf,
    input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    match load_fixture(&path) {
        Ok(fixture) => play_automated(runner, fixture, input_rx, control_tx).await,
        Err(error) => {
            let _ = runner.emit(AgentEvent::Error(error.to_string())).await;
            let _ = send_control(&control_tx, UiCommand::Quit).await;
        }
    }
}

/// Play every bundled fixture back-to-back as a single timeline. Delegates to
/// the same `play_automated` loop; a load failure surfaces as an agent error
/// followed by quit, mirroring `playback_fixture`.
pub async fn playback_all_fixtures<H: HistoryStore>(
    runner: Arc<AgentRunner<H>>,
    input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    match load_all_fixtures() {
        Ok(fixture) if !fixture.is_empty() => {
            play_automated(runner, fixture, input_rx, control_tx).await
        }
        Ok(_) => {
            let _ = runner
                .emit(AgentEvent::Error(
                    "no bundled mock fixtures to play".to_string(),
                ))
                .await;
            let _ = send_control(&control_tx, UiCommand::Quit).await;
        }
        Err(error) => {
            let _ = runner.emit(AgentEvent::Error(error.to_string())).await;
            let _ = send_control(&control_tx, UiCommand::Quit).await;
        }
    }
}

async fn play_interactive_segment<H: HistoryStore>(
    runner: &Arc<AgentRunner<H>>,
    segment: &FixtureSegment,
    input_rx: &mut mpsc::Receiver<AgentInput>,
    control_tx: &mpsc::Sender<UiCommand>,
) -> bool {
    let started = tokio::time::Instant::now();
    for line in &segment.lines {
        let delay = line.at_ms.saturating_sub(segment.base_at_ms);
        tokio::select! {
            incoming = input_rx.recv() => match incoming {
                Some(AgentInput::CancelRequested) => return true,
                Some(AgentInput::Prompt(_)) => {}
                Some(_) => {}
                None => return false,
            },
            _ = tokio::time::sleep_until(started + Duration::from_millis(delay)) => {}
        }
        if !play_line(runner, line, control_tx).await {
            return false;
        }
        if matches!(line.action, FixtureAction::Quit) {
            return false;
        }
    }
    true
}

pub async fn fixture_engine<H: HistoryStore>(
    runner: Arc<AgentRunner<H>>,
    path: PathBuf,
    mut input_rx: mpsc::Receiver<AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) {
    let fixture = match load_fixture(&path) {
        Ok(fixture) => fixture,
        Err(error) => {
            let _ = runner.emit(AgentEvent::Error(error.to_string())).await;
            let _ = send_control(&control_tx, UiCommand::Quit).await;
            return;
        }
    };
    let fixture_segments = segments(&fixture);
    if fixture_segments.is_empty() {
        let _ = runner
            .emit(AgentEvent::Error(
                "mock fixture has no replayable events".to_string(),
            ))
            .await;
        return;
    }

    let mut segment_index = 0;
    while let Some(input) = input_rx.recv().await {
        if !matches!(input, AgentInput::Prompt(_)) {
            continue;
        }
        let segment = &fixture_segments[segment_index % fixture_segments.len()];
        segment_index += 1;
        if !play_interactive_segment(&runner, segment, &mut input_rx, &control_tx).await {
            return;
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
    /// Plain answer: `TextChunk`*N → `StreamUsage` → `TurnComplete`.
    StreamingReply,
    /// Reasoning then answer: `ReasoningChunk`*N → `TextChunk`*N →
    /// `StreamUsage` → `TurnComplete`. Exercises the reason→assistant
    /// switch (cement reasoning, start streaming).
    ReasoningThenReply,
    /// Tool call flow: `TextChunk`*few → `ToolStarted` → `ToolResult` →
    /// `TextChunk`*few → `TurnComplete`. Exercises cement-on-tool-start
    /// and the ToolRunning spinner.
    ToolCall,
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
            },
            AgentEvent::TurnComplete,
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
            },
            AgentEvent::TurnComplete,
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
            },
            AgentEvent::TurnComplete,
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
/// Behaviour:
/// - On `Prompt`: look up the next script (round-robin counter), then emit
///   its events one by one with `CHUNK_DELAY` sleeps between them.
/// - Cancellation must be responsive *between* chunks: use
///   `tokio::select!` on `input_rx.recv()` vs `sleep(CHUNK_DELAY)` per
///   step, so `CancelRequested` aborts the script within one delay.
/// - A `Prompt` arriving while a script is playing is ignored (matches the
///   real FSM, which drops prompts in non-idle states).
/// - Exits when `input_rx` closes (channel dropped on shutdown).
pub async fn mock_engine<H: HistoryStore>(
    runner: Arc<AgentRunner<H>>,
    mut input_rx: mpsc::Receiver<AgentInput>,
) {
    let mut script_index = 0usize;

    while let Some(input) = input_rx.recv().await {
        if !matches!(input, AgentInput::Prompt(_)) {
            continue;
        }

        let script = MockScript::ALL[script_index % MockScript::ALL.len()];
        script_index += 1;
        let events = events_for(script).into_iter();

        for event in events {
            let should_emit = tokio::select! {
                incoming = input_rx.recv() => {
                    match incoming {
                        Some(AgentInput::CancelRequested) => false,
                        Some(AgentInput::Prompt(_)) => true,
                        Some(_) => true,
                        None => return,
                    }
                }
                _ = tokio::time::sleep(CHUNK_DELAY) => true,
            };

            if !should_emit {
                break;
            }
            if runner.emit(event).await.is_err() {
                return;
            }
        }
    }
}

/// Spawn the mock driver for a given mode as a background task. This is the
/// single seam `run_app` uses — all mode knowledge (including which modes
/// need the UI control channel) lives here rather than in `main.rs`.
pub fn spawn<H: HistoryStore + 'static>(
    mode: MockMode,
    runner: Arc<AgentRunner<H>>,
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
        ALL_FIXTURES, FIXTURES_DIR, FixtureAction, MockMode, MockScript, events_for,
        load_all_fixtures, load_fixture, parse_fixture, parse_mode, segments,
    };
    use std::path::Path;
    use pluto_engine::agent::AgentEvent;

    #[test]
    fn every_mock_script_has_a_complete_event_sequence() {
        for script in MockScript::ALL {
            let events = events_for(*script);
            assert!(!events.is_empty());
            assert!(matches!(
                events.last(),
                Some(AgentEvent::TurnComplete | AgentEvent::Error(_))
            ));
        }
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

/// Frame-time + redraw-volume profiling harness. `#[ignore]`d because it's a
/// measurement tool, not a pass/fail assertion: it replays every bundled
/// fixture through `Renderer::draw` at a given terminal size and reports
/// per-fixture draw-time aggregates (count, mean, p95, max) plus the volume of
/// each repaint (ops issued, bytes written) so rendering hot spots can be
/// compared across changes.
///
/// Run with:
///   cargo test -p pluto-cli -- profiler --ignored --nocapture
///
/// A "draw" is one full `Renderer::draw` (view layout + repaint op generation +
/// sink write). The harness drives the same deterministic event loop as the
/// jump-regression test, so numbers are repeatable for a given code revision.
/// Wall-clock timing is inherently noisy; the ops/bytes columns are the more
/// stable signal — they measure *how much* the renderer rewrites, which is what
/// drives perceived snappiness. Use both to compare revisions, not as an
/// absolute benchmark.
#[cfg(test)]
mod profiler {
    use std::io::Result;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{ALL_FIXTURES, FIXTURES_DIR, FixtureAction, load_fixture};
    use crate::theme::Theme;
    use crate::ui::Renderer;
    use crate::ui::contract::{Key, Reducer, UiEvent};
    use crate::ui::model::Screen;
    use crate::ui::state::UiState;
    use crate::ui::term::{TermOp, TermSink, VirtualTerminal};
    use crate::ui::view::Region;

    /// A `TermSink` that wraps `VirtualTerminal` while counting repaint volume.
    /// `Renderer` sinks execute exactly the ops `repaint` produced, so the
    /// counts below are the per-draw redraw cost (ops issued, `Write` bytes).
    #[derive(Debug)]
    struct CountingSink {
        inner: VirtualTerminal,
        ops: usize,
        bytes: usize,
    }

    impl CountingSink {
        fn new(width: u16, height: u16) -> Self {
            Self {
                inner: VirtualTerminal::new(width, height),
                ops: 0,
                bytes: 0,
            }
        }

        /// Ops + `Write` bytes seen since the last call.
        fn take(&mut self) -> (usize, usize) {
            let counts = (self.ops, self.bytes);
            self.ops = 0;
            self.bytes = 0;
            counts
        }
    }

    impl TermSink for CountingSink {
        fn exec(&mut self, op: &TermOp) -> Result<()> {
            self.ops += 1;
            if let TermOp::Write(text) = op {
                self.bytes += text.len();
            }
            self.inner.exec(op)
        }

        fn flush(&mut self) -> Result<()> {
            self.inner.flush()
        }
    }

    /// Per-draw measurement.
    struct DrawSample {
        duration: Duration,
        ops: usize,
        bytes: usize,
    }

    /// Per-fixture aggregate over all of its draws.
    struct DrawStats {
        fixture: String,
        draws: usize,
        mean: Duration,
        p95: Duration,
        max: Duration,
        total_ops: usize,
        total_bytes: usize,
    }

    fn percentile(mut samples: Vec<Duration>, p: f64) -> Duration {
        assert!(!samples.is_empty());
        samples.sort_unstable();
        let index = ((samples.len() as f64 - 1.0) * p).round() as usize;
        samples[index]
    }

    /// Time every draw across one fixture at `(w, h)`, capturing per-draw
    /// duration and repaint volume.
    fn profile_fixture(file: &str, w: u16, h: u16) -> (String, Vec<DrawSample>) {
        let fixture = load_fixture(&Path::new(FIXTURES_DIR).join(file)).unwrap();
        let mut renderer = Renderer::with_sink(CountingSink::new(w, h), Theme::dark());
        let mut screen = Screen::new();
        let mut samples = Vec::with_capacity(fixture.len());

        for line in &fixture {
            match &line.action {
                FixtureAction::Prompt { text } => {
                    screen.input = text.clone();
                    screen.submit_input();
                }
                other => {
                    if let Some(event) = other.agent_event() {
                        screen.on_event(event);
                    }
                }
            }
            screen.tick();
            let start = Instant::now();
            renderer.draw(&mut screen, w, h).unwrap();
            let duration = start.elapsed();
            let (ops, bytes) = renderer.sink_mut().take();
            samples.push(DrawSample {
                duration,
                ops,
                bytes,
            });
        }

        (file.to_string(), samples)
    }

    /// Replay all bundled fixtures through the renderer at a realistic terminal
    /// size and print a per-fixture table. `#[ignore]` — measurements only.
    #[test]
    #[ignore = "manual profiling harness; run with --ignored --nocapture"]
    fn render_draw_latency() {
        let (w, h) = (120u16, 40u16);
        let mut stats: Vec<DrawStats> = Vec::new();

        for file in ALL_FIXTURES {
            let (name, samples) = profile_fixture(file, w, h);
            let durations: Vec<Duration> = samples.iter().map(|s| s.duration).collect();
            stats.push(DrawStats {
                fixture: name,
                draws: samples.len(),
                mean: durations.iter().sum::<Duration>() / durations.len() as u32,
                p95: percentile(durations.clone(), 0.95),
                max: durations.iter().copied().max().unwrap_or_default(),
                total_ops: samples.iter().map(|s| s.ops).sum(),
                total_bytes: samples.iter().map(|s| s.bytes).sum(),
            });
        }

        println!("\nrender draw latency + volume ({w}x{h}):");
        println!(
            "{:<28} {:>6} {:>9} {:>9} {:>9} {:>12} {:>12}",
            "fixture", "draws", "mean", "p95", "max", "ops", "bytes"
        );
        for stat in &stats {
            println!(
                "{:<28} {:>6} {:>7.1}µs {:>7.1}µs {:>7.1}µs {:>11} {:>11}",
                stat.fixture,
                stat.draws,
                stat.mean.as_secs_f64() * 1e6,
                stat.p95.as_secs_f64() * 1e6,
                stat.max.as_secs_f64() * 1e6,
                stat.total_ops,
                stat.total_bytes,
            );
        }

        // The harness is a tool, not an assertion: never fail on timing.
        assert!(!stats.is_empty());
    }

    /// Guard that typing stays on the surgical hot path: after an initial
    /// frame, each keystroke repaints ONLY the input row in place — never the
    /// whole live tail (status, chrome, live content above the input). If the
    /// renderer regresses to a full clear+rewrite per keystroke this fails.
    ///
    /// The redraw volume per keystroke is bounded by the input row itself; the
    /// threshold is generous to allow styling bytes while still catching a
    /// fallback to a full-region rewrite.
    #[test]
    fn keystroke_redraws_only_the_input_row() {
        let (w, h) = (120u16, 40u16);
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());
        let mut screen = Screen::new();

        // Establish the frame with an empty input box on screen, and discard
        // its (full-redraw) ops so the loop below only measures keystrokes.
        renderer.draw(&mut screen, w, h).unwrap();
        renderer.sink_mut().drain_last();

        for ch in ['h', 'e', 'l', 'l', 'o', ' ', 'w', 'o', 'r', 'l', 'd'] {
            screen.push_char(ch);
            renderer.draw(&mut screen, w, h).unwrap();
            let ops = renderer.sink_mut().drain_last();
            // Surgical path must not clear-from-cursor-down the whole tail.
            assert!(
                !ops.iter().any(|o| matches!(o, TermOp::ClearFromCursorDown)),
                "typing regressed to a full-region clear: {ops:?}"
            );
            // Bounded volume: each keystroke writes only the input content row
            // (the `\r\n` writes are cursor traversal, not content). If the
            // renderer stopped diffing, bytes would balloon to the full tail.
            let bytes: usize = ops
                .iter()
                .filter_map(|o| match o {
                    TermOp::Write(t) => Some(t.len()),
                    _ => None,
                })
                .sum();
            assert!(
                bytes < 500,
                "keystroke rewrote {bytes} bytes (expected ~one input row): {ops:?}"
            );
        }
    }

    /// Palette filtering is a different repaint class from ordinary typing:
    /// changing the candidate list may rewrite several palette rows. Keep a
    /// separate volume bound so that this legitimate multi-row repaint is
    /// measured without weakening the one-row invariant above.
    #[test]
    fn palette_filtering_has_a_bounded_repaint_volume() {
        let registry = crate::ui::command::test_registry();
        let (w, h) = (120u16, 40u16);
        let mut state = UiState::new(registry);
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());

        for character in "/theme ".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
            let frame = state.render_frame(renderer.skin(), renderer.theme(), w, h);
            renderer.draw_frame(frame, h).unwrap();
        }
        renderer.sink_mut().drain_last();

        state.reduce(UiEvent::Key(Key::Char('d')));
        let frame = state.render_frame(renderer.skin(), renderer.theme(), w, h);
        let palette_rows = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Palette)
            .count();
        renderer.draw_frame(frame, h).unwrap();
        let ops = renderer.sink_mut().drain_last();
        let bytes: usize = ops
            .iter()
            .filter_map(|op| match op {
                TermOp::Write(text) => Some(text.len()),
                _ => None,
            })
            .sum();
        let bound = (palette_rows + 8) * w as usize * 8;
        assert!(
            bytes <= bound,
            "palette filtering rewrote {bytes} bytes (bound {bound}, {palette_rows} palette rows): {ops:?}"
        );
    }
}

#[cfg(test)]
mod jump_regression {
    //! Regression test for the mid-stream "input box jumps" bug: `on_error`
    //! used to discard the partially-streamed live content instead of
    //! cementing it, so the live region shrank and the input box visibly
    //! jumped up, then back down on the next turn.

    use super::{ALL_FIXTURES, FIXTURES_DIR, FixtureAction, load_fixture};
    use crate::theme::Theme;
    use crate::ui::Renderer;
    use crate::ui::model::Screen;
    use crate::ui::term::VirtualTerminal;
    use std::path::Path;
    use pluto_engine::agent::AgentEvent;

    /// Across every bundled fixture, the input box must never move UP while a
    /// turn is streaming: the live region only grows (or its content is
    /// cemented into scrollback, which keeps the box pinned). Moves between
    /// turns (a fresh prompt after `TurnComplete`/`Error`) are exempt.
    #[test]
    fn input_box_never_jumps_up_mid_turn() {
        let (w, h) = (80u16, 24u16);
        for file in ALL_FIXTURES {
            let fixture = load_fixture(&Path::new(FIXTURES_DIR).join(file)).unwrap();
            let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());
            let mut screen = Screen::new();
            let mut prev_row: Option<usize> = None;
            let mut turn_open = false;
            for line in &fixture {
                // Whether the turn is open *before* this line is applied; the
                // check below must cover the closing event itself (TurnComplete
                // / Error) since that draw is exactly where the regression
                // happened.
                let was_open = turn_open;
                let mut closes = false;
                match &line.action {
                    FixtureAction::Prompt { text } => {
                        screen.input = text.clone();
                        screen.submit_input();
                        turn_open = true;
                    }
                    other => {
                        if let Some(event) = other.agent_event() {
                            closes = matches!(
                                event,
                                pluto_engine::agent::AgentEvent::TurnComplete
                                    | pluto_engine::agent::AgentEvent::Error(_)
                            );
                            screen.on_event(event);
                        }
                    }
                }
                screen.tick();
                renderer.draw(&mut screen, w, h).unwrap();
                let row = renderer
                    .sink()
                    .visible_lines()
                    .iter()
                    .position(|l| l.trim_start().starts_with('\u{256d}'));
                if was_open && let (Some(p), Some(r)) = (prev_row, row) {
                    assert!(
                        r >= p,
                        "{file}: input box jumped up {p} -> {r} after {:?}",
                        line.action
                    );
                }
                if closes {
                    turn_open = false;
                }
                prev_row = row;
            }
        }
    }

    /// An error mid-stream must not lose the partially-streamed answer: it is
    /// cemented into the transcript before the error replaces the live region.
    #[test]
    fn error_mid_stream_preserves_partial_answer() {
        let (w, h) = (80u16, 24u16);
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());
        let mut screen = Screen::new();
        screen.input = "q".to_string();
        screen.submit_input();
        screen.on_event(AgentEvent::TextChunk("partial answer".to_string()));
        renderer.draw(&mut screen, w, h).unwrap();
        screen.on_event(AgentEvent::Error("boom".to_string()));
        renderer.draw(&mut screen, w, h).unwrap();

        let transcript: String = renderer
            .sink()
            .scrollback_lines()
            .into_iter()
            .chain(renderer.sink().visible_lines())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            transcript.contains("partial answer"),
            "partial answer lost on error:\n{transcript}"
        );
        assert!(
            transcript.contains("boom"),
            "error not shown:\n{transcript}"
        );
    }
}
