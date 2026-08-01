//! Tests for the event-driven agent FSM.
//!
//! These tests are `#[ignore]` by default because they depend on the
//! `todo!()` bodies in `agent.rs` (`transition`, `run_loop`,
//! `spawn_llm_task`, `spawn_tool_task`). Once those are implemented, remove
//! `#[ignore]` and run `cargo test -- --ignored` (or remove the attribute) to
//! verify.
//!
//! See `docs/FSM_REFACTOR_PLAN.md` §4 for the transition table these tests
//! encode.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_stream::stream;
use async_trait::async_trait;
use futures::Stream;
use tokio::sync::mpsc;

use pluto_engine::agent::{
    Agent, AgentEvent, AgentInput, AgentRunner, AgentSpec, AgentState, LlmPhase, ToolFilter,
    transition,
};
use pluto_engine::providers::{LlmProvider, StreamEvent, TokenUsage, ToolCall, ToolCallId};
use pluto_engine::registry::Named;
use pluto_engine::store::{HistoryStore, Message};
use pluto_engine::tools::{ExecutionContext, Tool, ToolRegistry};

// ---------------------------------------------------------------------------
// Mock Provider
// ---------------------------------------------------------------------------

/// A mock LLM provider that replays a scripted sequence of `StreamEvent`s.
struct MockProvider {
    name: &'static str,
    events: Mutex<Vec<StreamEvent>>,
}

impl MockProvider {
    fn new(name: &'static str, events: Vec<StreamEvent>) -> Self {
        Self {
            name,
            events: Mutex::new(events),
        }
    }
}

impl Named for MockProvider {
    fn name(&self) -> &'static str {
        self.name
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[serde_json::Value],
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>> {
        let events = std::mem::take(&mut *self.events.lock().unwrap());
        let s = stream! {
            for event in events {
                yield Ok(event);
            }
        };
        Ok(Box::pin(s))
    }
}

// ---------------------------------------------------------------------------
// Mock Tool
// ---------------------------------------------------------------------------

/// A mock tool with configurable success/failure and delay.
#[allow(dead_code)]
struct MockTool {
    name: &'static str,
    result: Mutex<Option<Result<String>>>,
}

#[allow(dead_code)]
impl MockTool {
    fn success(name: &'static str, output: &str) -> Self {
        Self {
            name,
            result: Mutex::new(Some(Ok(output.to_string()))),
        }
    }

    fn failure(name: &'static str, error: &str) -> Self {
        Self {
            name,
            result: Mutex::new(Some(Err(anyhow::anyhow!("{}", error)))),
        }
    }
}

impl Named for MockTool {
    fn name(&self) -> &'static str {
        self.name
    }
}

#[async_trait]
impl Tool for MockTool {
    fn description(&self) -> &'static str {
        "mock tool for testing"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _raw_args: &str, _ctx: &ExecutionContext) -> Result<String> {
        self.result
            .lock()
            .unwrap()
            .take()
            .expect("mock tool execute called twice")
    }
}

// ---------------------------------------------------------------------------
// Mock HistoryStore
// ---------------------------------------------------------------------------

/// An in-memory `HistoryStore` for unit tests that don't need SQLite.
struct MockStore {
    messages: Mutex<Vec<Message>>,
    state: Mutex<AgentState>,
}

impl MockStore {
    fn new() -> Self {
        Self {
            messages: Mutex::new(vec![]),
            state: Mutex::new(AgentState::Idle),
        }
    }
}

#[async_trait]
impl HistoryStore for MockStore {
    async fn load_history(&self, _session_id: &str) -> Result<Vec<Message>> {
        Ok(self.messages.lock().unwrap().clone())
    }

    async fn save_message(&self, _session_id: &str, msg: Message) -> Result<()> {
        self.messages.lock().unwrap().push(msg);
        Ok(())
    }

    async fn get_state(&self, _session_id: &str) -> Result<AgentState> {
        Ok(self.state.lock().unwrap().clone())
    }

