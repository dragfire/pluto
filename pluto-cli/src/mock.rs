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
//!   so the mock does the same — the CLI's `cancel_or_quit` handles the
//!   local reset.

use std::time::Duration;

use tokio::sync::mpsc;

use pluto_engine::agent::AgentRunner;
use pluto_engine::agent::{AgentEvent, AgentInput};
use pluto_engine::store::HistoryStore;

use std::sync::Arc;

/// Delay between emitted chunks — slow enough to watch the live region
/// redraw and to have a cancel window mid-script.
#[allow(dead_code)] // scaffolding — used by mock_engine once filled in
const CHUNK_DELAY: Duration = Duration::from_millis(30);

/// The canned scripts the mock cycles through, one per prompt, round-robin.
/// Enough variety to exercise every `Screen`/`AgentEvent` path:
/// streaming, reasoning, tool calls, errors, and turn completion.
#[allow(dead_code)] // scaffolding — used once events_for/mock_engine are filled in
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
    #[allow(dead_code)] // scaffolding — used by mock_engine once filled in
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
        let mut events = events_for(script).into_iter();

        while let Some(event) = events.next() {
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

#[cfg(test)]
mod tests {
    use super::{MockScript, events_for};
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
}