    async fn update_state(&self, _session_id: &str, state: AgentState) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// transition() unit tests — one per state, covering all inputs
// ---------------------------------------------------------------------------

mod transition_idle {
    use super::*;

    #[test]
    #[ignore]
    fn prompt_starts_turn() {
        let next = transition(AgentState::Idle, &AgentInput::Prompt("hi".into()));
        assert_eq!(
            next,
            AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting
            }
        );
    }

    #[test]
    #[ignore]
    fn unexpected_events_are_dropped() {
        for input in [
            AgentInput::LlmCompleted { calls: vec![] },
            AgentInput::LlmFailed("err".into()),
            AgentInput::LlmCancelled,
            AgentInput::ToolCompleted {
                id: "x".into(),
                result: "r".into(),
            },
            AgentInput::ToolFailed {
                id: "x".into(),
                error: "e".into(),
            },
            AgentInput::CancelRequested,
            AgentInput::StreamingStarted,
            AgentInput::ReasoningStarted,
        ] {
            let next = transition(AgentState::Idle, &input);
            assert_eq!(
                next,
                AgentState::Idle,
                "Idle should be unchanged for {input:?}"
            );
        }
    }
}

mod transition_awaiting_llm {
    use super::*;

    fn awaiting(phase: LlmPhase) -> AgentState {
        AgentState::AwaitingLlm { phase }
    }

    #[test]
    #[ignore]
    fn streaming_started_sets_streaming_phase_from_any_phase() {
        // Includes the reason→assistant switch and the idempotent case.
        for phase in [
            LlmPhase::Connecting,
            LlmPhase::Streaming,
            LlmPhase::Reasoning,
        ] {
            let next = transition(awaiting(phase), &AgentInput::StreamingStarted);
            assert_eq!(next, awaiting(LlmPhase::Streaming));
        }
    }

    #[test]
    #[ignore]
    fn reasoning_started_sets_reasoning_phase_from_any_phase() {
        // Includes the assistant→reason interleave models sometimes produce.
        for phase in [
            LlmPhase::Connecting,
            LlmPhase::Streaming,
            LlmPhase::Reasoning,
        ] {
            let next = transition(awaiting(phase), &AgentInput::ReasoningStarted);
            assert_eq!(next, awaiting(LlmPhase::Reasoning));
        }
    }

    #[test]
    #[ignore]
    fn llm_completed_with_no_calls_ends_turn() {
        let next = transition(
            awaiting(LlmPhase::Connecting),
            &AgentInput::LlmCompleted { calls: vec![] },
        );
        assert_eq!(next, AgentState::Idle);
    }

    #[test]
    #[ignore]
    fn llm_completed_with_calls_starts_executing() {
        let calls = vec![ToolCall {
            id: ToolCallId::from("a"),
            name: "bash".into(),
            args: "{}".into(),
        }];
        let next = transition(
            awaiting(LlmPhase::Streaming),
            &AgentInput::LlmCompleted { calls },
        );
        let expected_pending = HashSet::from([ToolCallId::from("a")]);
        assert_eq!(
            next,
            AgentState::ExecutingTools {
                pending: expected_pending
            }
        );
    }

    #[test]
    #[ignore]
    fn llm_failed_enters_faulted() {
        let next = transition(
            awaiting(LlmPhase::Connecting),
            &AgentInput::LlmFailed("network error".into()),
        );
        assert_eq!(next, AgentState::Faulted("network error".into()));
    }

    #[test]
    #[ignore]
    fn llm_cancelled_returns_idle() {
        let next = transition(awaiting(LlmPhase::Reasoning), &AgentInput::LlmCancelled);
        assert_eq!(next, AgentState::Idle);
        // The LLM task saves partial text before sending LlmCancelled (D4).
        // transition() just returns Idle — no text payload.
    }

    #[test]
    #[ignore]
    fn orphan_tool_events_are_dropped_preserving_phase() {
        let state = awaiting(LlmPhase::Streaming);
        for input in [
            AgentInput::ToolCompleted {
                id: "x".into(),
                result: "r".into(),
            },
            AgentInput::ToolFailed {
                id: "x".into(),
                error: "e".into(),
            },
        ] {
            let next = transition(state.clone(), &input);
            assert_eq!(next, state, "orphan event should be dropped for {input:?}");
        }
    }

    #[test]
    #[ignore]
    fn cancel_requested_is_noop() {
        // run_loop fires the CancellationToken first; the real transition
        // happens when LlmCancelled arrives.
        let state = awaiting(LlmPhase::Connecting);
        let next = transition(state.clone(), &AgentInput::CancelRequested);
        assert_eq!(next, state);
    }

    #[test]
    #[ignore]
    fn prompt_is_dropped() {
        let state = awaiting(LlmPhase::Streaming);
        let next = transition(state.clone(), &AgentInput::Prompt("extra".into()));
        assert_eq!(next, state);
    }
}

mod transition_executing_tools {
    use super::*;

    fn pending(ids: &[&str]) -> HashSet<ToolCallId> {
        ids.iter().map(|s| ToolCallId::from(*s)).collect()
    }

    #[test]
    #[ignore]
    fn tool_completed_last_one_transitions_to_awaiting_llm() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        let next = transition(
            state,
            &AgentInput::ToolCompleted {
                id: "a".into(),
                result: "done".into(),
            },
        );
        assert_eq!(
            next,
            AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting
            }
        );
    }

    #[test]
    #[ignore]
    fn tool_completed_not_last_stays_executing() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a", "b"]),
        };
        let next = transition(
            state,
            &AgentInput::ToolCompleted {
                id: "a".into(),
                result: "done".into(),
            },
        );
        let expected = AgentState::ExecutingTools {
            pending: pending(&["b"]),
        };
        assert_eq!(next, expected);
    }

    #[test]
    #[ignore]
    fn tool_failed_last_one_transitions_to_awaiting_llm() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        let next = transition(
            state,
            &AgentInput::ToolFailed {
                id: "a".into(),
                error: "boom".into(),
            },
        );
        assert_eq!(
            next,
            AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting
            }
        );
    }

    #[test]
    #[ignore]
    fn tool_failed_not_last_stays_executing() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a", "b"]),
        };
        let next = transition(
            state,
            &AgentInput::ToolFailed {
                id: "a".into(),
                error: "boom".into(),
            },
        );
        let expected = AgentState::ExecutingTools {
            pending: pending(&["b"]),
        };
        assert_eq!(next, expected);
    }

    #[test]
    #[ignore]
    fn unknown_tool_id_is_dropped() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        let next = transition(
            state.clone(),
            &AgentInput::ToolCompleted {
                id: "unknown".into(),
                result: "r".into(),
            },
        );
        assert_eq!(next, state); // unchanged — unknown ID not in pending
    }

    #[test]
    #[ignore]
    fn cancel_requested_clears_pending_and_returns_idle() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a", "b"]),
        };
        let next = transition(state, &AgentInput::CancelRequested);
        assert_eq!(next, AgentState::Idle);
    }

    #[test]
    #[ignore]
    fn prompt_is_dropped() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        let next = transition(state.clone(), &AgentInput::Prompt("hi".into()));
        assert_eq!(next, state);
    }

    #[test]
    #[ignore]
    fn llm_events_are_dropped() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        for input in [
            AgentInput::LlmCompleted { calls: vec![] },
            AgentInput::LlmFailed("err".into()),
            AgentInput::LlmCancelled,
            AgentInput::StreamingStarted,
            AgentInput::ReasoningStarted,
        ] {
            let next = transition(state.clone(), &input);
            assert_eq!(
                next, state,
                "ExecutingTools should be unchanged for {input:?}"
            );
        }
    }
}

mod transition_faulted {
    use super::*;

    #[test]
    #[ignore]
    fn prompt_recovers_to_awaiting_llm() {
        let next = transition(
            AgentState::Faulted("old error".into()),
            &AgentInput::Prompt("retry".into()),
        );
        assert_eq!(
            next,
            AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting
            }
        );
    }

    #[test]
    #[ignore]
    fn late_llm_failed_keeps_first_error() {
        // A late LlmFailed is dropped — the original Faulted message is the
        // root cause and must not be overwritten.
        let next = transition(
            AgentState::Faulted("old".into()),
            &AgentInput::LlmFailed("new".into()),
        );
        assert_eq!(next, AgentState::Faulted("old".into()));
    }

    #[test]
    #[ignore]
    fn unexpected_events_are_dropped() {
        let state = AgentState::Faulted("err".into());
        for input in [
            AgentInput::LlmCompleted { calls: vec![] },
            AgentInput::LlmFailed("late".into()),
            AgentInput::LlmCancelled,
            AgentInput::ToolCompleted {
                id: "x".into(),
                result: "r".into(),
            },
            AgentInput::ToolFailed {
                id: "x".into(),
                error: "e".into(),
            },
            AgentInput::CancelRequested,
            AgentInput::StreamingStarted,
            AgentInput::ReasoningStarted,
        ] {
            let next = transition(state.clone(), &input);
            assert_eq!(next, state, "Faulted should be unchanged for {input:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// run_loop integration test scaffold
// ---------------------------------------------------------------------------

mod run_loop_integration {
    use super::*;
    use pluto_engine::providers::LlmProviderRegistry;
    use pluto_engine::registry::Registry;

    /// Builds an `AgentRunner` backed by mocks, returns it plus the channel ends.
    fn build_mock_runner(
        provider: MockProvider,
        tools: Vec<Arc<dyn Tool>>,
    ) -> (
        Arc<AgentRunner<MockStore>>,
        mpsc::Sender<AgentInput>,
        mpsc::Receiver<AgentInput>,
        mpsc::Receiver<AgentEvent>,
    ) {
        let store = Arc::new(MockStore::new());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.add(Arc::new(provider));
        let mut tool_reg: ToolRegistry = Registry::new();
        for t in tools {
            tool_reg.add(t);
        }
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "test".to_string(),
            provider: "mock".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            max_turns: 80,
        });
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tool_reg,
            ExecutionContext::new(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            spec,
        ));
        (runner, input_tx, input_rx, event_rx)
    }

    #[test]
    fn tool_filter_all_allows_everything() {
        assert!(ToolFilter::All.is_allowed("bash"));
        assert!(ToolFilter::All.is_allowed("anything"));
    }

    #[test]
    fn tool_filter_none_allows_nothing() {
        assert!(!ToolFilter::None.is_allowed("bash"));
        assert!(!ToolFilter::None.is_allowed("anything"));
    }

    #[test]
    fn tool_filter_subset_allows_only_listed() {
        let f = ToolFilter::Subset(vec!["read_file".into(), "bash".into()]);
        assert!(f.is_allowed("read_file"));
        assert!(f.is_allowed("bash"));
        assert!(!f.is_allowed("edit_file"));
    }

    #[test]
    fn tool_filter_toml_deserialize_all() {
        let toml = r#"
name = "test"
provider = "mock"
system_prompt = "hi"
tools = "all"
max_turns = 40
"#;
        let spec: AgentSpec = toml::from_str(toml).unwrap();
        assert_eq!(spec.tools, ToolFilter::All);
        assert_eq!(spec.max_turns, 40);
    }

    #[test]
    fn tool_filter_toml_deserialize_none() {
        let toml = r#"
name = "test"
provider = "mock"
system_prompt = "hi"
tools = "none"
"#;
        let spec: AgentSpec = toml::from_str(toml).unwrap();
        assert_eq!(spec.tools, ToolFilter::None);
    }

    #[test]
    fn tool_filter_toml_deserialize_subset() {
        let toml = r#"
name = "test"
provider = "mock"
system_prompt = "hi"
tools = ["read_file", "bash"]
"#;
        let spec: AgentSpec = toml::from_str(toml).unwrap();
        assert_eq!(
            spec.tools,
            ToolFilter::Subset(vec!["read_file".into(), "bash".into()])
        );
    }

    #[test]
    fn tool_filter_toml_deserialize_default_is_all() {
        let toml = r#"
name = "test"
provider = "mock"
system_prompt = "hi"
"#;
        let spec: AgentSpec = toml::from_str(toml).unwrap();
        assert_eq!(spec.tools, ToolFilter::All);
        assert_eq!(spec.max_turns, 80);
    }

    #[test]
    fn tool_filter_toml_rejects_unknown_string() {
        let toml = r#"
name = "test"
provider = "mock"
system_prompt = "hi"
tools = "maybe"
"#;
        let result: Result<AgentSpec, _> = toml::from_str(toml);
        assert!(result.is_err());
    }

    /// Full turn: Prompt → AwaitingLlm(Connecting) → StreamingStarted →
    /// AwaitingLlm(Streaming) → LlmCompleted (no calls) → Idle.
    #[tokio::test]
    #[ignore]
    async fn full_turn_no_tools() {
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::TextChunk("hello".into()),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: Some(TokenUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                    }),
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]);
        let session_id = "test-session".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();

        // Drain events with a timeout.
        let mut events = vec![];
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            events.push(event.clone());
            if matches!(event, AgentEvent::TurnComplete) {
                break;
            }
        }

        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextChunk(_))));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnComplete)));

        loop_handle.abort();
    }

    /// Cancel during AwaitingLlm saves partial text and returns to Idle.
    #[tokio::test]
    #[ignore]
    async fn cancel_during_awaiting_llm() {
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::TextChunk("partial".into()),
                // No Done event — the stream will be cancelled.
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]);
        let session_id = "test-cancel".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        input_tx.send(AgentInput::CancelRequested).await.unwrap();

        let mut events = vec![];
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            events.push(event);
        }

        // TODO: assert partial text was saved and state is Idle.
        // Requires run_loop + spawn_llm_task to be implemented.

        loop_handle.abort();
    }

    /// Faulted recovery: a Prompt after Faulted returns to AwaitingLlm.
    #[tokio::test]
    #[ignore]
    async fn faulted_recovery() {
        let provider = MockProvider::new("mock", vec![StreamEvent::Error("network blip".into())]);
        let (runner, input_tx, input_rx, _event_rx) = build_mock_runner(provider, vec![]);
        let session_id = "test-faulted".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        // First message triggers a stream error → Faulted.
        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Second message should recover: Faulted + Prompt → AwaitingLlm.
        input_tx
            .send(AgentInput::Prompt("retry".into()))
            .await
            .unwrap();

        // TODO: assert state transitions to AwaitingLlm then Idle.
        // Requires run_loop to be implemented.

        loop_handle.abort();
    }

    /// Unknown ToolCompleted ID is dropped (state unchanged).
    #[tokio::test]
    #[ignore]
    async fn unknown_tool_id_dropped() {
        let (runner, input_tx, input_rx, _event_rx) =
            build_mock_runner(MockProvider::new("mock", vec![]), vec![]);
        let session_id = "test-unknown".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        // Send a ToolCompleted for a tool that was never spawned.
        input_tx
            .send(AgentInput::ToolCompleted {
                id: "ghost".into(),
                result: "should be dropped".into(),
            })
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // TODO: assert state is still Idle (unchanged).

        loop_handle.abort();
    }

    /// Max-turns overflow → Faulted.
    #[tokio::test]
    #[ignore]
    async fn max_turns_overflow() {
        // TODO: configure a MockProvider that always returns tool calls,
        // drive 80+ turns, assert the agent enters Faulted with "max turns".
        // This test requires a provider that loops (returns tool calls every
        // turn) and a run_loop that counts turns.
    }

    /// Concurrent tool completion (two ToolCompleted in a row).
    #[tokio::test]
    #[ignore]
    async fn concurrent_tool_completion() {
        // TODO: spawn two tools, complete both, assert transition to AwaitingLlm
        // only after the second one.
    }
}
