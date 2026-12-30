//! Tests encoding the event-driven agent FSM transition table.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_stream::stream;
use async_trait::async_trait;
use tokio::sync::mpsc;

use pluto_engine::agent::{
    Agent, AgentEvent, AgentInput, AgentRunner, AgentSpec, AgentState, ApprovalDecision,
    BudgetKind, BudgetWarning, LlmPhase, PromptTurnBudget, SteerRequest, ToolFilter, resolve_agent,
    transition,
};
use pluto_engine::history::{History, Message, MessageId, Role};
use pluto_engine::providers::{
    LlmProvider, LlmRequestOptions, ProviderError, StreamEvent, TokenStream, TokenUsage, ToolCall,
    ToolCallDraft, ToolCallId,
};
use pluto_engine::registry::Named;
use pluto_engine::tools::{
    ApprovalPolicy, ApprovalReason, ExecutionContext, ExecutionPolicy, ExternalRunnerConfig,
    GrantResolution, Tool, ToolError, ToolOutput, ToolRegistry,
};

/// A budget whose model-request limit is the thing under test and whose other
/// dimensions are effectively unreachable, so a test that means to exercise the
/// model-request limit cannot accidentally trip the active-time one first.
fn model_request_budget(max_model_requests: usize) -> PromptTurnBudget {
    PromptTurnBudget {
        max_model_requests: std::num::NonZeroUsize::new(max_model_requests)
            .expect("tests must ask for at least one model request"),
        ..PromptTurnBudget::default()
    }
}

// ---------------------------------------------------------------------------
// Mock Provider
// ---------------------------------------------------------------------------

/// A mock LLM provider that replays a scripted sequence of `StreamEvent`s.
#[derive(Debug)]
struct MockProvider {
    name: &'static str,
    events: Mutex<Vec<StreamEvent>>,
    hold_open: bool,
}

impl MockProvider {
    fn new(name: &'static str, events: Vec<StreamEvent>) -> Self {
        Self {
            name,
            events: Mutex::new(events),
            hold_open: false,
        }
    }

    fn blocking(name: &'static str, events: Vec<StreamEvent>) -> Self {
        Self {
            name,
            events: Mutex::new(events),
            hold_open: true,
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
        _options: LlmRequestOptions,
    ) -> std::result::Result<TokenStream, ProviderError> {
        let events = std::mem::take(&mut *self.events.lock().unwrap());
        let hold_open = self.hold_open;
        let s = stream! {
            for event in events {
                yield Ok(event);
            }
            if hold_open {
                std::future::pending::<()>().await;
            }
        };
        Ok(Box::pin(s))
    }
}

/// A provider whose request future never resolves. This differs from
/// `MockProvider::blocking`, which returns a stream and then stops producing
/// events; both waits are independently capable of leaving a turn in
/// `AwaitingLlm(Connecting)` forever.
#[derive(Debug)]
struct StalledStartProvider {
    name: &'static str,
}

impl StalledStartProvider {
    fn new(name: &'static str) -> Self {
        Self { name }
    }
}

impl Named for StalledStartProvider {
    fn name(&self) -> &'static str {
        self.name
    }
}

#[async_trait]
impl LlmProvider for StalledStartProvider {
    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[serde_json::Value],
        _options: LlmRequestOptions,
    ) -> std::result::Result<TokenStream, ProviderError> {
        std::future::pending::<std::result::Result<TokenStream, ProviderError>>().await
    }
}

/// A provider that scripts a distinct event sequence per request, so a test can
/// drive a turn that makes more than one call — which is what it takes to reach
/// context assembly a second time, and therefore to reach trimming.
#[derive(Debug)]
struct MultiTurnProvider {
    name: &'static str,
    turns: Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
}

impl MultiTurnProvider {
    fn new(name: &'static str, turns: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            name,
            turns: Mutex::new(turns.into()),
        }
    }
}

impl Named for MultiTurnProvider {
    fn name(&self) -> &'static str {
        self.name
    }
}

#[async_trait]
impl LlmProvider for MultiTurnProvider {
    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[serde_json::Value],
        _options: LlmRequestOptions,
    ) -> std::result::Result<TokenStream, ProviderError> {
        let events = self.turns.lock().unwrap().pop_front().unwrap_or_default();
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
#[derive(Debug)]
struct MockTool {
    name: &'static str,
    result: Mutex<Option<Result<String>>>,
}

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

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: pluto_engine::tools::ExecutionGrant,
    ) -> std::result::Result<ToolOutput, ToolError> {
        self.result
            .lock()
            .unwrap()
            .take()
            .expect("mock tool execute called twice")
            .map(Into::into)
            .map_err(ToolError::from)
    }
}

// ---------------------------------------------------------------------------
// transition() unit tests — one per state, covering all inputs
// ---------------------------------------------------------------------------

#[test]
fn resolves_built_in_and_custom_agents() {
    let build = resolve_agent("build", "configured-provider", &[]).unwrap();
    assert_eq!(build.provider, "configured-provider");
    assert_eq!(build.tools, ToolFilter::All);
    let plan = resolve_agent("plan", "configured-provider", &[]).unwrap();
    assert_eq!(
        plan.tools,
        ToolFilter::subset(["read_file", "list_directory", "search_files"]).unwrap()
    );

    let custom = AgentSpec {
        name: "review".to_string(),
        provider: "review-provider".to_string(),
        system_prompt: "review".to_string(),
        tools: ToolFilter::None,
        budget: PromptTurnBudget::default(),
        max_history_bytes: None,
    };
    assert_eq!(
        resolve_agent(
            "review",
            "configured-provider",
            std::slice::from_ref(&custom)
        )
        .unwrap()
        .provider,
        "review-provider"
    );
    assert!(resolve_agent("missing", "configured-provider", &[custom]).is_err());
}

#[test]
fn rejects_reserved_or_duplicate_custom_agent_names() {
    let reserved = AgentSpec {
        name: "build".to_string(),
        provider: "provider".to_string(),
        system_prompt: "test".to_string(),
        tools: ToolFilter::All,
        budget: PromptTurnBudget::default(),
        max_history_bytes: None,
    };
    assert!(resolve_agent("build", "provider", &[reserved]).is_err());

    let custom = AgentSpec {
        name: "review".to_string(),
        provider: "provider".to_string(),
        system_prompt: "test".to_string(),
        tools: ToolFilter::All,
        budget: PromptTurnBudget::default(),
        max_history_bytes: None,
    };
    assert!(resolve_agent("review", "provider", &[custom.clone(), custom]).is_err());
}

mod transition_idle {
    use super::*;

    #[test]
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
    fn unexpected_events_are_dropped() {
        for input in [
            AgentInput::LlmCompleted {
                usage: None,
                calls: vec![],
                issuing_message_id: None,
                stop_reason: Some(pluto_engine::providers::StopReason::EndTurn),
                produced_text: false,
                response: String::new(),
            },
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
            AgentInput::AgentSwitchRequested {
                agent: "plan".to_string(),
            },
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
    fn llm_completed_with_no_calls_ends_turn() {
        let next = transition(
            awaiting(LlmPhase::Connecting),
            &AgentInput::LlmCompleted {
                usage: None,
                calls: vec![],
                issuing_message_id: None,
                stop_reason: Some(pluto_engine::providers::StopReason::EndTurn),
                produced_text: false,
                response: String::new(),
            },
        );
        assert_eq!(next, AgentState::Idle);
    }

    #[test]
    fn llm_completed_with_calls_starts_executing() {
        let calls = vec![ToolCall {
            id: ToolCallId::from("a"),
            name: "bash".into(),
            args: "{}".into(),
        }];
        let next = transition(
            awaiting(LlmPhase::Streaming),
            &AgentInput::LlmCompleted {
                usage: None,
                calls,
                issuing_message_id: None,
                stop_reason: Some(pluto_engine::providers::StopReason::ToolCalls),
                produced_text: true,
                response: String::new(),
            },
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
    fn llm_failed_enters_faulted() {
        let next = transition(
            awaiting(LlmPhase::Connecting),
            &AgentInput::LlmFailed("network error".into()),
        );
        assert_eq!(next, AgentState::Faulted("network error".into()));
    }

    #[test]
    fn llm_cancelled_returns_idle() {
        let next = transition(awaiting(LlmPhase::Reasoning), &AgentInput::LlmCancelled);
        assert_eq!(next, AgentState::Idle);
        // The LLM task saves partial text before sending LlmCancelled (D4).
        // transition() just returns Idle — no text payload.
    }

    #[test]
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
    fn cancel_requested_is_noop() {
        // run_loop fires the CancellationToken first; the real transition
        // happens when LlmCancelled arrives.
        let state = awaiting(LlmPhase::Connecting);
        let next = transition(state.clone(), &AgentInput::CancelRequested);
        assert_eq!(next, state);
    }

    #[test]
    fn prompt_is_dropped() {
        let state = awaiting(LlmPhase::Streaming);
        let next = transition(state.clone(), &AgentInput::Prompt("extra".into()));
        assert_eq!(next, state);
    }
}

mod transition_awaiting_approval {
    use super::*;

    fn state() -> AgentState {
        AgentState::AwaitingApproval {
            request_id: "host-1".into(),
            calls: vec![ToolCall {
                id: "host-1".into(),
                name: "bash".to_string(),
                args: r#"{"command":"open .","execution":"host"}"#.into(),
            }],
            approval_reasons: HashMap::from([(
                ToolCallId::from("host-1"),
                GrantResolution::NeedsAsk(ApprovalReason::ExplicitHostRequest),
            )]),
        }
    }

    #[test]
    fn matching_resolution_dispatches_the_retained_calls() {
        let next = transition(
            state(),
            &AgentInput::ApprovalResolved {
                issuing_message_id: MessageId::from(1),
                request_id: "host-1".into(),
                decision: ApprovalDecision::AllowOnce,
            },
        );
        assert_eq!(
            next,
            AgentState::ExecutingTools {
                pending: HashSet::from([ToolCallId::from("host-1")]),
            }
        );
    }

    #[test]
    fn stale_resolution_cannot_authorize_a_different_request() {
        let original = state();
        let next = transition(
            original.clone(),
            &AgentInput::ApprovalResolved {
                issuing_message_id: MessageId::from(1),
                request_id: "stale".into(),
                decision: ApprovalDecision::AllowOnce,
            },
        );
        assert_eq!(next, original);
    }
}

mod transition_executing_tools {
    use super::*;

    fn pending(ids: &[&str]) -> HashSet<ToolCallId> {
        ids.iter().map(|s| ToolCallId::from(*s)).collect()
    }

    #[test]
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
    fn cancel_requested_clears_pending_and_returns_idle() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a", "b"]),
        };
        let next = transition(state, &AgentInput::CancelRequested);
        assert_eq!(next, AgentState::Idle);
    }

    #[test]
    fn prompt_is_dropped() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        let next = transition(state.clone(), &AgentInput::Prompt("hi".into()));
        assert_eq!(next, state);
    }

    #[test]
    fn llm_events_are_dropped() {
        let state = AgentState::ExecutingTools {
            pending: pending(&["a"]),
        };
        for input in [
            AgentInput::LlmCompleted {
                usage: None,
                calls: vec![],
                issuing_message_id: None,
                stop_reason: Some(pluto_engine::providers::StopReason::EndTurn),
                produced_text: false,
                response: String::new(),
            },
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
    fn unexpected_events_are_dropped() {
        let state = AgentState::Faulted("err".into());
        for input in [
            AgentInput::LlmCompleted {
                usage: None,
                calls: vec![],
                issuing_message_id: None,
                stop_reason: Some(pluto_engine::providers::StopReason::EndTurn),
                produced_text: false,
                response: String::new(),
            },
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

mod transition_awaiting_children {
    use super::*;
    use pluto_engine::identity::OperationId;

    #[test]
    fn continuation_starts_a_fresh_model_phase() {
        let operation = OperationId::allocate_for_tests().unwrap();
        assert_eq!(
            transition(
                AgentState::AwaitingChildren,
                &AgentInput::ContinueAfterChildren { operation }
            ),
            AgentState::AwaitingLlm {
                phase: LlmPhase::Connecting
            }
        );
    }

    #[test]
    fn cached_answer_completion_returns_to_idle() {
        let operation = OperationId::allocate_for_tests().unwrap();
        assert_eq!(
            transition(
                AgentState::AwaitingChildren,
                &AgentInput::CompleteAfterChildren { operation }
            ),
            AgentState::Idle
        );
    }

    #[test]
    fn child_activity_keeps_the_wait_open() {
        let operation = OperationId::allocate_for_tests().unwrap();
        assert_eq!(
            transition(
                AgentState::AwaitingChildren,
                &AgentInput::SubagentActivityChanged {
                    operation,
                    revision: 7,
                }
            ),
            AgentState::AwaitingChildren
        );
        assert_eq!(
            transition(AgentState::AwaitingChildren, &AgentInput::CancelRequested),
            AgentState::Idle
        );
    }
}

// ---------------------------------------------------------------------------
// run_loop integration test scaffold
// ---------------------------------------------------------------------------

mod run_loop_integration {
    use super::*;
    use pluto_engine::providers::LlmProviderRegistry;
    use pluto_engine::registry::Registry;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[derive(Debug)]
    struct LoopingProvider {
        call_number: AtomicUsize,
    }

    impl Named for LoopingProvider {
        fn name(&self) -> &'static str {
            "looping"
        }
    }

    #[async_trait]
    impl LlmProvider for LoopingProvider {
        async fn stream(
            &self,
            _history: &[Message],
            _tools: &[serde_json::Value],
            _options: LlmRequestOptions,
        ) -> std::result::Result<TokenStream, ProviderError> {
            let number = self.call_number.fetch_add(1, Ordering::Relaxed);
            Ok(Box::pin(stream! {
                yield Ok(StreamEvent::ToolCalls(vec![ToolCall {
                    id: format!("call-{number}").into(),
                    name: "repeat".to_string(),
                    args: "{}".into(),
                }]));
                yield Ok(StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                });
            }))
        }
    }

    #[derive(Debug)]
    struct DelayedTool {
        name: &'static str,
        delay: Duration,
    }

    impl Named for DelayedTool {
        fn name(&self) -> &'static str {
            self.name
        }
    }

    #[async_trait]
    impl Tool for DelayedTool {
        fn description(&self) -> &'static str {
            "delayed test tool"
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: pluto_engine::tools::ExecutionGrant,
        ) -> std::result::Result<ToolOutput, ToolError> {
            tokio::time::sleep(self.delay).await;
            Ok(self.name.to_string().into())
        }
    }

    /// Builds an `AgentRunner` backed by mocks, returns it plus the channel ends.
    async fn build_mock_runner(
        provider: MockProvider,
        tools: Vec<Arc<dyn Tool>>,
    ) -> (
        Arc<AgentRunner>,
        mpsc::Sender<AgentInput>,
        mpsc::Receiver<AgentInput>,
        mpsc::Receiver<AgentEvent>,
    ) {
        build_runner_with_context(
            "mock",
            Arc::new(provider),
            tools,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await
    }

    async fn build_runner_with_context(
        provider_id: &'static str,
        provider: Arc<dyn LlmProvider>,
        tools: Vec<Arc<dyn Tool>>,
        context: ExecutionContext,
    ) -> (
        Arc<AgentRunner>,
        mpsc::Sender<AgentInput>,
        mpsc::Receiver<AgentInput>,
        mpsc::Receiver<AgentEvent>,
    ) {
        let store = Arc::new(History::in_memory().await.unwrap());
        build_runner_with_store(provider_id, provider, tools, context, store).await
    }

    async fn build_runner_with_store(
        provider_id: &'static str,
        provider: Arc<dyn LlmProvider>,
        tools: Vec<Arc<dyn Tool>>,
        context: ExecutionContext,
        store: Arc<History>,
    ) -> (
        Arc<AgentRunner>,
        mpsc::Sender<AgentInput>,
        mpsc::Receiver<AgentInput>,
        mpsc::Receiver<AgentEvent>,
    ) {
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register(provider_id, provider);
        let mut tool_reg: ToolRegistry = Registry::new();
        for t in tools {
            tool_reg.add(t);
        }
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "test".to_string(),
            provider: provider_id.to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        });
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tool_reg,
            context,
            event_tx,
            input_tx.clone(),
            spec,
        ));
        (runner, input_tx, input_rx, event_rx)
    }

    /// A provider configured mid-session becomes usable without restarting.
    ///
    /// `reload_providers` swaps the registry and the resolver together, and the
    /// selection that fails before the reload succeeds after it.
    #[tokio::test]
    async fn reloading_providers_makes_a_previously_unknown_provider_selectable() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let (event_tx, _event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(256);
        let spec = |provider: &str| -> Arc<dyn Agent> {
            Arc::new(AgentSpec {
                name: "test".to_string(),
                provider: provider.to_string(),
                system_prompt: "You are a test agent.".to_string(),
                tools: ToolFilter::All,
                budget: PromptTurnBudget::default(),
                max_history_bytes: None,
            })
        };
        // The unconfigured state: a runner with nothing registered and a
        // resolver that can still name the model the user is about to pick.
        let resolver: pluto_engine::agent::SpecResolver =
            Arc::new(move |selection: &pluto_engine::agent::AgentSelection| {
                Ok(spec(&selection.model))
            });
        let runner = Arc::new(
            AgentRunner::new(
                store,
                Registry::new(),
                Registry::new(),
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                event_tx,
                input_tx,
                spec("mock"),
            )
            .with_spec_resolver(resolver.clone()),
        );

        let before = runner
            .set_model("mock")
            .await
            .expect_err("nothing is registered yet");
        assert!(before.to_string().contains("mock"), "{before}");

        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register("mock", Arc::new(MockProvider::new("mock", vec![])));
        runner.reload_providers(providers, resolver, Vec::new());

        runner
            .set_model("mock")
            .await
            .expect("the reloaded provider is selectable");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selection_keeps_one_provider_generation_during_reload() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let (runner, _, _, _events) = build_runner_with_store(
            "old",
            Arc::new(MockProvider::new("old", vec![])),
            vec![],
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            store,
        )
        .await;
        let spec = |provider: &str| -> Arc<dyn Agent> {
            Arc::new(AgentSpec {
                name: "test".into(),
                provider: provider.into(),
                system_prompt: "test".into(),
                tools: ToolFilter::All,
                budget: PromptTurnBudget::default(),
                max_history_bytes: None,
            })
        };
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let mut old = LlmProviderRegistry::new();
        old.register("old", Arc::new(MockProvider::new("old", vec![])));
        runner.reload_providers(
            old,
            Arc::new(move |_| {
                entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Ok(spec("old"))
            }),
            Vec::new(),
        );
        let selecting = {
            let runner = runner.clone();
            tokio::spawn(async move { runner.set_model("old").await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let mut new = LlmProviderRegistry::new();
        new.register("new", Arc::new(MockProvider::new("new", vec![])));
        runner.reload_providers(new, Arc::new(move |_| Ok(spec("new"))), Vec::new());
        release_tx.send(()).unwrap();
        selecting
            .await
            .unwrap()
            .expect("in-flight resolution retains its registry");
        runner
            .set_model("new")
            .await
            .expect("later resolutions use the new generation");
    }

    #[tokio::test]
    async fn catalog_reload_preserves_active_binding_until_explicit_switch() {
        let events = |text: &str| {
            vec![
                StreamEvent::TextChunk(text.into()),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: None,
                },
            ]
        };
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(
            MockProvider::new("mock", events("original binding")),
            vec![],
        )
        .await;
        let mut replacement = LlmProviderRegistry::new();
        replacement.register(
            "mock",
            Arc::new(MockProvider::new("mock", events("refreshed binding"))),
        );
        runner.reload_providers(
            replacement,
            Arc::new(|_| {
                Ok(Arc::new(AgentSpec {
                    name: "test".into(),
                    provider: "mock".into(),
                    system_prompt: "test".into(),
                    tools: ToolFilter::All,
                    budget: PromptTurnBudget::default(),
                    max_history_bytes: None,
                }))
            }),
            Vec::new(),
        );
        let running = runner.clone();
        let task = tokio::spawn(async move { running.run_loop("binding-refresh", input_rx).await });
        for expected in ["original binding", "refreshed binding"] {
            if expected == "refreshed binding" {
                runner.set_model("mock").await.unwrap();
            }
            input_tx
                .send(AgentInput::Prompt("answer".into()))
                .await
                .unwrap();
            let response = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let AgentEvent::PromptTurnComplete { response } =
                        event_rx.recv().await.unwrap()
                    {
                        break response;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(response, expected);
        }
        input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
        task.await.unwrap().unwrap();
    }

    /// A budget too small to hold a system prompt plus one user message cannot
    /// produce a working turn: trimming succeeds and the model is handed an
    /// empty conversation, so the failure is silent rather than loud. Startup
    /// validation is where it has to be caught.
    #[tokio::test]
    async fn a_history_budget_below_one_exchange_is_rejected_at_startup() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register("mock", Arc::new(MockProvider::new("mock", vec![])));
        let (event_tx, _event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "starved".to_string(),
            provider: "mock".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: Some(1),
        });
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            Registry::new(),
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx,
            spec,
        ));

        let error = runner
            .run_loop("starved-budget", input_rx)
            .await
            .expect_err("a one-byte history budget must not start");

        let message = error.to_string();
        assert!(message.contains("starved"), "{message}");
        assert!(message.contains('1'), "{message}");
    }

    #[test]
    fn tool_filter_all_allows_everything() {
        let registry = pluto_engine::tools::build_registry();
        assert!(ToolFilter::All.admits_call(&registry, "bash"));
        assert!(ToolFilter::All.admits_call(&registry, "anything"));
    }

    #[test]
    fn tool_filter_none_allows_nothing() {
        let registry = pluto_engine::tools::build_registry();
        assert!(!ToolFilter::None.admits_call(&registry, "bash"));
        assert!(!ToolFilter::None.admits_call(&registry, "anything"));
    }

    #[test]
    fn tool_filter_subset_allows_only_listed() {
        let registry = pluto_engine::tools::build_registry();
        let f = ToolFilter::subset(["read_file", "bash", "unregistered"]).unwrap();
        assert!(f.admits_call(&registry, "read_file"));
        assert!(f.admits_call(&registry, "bash"));
        assert!(f.admits_call(&registry, "unregistered"));
        assert!(!f.admits_call(&registry, "edit_file"));
        assert!(!f.admits_call(&registry, "anything"));
    }

    #[tokio::test]
    async fn sandboxed_bash_without_runner_requests_approval_without_tool_failure() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "sandbox-1".into(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf retained"}"#.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "mock",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("sandbox-approval", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("run it".to_string()))
            .await
            .unwrap();

        let approval = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    event @ AgentEvent::ApprovalRequested { .. } => break event,
                    AgentEvent::ToolStarted { .. }
                    | AgentEvent::ToolResult { .. }
                    | AgentEvent::Error(_) => {
                        panic!("sandbox failure should not precede approval")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        match approval {
            AgentEvent::ApprovalRequested {
                request_id, calls, ..
            } => {
                assert_eq!(request_id, "sandbox-1");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "sandbox-1");
                assert_eq!(calls[0].reason, ApprovalReason::SandboxUnavailable);
                assert_eq!(calls[0].args, r#"{"command":"printf retained"}"#);
            }
            _ => unreachable!(),
        }
        assert!(matches!(
            runner.state("sandbox-approval").await.unwrap(),
            AgentState::AwaitingApproval { .. }
        ));

        loop_handle.abort();
    }

    #[tokio::test]
    async fn allowing_missing_sandbox_runs_the_retained_call_once() {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("retained.txt");
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "sandbox-allow".into(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf x >> retained.txt"}"#.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "mock",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("sandbox-allow", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run once".to_string()))
            .await
            .unwrap();

        let (issuing_message_id, approval) = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id,
                    ..
                } = event_rx.recv().await.unwrap()
                {
                    break (issuing_message_id, request_id);
                }
            }
        })
        .await
        .unwrap();
        assert!(!marker.exists());
        input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id,
                request_id: approval.into(),
                decision: ApprovalDecision::AllowOnce,
            })
            .await
            .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let event @ AgentEvent::ToolResult { .. } = event_rx.recv().await.unwrap() {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            AgentEvent::ToolResult {
                status: pluto_engine::agent::ToolStatus::Ok,
                ..
            }
        ));
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "x");

        loop_handle.abort();
    }

    #[tokio::test]
    async fn auto_approved_batch_never_enters_awaiting_approval() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "auto-approve".into(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf automatic"}"#.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let policy = ExecutionPolicy::default().with_approval(ApprovalPolicy::AutoApprove);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "mock",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_policy(workspace.path().to_path_buf(), policy),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("auto-approve", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run automatically".to_string()))
            .await
            .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested { .. } => {
                        panic!("auto-approved calls must not request approval")
                    }
                    event @ AgentEvent::ToolResult { .. } => break event,
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            AgentEvent::ToolResult {
                status: pluto_engine::agent::ToolStatus::Ok,
                ..
            }
        ));
        loop_handle.abort();
    }

    #[tokio::test]
    async fn switching_yolo_policy_mid_session_changes_later_tool_grants() {
        let workspace = tempfile::tempdir().unwrap();
        let tool_call = |id: &str, command: &str| {
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: id.into(),
                    name: "bash".to_string(),
                    args: format!(r#"{{"command":"{command}"}}"#).into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ]
        };
        let provider = ScriptedProvider::new(vec![
            tool_call("ask-first", "printf first"),
            text_turn("first complete"),
            tool_call("auto-second", "printf second"),
            text_turn("second complete"),
            tool_call("ask-third", "printf third"),
            text_turn("third complete"),
        ]);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("yolo-toggle", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("first prompt".to_string()))
            .await
            .unwrap();
        let first_request = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested {
                        issuing_message_id,
                        request_id,
                        calls,
                    } => {
                        assert_eq!(calls[0].id, "ask-first");
                        break (issuing_message_id, request_id);
                    }
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id: first_request.0,
                request_id: first_request.1.into(),
                decision: ApprovalDecision::AllowOnce,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ToolResult { id, status, .. } if id == "ask-first" => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Ok);
                    }
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    AgentEvent::PromptTurnComplete { .. } => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        runner.set_approval_policy(ApprovalPolicy::AutoApprove);
        input_tx
            .send(AgentInput::Prompt("second prompt".to_string()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested { .. } => {
                        panic!("/yolo must suppress a later approval request")
                    }
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    AgentEvent::ToolResult { id, status, .. } if id == "auto-second" => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Ok);
                    }
                    AgentEvent::PromptTurnComplete { .. } => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        runner.set_approval_policy(ApprovalPolicy::Ask);
        input_tx
            .send(AgentInput::Prompt("third prompt".to_string()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested {
                        request_id, calls, ..
                    } => {
                        assert_eq!(request_id, "ask-third");
                        assert_eq!(calls[0].id, "ask-third");
                        break;
                    }
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        loop_handle.abort();
    }

    #[tokio::test]
    async fn denying_missing_sandbox_returns_recoverable_tool_result() {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("denied.txt");
        let provider = ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "sandbox-deny".into(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf x > denied.txt"}"#.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
            text_turn("recovered"),
        ]);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("sandbox-deny", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("deny it".to_string()))
            .await
            .unwrap();

        let (issuing_message_id, approval) = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id,
                    ..
                } = event_rx.recv().await.unwrap()
                {
                    break (issuing_message_id, request_id);
                }
            }
        })
        .await
        .unwrap();
        input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id,
                request_id: approval.into(),
                decision: ApprovalDecision::Deny,
            })
            .await
            .unwrap();

        let mut saw_denied_result = false;
        let mut saw_recovery = false;
        tokio::time::timeout(Duration::from_secs(1), async {
            while !saw_recovery {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ToolResult { output, status, .. } => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Err);
                        assert!(output.contains("user denied host execution"));
                        saw_denied_result = true;
                    }
                    AgentEvent::TextChunk(text) if text == "recovered" => saw_recovery = true,
                    AgentEvent::Error(message) => panic!("denial faulted the turn: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(saw_denied_result);
        assert!(!marker.exists());

        loop_handle.abort();
    }

    #[tokio::test]
    async fn per_call_approval_keeps_sibling_decisions_and_arguments_isolated() {
        let workspace = tempfile::tempdir().unwrap();
        let allowed_marker = workspace.path().join("allowed.txt");
        let denied_marker = workspace.path().join("denied.txt");
        let provider = ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCalls(vec![
                    ToolCall {
                        id: "allow-call".into(),
                        name: "bash".to_string(),
                        args: r#"{"command":"printf allowed > allowed.txt"}"#.into(),
                    },
                    ToolCall {
                        id: "deny-call".into(),
                        name: "bash".to_string(),
                        args: r#"{"command":"printf denied > denied.txt"}"#.into(),
                    },
                ]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
            text_turn("after mixed approval"),
        ]);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("mixed-approval", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run both".to_string()))
            .await
            .unwrap();

        let (issuing_message_id, request_id, calls) =
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::ApprovalRequested {
                            issuing_message_id,
                            request_id,
                            calls,
                        } => {
                            break (issuing_message_id, request_id, calls);
                        }
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].args,
            r#"{"command":"printf allowed > allowed.txt"}"#
        );
        assert_eq!(calls[1].args, r#"{"command":"printf denied > denied.txt"}"#);

        input_tx
            .send(AgentInput::ApprovalCallResolved {
                issuing_message_id,
                request_id: request_id.clone().into(),
                call_id: "allow-call".into(),
                decision: ApprovalDecision::AllowOnce,
            })
            .await
            .unwrap();
        input_tx
            .send(AgentInput::ApprovalCallResolved {
                issuing_message_id,
                request_id: request_id.into(),
                call_id: "deny-call".into(),
                decision: ApprovalDecision::Deny,
            })
            .await
            .unwrap();

        let mut saw_allow = false;
        let mut saw_deny = false;
        tokio::time::timeout(Duration::from_secs(1), async {
            while !(saw_allow && saw_deny) {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ToolResult { id, status, .. } if id == "allow-call" => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Ok);
                        saw_allow = true;
                    }
                    AgentEvent::ToolResult {
                        id, status, output, ..
                    } if id == "deny-call" => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Err);
                        assert!(output.contains("user denied host execution"));
                        saw_deny = true;
                    }
                    AgentEvent::Error(message) => panic!("mixed approval faulted: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(allowed_marker).unwrap(), "allowed");
        assert!(!denied_marker.exists());
        loop_handle.abort();
    }

    #[tokio::test]
    async fn configured_sandbox_runner_does_not_request_approval() {
        let workspace = tempfile::tempdir().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(2), 4_096, Vec::new())
            .unwrap()
            .with_external_runner(
                ExternalRunnerConfig::new(
                    "sh",
                    vec![
                        "-c".to_string(),
                        "IFS= read -r request; printf configured".to_string(),
                    ],
                )
                .unwrap(),
            );
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "sandbox-configured".into(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf retained"}"#.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "mock",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_policy(workspace.path().to_path_buf(), policy),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("sandbox-configured", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run sandboxed".to_string()))
            .await
            .unwrap();

        let mut saw_result = false;
        tokio::time::timeout(Duration::from_secs(1), async {
            while !saw_result {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested { .. } => {
                        panic!("configured sandbox runner unexpectedly requested approval")
                    }
                    AgentEvent::ToolResult { output, status, .. } => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Ok);
                        assert!(output.contains("configured"));
                        saw_result = true;
                    }
                    AgentEvent::Error(message) => panic!("runner execution failed: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        loop_handle.abort();
    }

    #[test]
    fn tool_filter_toml_deserialize_all() {
        let toml = r#"
name = "test"
provider = "mock"
system_prompt = "hi"
tools = "all"

[budget]
max_model_requests = 40
"#;
        let spec: AgentSpec = toml::from_str(toml).unwrap();
        assert_eq!(spec.tools, ToolFilter::All);
        assert_eq!(spec.budget.max_model_requests.get(), 40);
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
            ToolFilter::subset(["read_file", "bash"]).unwrap()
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
        assert_eq!(spec.budget, PromptTurnBudget::default());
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
                        ..Default::default()
                    }),
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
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
            if matches!(event, AgentEvent::PromptTurnComplete { .. }) {
                break;
            }
        }

        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextChunk(_))));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::PromptTurnComplete { .. }))
        );
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);
        let history = runner.history(&session_id).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(matches!(history[0].role, Role::User));
        assert_eq!(history[0].content, "hi");
        assert!(matches!(history[1].role, Role::Assistant));
        assert_eq!(history[1].content, "hello");

        loop_handle.abort();
    }

    /// Reasoning with no reply, ending cleanly (`Done { EndTurn }`): the turn
    /// surfaces a muted `Notice`, never a `PromptTurnComplete` that would read as a
    /// real answer.
    #[tokio::test]
    async fn reasoning_only_with_end_turn_emits_a_notice() {
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ReasoningChunk("thinking…".into()),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
        let session_id = "test-notice".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();

        let mut events = vec![];
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            events.push(event.clone());
            if matches!(
                event,
                AgentEvent::PromptTurnComplete { .. }
                    | AgentEvent::Notice(_)
                    | AgentEvent::Error(_)
            ) {
                break;
            }
        }

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::ReasoningChunk(_))),
            "reasoning should have streamed: {events:?}"
        );
        let notices: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Notice(message) => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            vec!["the model request ended without a reply"],
            "events: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. })),
            "an empty turn must not complete as if it answered"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_)))
        );
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);
        // Reasoning is provider context even when the visible answer is empty.
        let history = runner.history(&session_id).await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].reasoning.as_deref(), Some("thinking…"));

        loop_handle.abort();
    }

    /// The provider closes the stream without ever sending `Done`: a failure.
    /// An empty live region is byte-identical to a hung UI, so this must read
    /// as an error rather than passing as a normal completion.
    #[tokio::test]
    async fn stream_closing_without_done_is_an_error() {
        let provider = MockProvider::new(
            "mock",
            vec![StreamEvent::ReasoningChunk("thinking…".into())],
            // No `Done` — `hold_open` is false, so the stream just ends.
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
        let session_id = "test-no-done".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();

        let mut events = vec![];
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            events.push(event.clone());
            if matches!(
                event,
                AgentEvent::PromptTurnComplete { .. }
                    | AgentEvent::Notice(_)
                    | AgentEvent::Error(_)
            ) {
                break;
            }
        }

        let errors: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Error(message) => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            errors,
            vec!["stream ended without a reply"],
            "events: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_)))
        );
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        loop_handle.abort();
    }

    /// A turn that produced normal text and ended cleanly stays completely
    /// silent beyond `PromptTurnComplete`: neither a notice nor an error.
    #[tokio::test]
    async fn a_text_reply_emits_neither_notice_nor_error() {
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::TextChunk("an answer".into()),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: Some(TokenUsage {
                        input_tokens: 1,
                        output_tokens: 1,
                        ..Default::default()
                    }),
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
        let session_id = "test-text-reply".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();

        let mut events = vec![];
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            events.push(event.clone());
            if matches!(
                event,
                AgentEvent::PromptTurnComplete { .. }
                    | AgentEvent::Notice(_)
                    | AgentEvent::Error(_)
            ) {
                break;
            }
        }

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(_)))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_)))
        );
        // The reply is recorded.
        let history = runner.history(&session_id).await.unwrap();
        assert_eq!(history.len(), 2);

        loop_handle.abort();
    }

    /// Drives a scripted two-model-request turn to a terminal event and returns
    /// everything it saw. The tool model-request means several events precede the
    /// end, so tests read the whole sequence rather than the last event.
    async fn run_scripted_turn(
        turns: Vec<Vec<StreamEvent>>,
        tool: Arc<dyn Tool>,
        session_id: &str,
    ) -> (Arc<AgentRunner>, Vec<AgentEvent>) {
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            Arc::new(ScriptedProvider::new(turns)),
            vec![tool],
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.to_string();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();

        let mut events = vec![];
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            events.push(event.clone());
            if matches!(
                event,
                AgentEvent::PromptTurnComplete { .. }
                    | AgentEvent::Notice(_)
                    | AgentEvent::Error(_)
            ) {
                break;
            }
        }

        loop_handle.abort();
        (runner, events)
    }

    fn notices(events: &[AgentEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Notice(message) => Some(message.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A large generated file must be visible before its complete tool-call
    /// JSON arrives. Drive the production runner boundary rather than asserting
    /// the parser's struct: the UI only receives this liveness event if the
    /// runner forwards it ahead of the real `ToolStarted` lifecycle.
    #[tokio::test]
    async fn file_tool_draft_is_forwarded_before_execution_starts() {
        let (_runner, events) = run_scripted_turn(
            vec![
                vec![
                    StreamEvent::ToolCallDraft(ToolCallDraft {
                        index: 0,
                        name: "write_file".into(),
                        args_bytes: 4096,
                    }),
                    StreamEvent::ToolCalls(vec![ToolCall {
                        id: "write-draft".into(),
                        name: "write_file".into(),
                        args: r#"{"absolute_path":"src/app.html","content":"<main/>"}"#.into(),
                    }]),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::TextChunk("done".into()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ],
            Arc::new(MockTool::success("write_file", "written")),
            "file-tool-draft",
        )
        .await;

        let preparing = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    // The size travels with the draft, so a frontend meter has
                    // something to show before the call is dispatched. The
                    // runner must forward it rather than re-deriving one.
                    AgentEvent::ToolCallPreparing {
                        name,
                        args_bytes: 4096,
                    } if name == "write_file"
                )
            })
            .unwrap_or_else(|| panic!("missing file preparation event: {events:?}"));
        let started = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentEvent::ToolStarted { id, name, .. }
                        if id == "write-draft" && name == "write_file"
                )
            })
            .unwrap_or_else(|| panic!("missing tool start: {events:?}"));

        assert!(
            preparing < started,
            "preparation must precede real execution: {events:?}"
        );
    }

    /// A draft is liveness only. If the provider ends without a completed
    /// `ToolCalls` event, it must not reach either approval or execution.
    #[tokio::test]
    async fn incomplete_file_tool_draft_never_starts_a_tool() {
        let (_runner, events) = run_scripted_turn(
            vec![vec![
                StreamEvent::ToolCallDraft(ToolCallDraft {
                    index: 0,
                    name: "write_file".into(),
                    args_bytes: 12,
                }),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: None,
                },
            ]],
            Arc::new(MockTool::success("write_file", "must not run")),
            "incomplete-file-tool-draft",
        )
        .await;

        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::ToolCallPreparing {
                    name,
                    args_bytes: 12,
                } if name == "write_file"
            )),
            "draft was not forwarded: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AgentEvent::ToolStarted { .. }
                    | AgentEvent::ToolResult { .. }
                    | AgentEvent::ApprovalRequested { .. }
            )),
            "an incomplete draft was treated as a tool call: {events:?}"
        );
    }

    /// A turn that dispatches tools and then closes on reasoning alone. Tool
    /// activity is not evidence of a reply — the cemented tool
    /// rails sit above a turn that silently ended, which reads as one still
    /// thinking, so the empty final response gets the same notice a
    /// first-call empty reply gets.
    #[tokio::test]
    async fn tool_call_then_reasoning_only_reply_emits_a_notice() {
        let (runner, events) = run_scripted_turn(
            vec![
                vec![
                    StreamEvent::ToolCalls(vec![ToolCall {
                        id: "call-1".into(),
                        name: "probe".to_string(),
                        args: "{}".into(),
                    }]),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::ReasoningChunk("thinking…".into()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ],
            Arc::new(MockTool::success("probe", "tool output")),
            "test-tools-then-no-reply",
        )
        .await;

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolStarted { .. })),
            "events: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::ToolResult {
                    status: pluto_engine::agent::ToolStatus::Ok,
                    ..
                }
            )),
            "events: {events:?}"
        );
        assert_eq!(
            notices(&events),
            vec!["the model request ended without a reply"],
            "events: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. })),
            "an empty turn must not complete as if it answered: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_)))
        );
        assert_eq!(
            runner.state("test-tools-then-no-reply").await.unwrap(),
            AgentState::Idle
        );

        // The tool model-request stays on file.
        let history = runner.history("test-tools-then-no-reply").await.unwrap();
        assert!(
            history
                .iter()
                .any(|message| message.content.contains("tool output")),
            "history: {history:?}"
        );
        // The reasoning-only tail *is* recorded, carrying the reasoning and
        // nothing else. It is the only trace of why a turn ended without a
        // reply, and reading it back is how such a session gets diagnosed;
        // `save_assistant_turn` therefore skips a completion only when its
        // reasoning is empty too. An assistant message empty of all three is
        // what must never appear.
        let tail = history
            .last()
            .expect("the reasoning-only completion is on file");
        assert!(matches!(tail.role, Role::Assistant));
        assert!(tail.content.trim().is_empty());
        assert!(tail.tool_calls.is_empty());
        assert_eq!(tail.reasoning.as_deref(), Some("thinking…"));
        assert!(
            !history.iter().any(|message| {
                matches!(message.role, Role::Assistant)
                    && message.content.trim().is_empty()
                    && message.tool_calls.is_empty()
                    && message.reasoning.is_none()
            }),
            "history: {history:?}"
        );
    }

    /// The same shape, but the final response was cut off by the token budget
    /// rather than ending cleanly: real, not a crash, and named as such.
    #[tokio::test]
    async fn tool_call_then_truncated_empty_reply_says_it_was_truncated() {
        let (runner, events) = run_scripted_turn(
            vec![
                vec![
                    StreamEvent::ToolCalls(vec![ToolCall {
                        id: "call-1".into(),
                        name: "probe".to_string(),
                        args: "{}".into(),
                    }]),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::MaxTokens,
                    usage: None,
                }],
            ],
            Arc::new(MockTool::failure("probe", "boom")),
            "test-tools-then-truncated",
        )
        .await;

        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::ToolResult {
                    status: pluto_engine::agent::ToolStatus::Err,
                    ..
                }
            )),
            "events: {events:?}"
        );
        assert_eq!(
            notices(&events),
            vec!["reply truncated"],
            "events: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. }))
        );
        assert_eq!(
            runner.state("test-tools-then-truncated").await.unwrap(),
            AgentState::Idle
        );
    }

    /// The healthy shape this fix must leave alone: tools, then a real answer.
    #[tokio::test]
    async fn tool_call_then_text_reply_completes_silently() {
        let (runner, events) = run_scripted_turn(
            vec![
                vec![
                    StreamEvent::ToolCalls(vec![ToolCall {
                        id: "call-1".into(),
                        name: "probe".to_string(),
                        args: "{}".into(),
                    }]),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::TextChunk("an answer".into()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ],
            Arc::new(MockTool::success("probe", "tool output")),
            "test-tools-then-text",
        )
        .await;

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. })),
            "events: {events:?}"
        );
        assert!(notices(&events).is_empty(), "events: {events:?}");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_)))
        );
        let history = runner.history("test-tools-then-text").await.unwrap();
        assert!(
            history
                .iter()
                .any(|message| message.content.contains("an answer")),
            "history: {history:?}"
        );
    }

    /// Cancel during AwaitingLlm saves partial text and returns to Idle.
    #[tokio::test]
    async fn cancel_during_awaiting_llm() {
        let provider = MockProvider::blocking(
            "mock",
            vec![
                StreamEvent::TextChunk("partial".into()),
                // No Done event — the stream will be cancelled.
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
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

        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);
        let history = runner.history(&session_id).await.unwrap();
        assert!(history.iter().any(|message| message.content == "partial"));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::PromptTurnCancelled))
        );

        loop_handle.abort();
    }

    /// Runtime shutdown is stronger than turn cancellation: it preserves the
    /// partial assistant response, restores a recoverable idle state, and
    /// terminates the actor instead of leaving it parked on its input channel.
    #[tokio::test]
    async fn shutdown_cancels_in_flight_llm_and_joins_actor() {
        let provider = MockProvider::blocking(
            "mock",
            vec![StreamEvent::TextChunk("partial before shutdown".into())],
        );
        let (runner, _input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
        let session_id = "test-shutdown".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        runner.prompt("hi".into()).await.unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            loop {
                match event_rx.recv().await.expect("event channel closed") {
                    AgentEvent::ContextSnapshot(_) => continue,
                    event @ AgentEvent::TextChunk(_) => break event,
                    other => panic!("unexpected event before partial response: {other:?}"),
                }
            }
        })
        .await
        .expect("partial response did not arrive");
        assert!(matches!(event, AgentEvent::TextChunk(_)));

        runner.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_millis(500), loop_handle)
            .await
            .expect("actor did not terminate after shutdown")
            .expect("actor task panicked")
            .expect("actor loop failed");

        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);
        let history = runner.history(&session_id).await.unwrap();
        assert!(
            history
                .iter()
                .any(|message| message.content == "partial before shutdown")
        );
    }

    #[tokio::test]
    async fn shutdown_terminates_an_idle_actor() {
        let provider = MockProvider::new("mock", vec![]);
        let (runner, _input_tx, input_rx, _event_rx) = build_mock_runner(provider, vec![]).await;
        let runner_clone = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { runner_clone.run_loop("idle-shutdown", input_rx).await });

        runner.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_millis(500), loop_handle)
            .await
            .expect("idle actor did not terminate after shutdown")
            .expect("actor task panicked")
            .expect("actor loop failed");
    }

    /// At the actor-loop level: a `Prompt` sent while
    /// `CancelRequested` is still in flight (the engine has not yet reached
    /// `Idle`/emitted `PromptTurnCancelled`) must be dropped, not silently start a
    /// second turn interleaved with the first's teardown. This is the engine
    /// half of the UI's `Busy -> Cancelling -> Idle` contract: the UI relies
    /// on `transition`'s `AwaitingLlm` arm actually dropping a stray `Prompt`
    /// (rather than queuing/starting it) to justify locking the composer
    /// instead of queuing the new text itself.
    #[tokio::test]
    async fn prompt_during_cancellation_window_is_dropped_not_started() {
        let provider = MockProvider::blocking(
            "mock",
            vec![
                StreamEvent::TextChunk("partial".into()),
                // No Done event — the stream only ends via cancellation.
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, vec![]).await;
        let session_id = "test-cancel-then-prompt".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();
        wait_until_event(&mut event_rx, "the partial reply", |event| {
            matches!(event, AgentEvent::TextChunk(_))
        })
        .await;

        // Back-to-back on the same channel, no gap: CancelRequested, then a
        // new Prompt, before the engine has reported
        // LlmCancelled/PromptTurnCancelled.
        input_tx.send(AgentInput::CancelRequested).await.unwrap();
        input_tx
            .send(AgentInput::Prompt("new request".into()))
            .await
            .unwrap();

        let mut events = wait_until_event(&mut event_rx, "the cancellation", |event| {
            matches!(event, AgentEvent::PromptTurnCancelled)
        })
        .await;

        // The engine settles at Idle — not mid-way through a second turn it
        // silently started for the dropped prompt.
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        // Shutdown queues behind anything the prompt left, so the join settles it.
        runner.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), loop_handle)
            .await
            .expect("actor did not stop after shutdown")
            .expect("actor task panicked")
            .expect("actor loop failed");
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }

        // Exactly one PromptTurnCancelled: the dropped prompt did not trigger a
        // second cancellation or a phantom completion.
        let cancelled_count = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::PromptTurnCancelled))
            .count();
        assert_eq!(cancelled_count, 1);

        // The dropped prompt was never recorded — `record_prompt` only runs
        // for a Prompt the FSM actually accepts (Idle/Faulted), and this one
        // arrived in AwaitingLlm.
        let history = runner.history(&session_id).await.unwrap();
        assert!(history.iter().any(|message| message.content == "partial"));
        assert!(
            !history
                .iter()
                .any(|message| message.content == "new request")
        );
    }

    /// Returns every event up to and including the first that `matches`.
    async fn wait_until_event(
        event_rx: &mut mpsc::Receiver<AgentEvent>,
        what: &str,
        matches: impl Fn(&AgentEvent) -> bool,
    ) -> Vec<AgentEvent> {
        let mut seen = Vec::new();
        let found = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = event_rx.recv().await.expect("event channel closed");
                let found = matches(&event);
                seen.push(event);
                if found {
                    break;
                }
            }
        })
        .await;
        assert!(found.is_ok(), "timed out waiting for {what}; saw {seen:?}");
        seen
    }

    /// Faulted recovery: a Prompt after Faulted returns to AwaitingLlm.
    #[tokio::test]
    async fn faulted_recovery() {
        // A 400 is not retryable, so the turn faults at once. A transport
        // error would be retried first and not reach `Faulted` in time.
        let provider = MultiTurnProvider::new(
            "mock",
            vec![
                vec![StreamEvent::Error(ProviderError::Rejected {
                    provider: "mock".to_string(),
                    status: 400,
                    message: "bad request".to_string(),
                    hint: String::new(),
                })],
                vec![
                    StreamEvent::TextChunk("recovered".into()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "mock",
            Arc::new(provider),
            vec![],
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;
        let session_id = "test-faulted".to_string();

        let runner_clone = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { runner_clone.run_loop(&sid, input_rx).await });

        // First message triggers a stream error → Faulted.
        input_tx
            .send(AgentInput::Prompt("hi".into()))
            .await
            .unwrap();
        wait_until_event(&mut event_rx, "the fault", |event| {
            matches!(event, AgentEvent::Error(_))
        })
        .await;
        let faulted = runner.state(&session_id).await.unwrap();
        assert!(matches!(faulted, AgentState::Faulted(_)), "{faulted:?}");

        // Second message should recover: Faulted + Prompt → AwaitingLlm.
        input_tx
            .send(AgentInput::Prompt("retry".into()))
            .await
            .unwrap();

        wait_until_event(&mut event_rx, "the recovered reply", |event| {
            matches!(event, AgentEvent::PromptTurnComplete { .. })
        })
        .await;
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        loop_handle.abort();
    }

    /// Unknown ToolCompleted ID is dropped (state unchanged).
    #[tokio::test]
    async fn unknown_tool_id_dropped() {
        let (runner, input_tx, input_rx, _event_rx) =
            build_mock_runner(MockProvider::new("mock", vec![]), vec![]).await;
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

        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        loop_handle.abort();
    }

    /// Round-trip exhaustion is a controlled stop, not a fault: the session
    /// lands in `Idle` with a typed `BudgetExhausted` event and no
    /// `AgentEvent::Error`, because nothing went wrong — the prompt turn simply
    /// used its allowance.
    #[tokio::test]
    async fn model_request_exhaustion_stops_the_prompt_turn_in_idle() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.add(Arc::new(LoopingProvider {
            call_number: AtomicUsize::new(0),
        }));
        let mut tools: ToolRegistry = Registry::new();
        tools.add(Arc::new(DelayedTool {
            name: "repeat",
            delay: Duration::ZERO,
        }));
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tools,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(AgentSpec {
                name: "limited".to_string(),
                provider: "looping".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: model_request_budget(2),
                max_history_bytes: None,
            }),
        ));
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("model requests", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("loop".to_string()))
            .await
            .unwrap();
        let (kind, limit, usage) = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::BudgetExhausted { kind, limit, usage } => {
                        break (kind, limit, usage);
                    }
                    // Exhaustion is not an error, so one arriving here is a
                    // regression rather than an alternative spelling of the
                    // same outcome.
                    AgentEvent::Error(message) => {
                        panic!("budget exhaustion must not surface as an error: {message}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the prompt turn must stop on its own");

        assert_eq!(kind, BudgetKind::ModelRequests);
        assert_eq!(limit, 2);
        // Exactly the configured number of provider requests were sent — the
        // third was never dispatched.
        assert_eq!(usage.model_requests, 2);
        assert!(
            usage.tool_calls > 0,
            "the looping provider dispatches a tool per model request"
        );
        assert_eq!(
            runner.state("model requests").await.unwrap(),
            AgentState::Idle,
            "an exhausted budget returns the session to Idle, ready for a follow-up prompt"
        );
        loop_handle.abort();
    }

    /// A provider whose response to each successive `stream()` call is drawn
    /// from a pre-scripted queue, one entry per call. Lets a single test drive
    /// several distinct prompt turns (e.g. "loop forever" then "answer once")
    /// through the same session, which `MockProvider` (single fixed script,
    /// consumed once) and `LoopingProvider` (same behavior forever) can't do.
    #[derive(Debug)]
    struct ScriptedProvider {
        scripts: Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
        histories: Mutex<Vec<Vec<Message>>>,
        tool_sets: Mutex<Vec<Vec<serde_json::Value>>>,
    }

    impl ScriptedProvider {
        fn new(scripts: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                scripts: Mutex::new(scripts.into_iter().collect()),
                histories: Mutex::new(Vec::new()),
                tool_sets: Mutex::new(Vec::new()),
            }
        }

        fn histories(&self) -> Vec<Vec<Message>> {
            self.histories.lock().unwrap().clone()
        }

        fn tool_sets(&self) -> Vec<Vec<serde_json::Value>> {
            self.tool_sets.lock().unwrap().clone()
        }
    }

    impl Named for ScriptedProvider {
        fn name(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl LlmProvider for ScriptedProvider {
        async fn stream(
            &self,
            history: &[Message],
            tools: &[serde_json::Value],
            _options: LlmRequestOptions,
        ) -> std::result::Result<TokenStream, ProviderError> {
            // Once the script is exhausted, keep answering with a plain
            // end-turn so a test that over-sends prompts fails loudly on an
            // assertion instead of hanging forever waiting on a dead stream.
            self.histories.lock().unwrap().push(history.to_vec());
            self.tool_sets.lock().unwrap().push(tools.to_vec());
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_else(|| {
                vec![StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: None,
                }]
            });
            Ok(Box::pin(stream! {
                for event in events {
                    yield Ok(event);
                }
            }))
        }
    }

    /// Loops with tool calls for its first `threshold` invocations (to drive
    /// a prompt turn past a small model-request budget), then answers plainly forever
    /// after — so one long-lived `run_loop` actor can be driven through a
    /// fault and a subsequent, genuinely-answerable recovery prompt without
    /// restarting the actor or swapping providers mid-session.
    #[derive(Debug)]
    struct FaultThenRecoverProvider {
        call_number: AtomicUsize,
        threshold: usize,
    }

    #[async_trait]
    impl LlmProvider for FaultThenRecoverProvider {
        async fn stream(
            &self,
            _history: &[Message],
            _tools: &[serde_json::Value],
            _options: LlmRequestOptions,
        ) -> std::result::Result<TokenStream, ProviderError> {
            let number = self.call_number.fetch_add(1, Ordering::Relaxed);
            if number < self.threshold {
                Ok(Box::pin(stream! {
                    yield Ok(StreamEvent::ToolCalls(vec![ToolCall {
                        id: format!("call-{number}").into(),
                        name: "repeat".to_string(),
                        args: "{}".into(),
                    }]));
                    yield Ok(StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    });
                }))
            } else {
                Ok(Box::pin(stream! {
                    yield Ok(StreamEvent::TextChunk("recovered".to_string()));
                    yield Ok(StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    });
                }))
            }
        }
    }

    impl Named for FaultThenRecoverProvider {
        fn name(&self) -> &'static str {
            "fault-then-recover"
        }
    }

    fn text_turn(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextChunk(text.to_string()),
            StreamEvent::Done {
                stop_reason: pluto_engine::providers::StopReason::EndTurn,
                usage: None,
            },
        ]
    }

    /// Two bash calls in sequence, approving the first for the session, with
    /// the second command chosen by the caller.
    ///
    /// Returns whether the second call prompted again, plus its tool status.
    /// Driving the real loop rather than `resolve_grant` is the point: the
    /// unit tests prove the rule matches, this proves the runner records the
    /// rule from the call it approved and consults it on the next turn.
    async fn second_call_after_allow_session(
        first_command: &str,
        second_command: &str,
    ) -> (bool, Option<pluto_engine::agent::ToolStatus>) {
        let workspace = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "session-first".into(),
                    name: "bash".to_string(),
                    args: format!(r#"{{"command":"{first_command}"}}"#).into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "session-second".into(),
                    name: "bash".to_string(),
                    args: format!(r#"{{"command":"{second_command}"}}"#).into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        ]);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_policy(
                workspace.path().to_path_buf(),
                ExecutionPolicy::default(),
            ),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("session-grant", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run twice".to_string()))
            .await
            .unwrap();

        let (issuing_message_id, request_id) =
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::ApprovalRequested {
                            issuing_message_id,
                            request_id,
                            ..
                        } => break (issuing_message_id, request_id),
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
        input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id,
                request_id: request_id.into(),
                decision: ApprovalDecision::AllowSession,
            })
            .await
            .unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested { .. } => break (true, None),
                    AgentEvent::ToolResult { id, status, .. } if id == "session-second" => {
                        break (false, Some(status));
                    }
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        loop_handle.abort();
        outcome
    }

    #[tokio::test]
    async fn allowing_for_session_suppresses_a_repeat_of_the_same_command() {
        let (prompted_again, status) =
            second_call_after_allow_session("printf first", "printf first").await;

        assert!(
            !prompted_again,
            "the session grant must cover the command it was granted for"
        );
        assert_eq!(status, Some(pluto_engine::agent::ToolStatus::Ok));
    }

    /// The grant is for a command, not for the `bash` tool. Before rule-based
    /// grants, approving `printf first` for the session silently authorized
    /// every later `bash` call in the run, whatever it ran.
    #[tokio::test]
    async fn a_session_grant_does_not_cover_a_different_command() {
        let (prompted_again, _) =
            second_call_after_allow_session("printf first", "printf second").await;

        assert!(
            prompted_again,
            "a command the user never approved must still ask"
        );
    }

    /// The rule must be built from the call that was actually approved.
    ///
    /// The other tests in this group all approve `printf first`, so a runner
    /// that recorded some *fixed* key would pass every one of them. Here the
    /// approved command is different, and the second call only escapes a
    /// prompt if the rule carries this call's own argv.
    #[tokio::test]
    async fn the_recorded_rule_comes_from_the_call_that_was_approved() {
        let (prompted_again, status) =
            second_call_after_allow_session("printf alpha", "printf alpha beta").await;

        assert!(
            !prompted_again,
            "the rule must be keyed on the approved call, not on a fixed key"
        );
        assert_eq!(status, Some(pluto_engine::agent::ToolStatus::Ok));
    }

    /// One bash call, approved with `decision`, against a caller-supplied
    /// store and workspace. Returns after the call's result lands.
    async fn approve_one_call(
        store: Arc<History>,
        workspace: &std::path::Path,
        session_id: &'static str,
        command: &str,
        decision: ApprovalDecision,
    ) {
        let provider = ScriptedProvider::new(vec![vec![
            StreamEvent::ToolCalls(vec![ToolCall {
                id: "only".into(),
                name: "bash".to_string(),
                args: format!(r#"{{"command":"{command}"}}"#).into(),
            }]),
            StreamEvent::Done {
                stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                usage: None,
            },
        ]]);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_store(
            "scripted",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_policy(workspace.to_path_buf(), ExecutionPolicy::default()),
            store,
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop(session_id, input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run it".to_string()))
            .await
            .unwrap();

        let (issuing_message_id, request_id) =
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::ApprovalRequested {
                            issuing_message_id,
                            request_id,
                            ..
                        } => break (issuing_message_id, request_id),
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
        input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id,
                request_id: request_id.into(),
                decision,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let AgentEvent::ToolResult { id, .. } = event_rx.recv().await.unwrap()
                    && id == "only"
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        loop_handle.abort();
    }

    /// A workspace grant is honored by a *different runner* built later over
    /// the same database — the first one is gone before the second reads it.
    ///
    /// This is the engine's half of the restart claim: it proves the grant is
    /// durable and that `run_loop` loads it before accepting a prompt. It is
    /// not the whole claim, which needs a second Pluto process and belongs
    /// with the frontend that owns startup.
    #[tokio::test]
    async fn a_workspace_grant_is_honored_by_a_later_runner_over_the_same_store() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");

        let first = Arc::new(History::connect(&path).await.unwrap());
        approve_one_call(
            first,
            workspace.path(),
            "grant-writer",
            "printf durable",
            ApprovalDecision::AllowWorkspace,
        )
        .await;

        // A second History over the same file: nothing from the first runner
        // is in memory any more.
        let second = Arc::new(History::connect(&path).await.unwrap());
        let provider = ScriptedProvider::new(vec![vec![
            StreamEvent::ToolCalls(vec![ToolCall {
                id: "after-restart".into(),
                name: "bash".to_string(),
                args: r#"{"command":"printf durable"}"#.into(),
            }]),
            StreamEvent::Done {
                stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                usage: None,
            },
        ]]);
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_store(
            "scripted",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_policy(
                workspace.path().to_path_buf(),
                ExecutionPolicy::default(),
            ),
            second,
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("after-restart", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run it again".to_string()))
            .await
            .unwrap();

        let prompted_again = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ApprovalRequested { .. } => break true,
                    AgentEvent::ToolResult { id, .. } if id == "after-restart" => break false,
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        loop_handle.abort();

        assert!(
            !prompted_again,
            "a workspace grant must outlive the runner that recorded it"
        );
    }

    /// The session scope is the one users already reach for, and it must not
    /// have quietly gained a longer life.
    #[tokio::test]
    async fn a_session_grant_does_not_outlive_its_runner() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");

        let first = Arc::new(History::connect(&path).await.unwrap());
        approve_one_call(
            first,
            workspace.path(),
            "session-writer",
            "printf ephemeral",
            ApprovalDecision::AllowSession,
        )
        .await;

        let second = History::connect(&path).await.unwrap();
        let stored = second
            .load_grants(
                &pluto_engine::history::WorkspaceKey::new(workspace.path()),
                std::time::SystemTime::now(),
            )
            .await
            .unwrap();

        assert!(
            stored.is_empty(),
            "a session grant must never reach storage: {stored:?}"
        );
    }

    /// A chained command keeps the approved prefix and carries a payload the
    /// user never saw. It must not inherit the prefix's grant.
    #[tokio::test]
    async fn a_session_grant_does_not_cover_a_command_chained_onto_it() {
        let (prompted_again, _) =
            second_call_after_allow_session("printf first", "printf first && printf extra").await;

        assert!(
            prompted_again,
            "a chained command must not inherit the approved prefix's grant"
        );
    }

    /// The budget is per-prompt-turn, not session-lifetime: several sequential
    /// prompts, each far under the limit, must all succeed. The tracker has
    /// this property by construction — it is rebuilt on every accepted prompt.
    #[tokio::test]
    async fn multi_prompt_budget_is_per_prompt_turn_not_session_lifetime() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        // A two-model-request budget; five prompts each take exactly one.
        // Session-lifetime accounting would exhaust the budget on the third
        // prompt; per-prompt-turn accounting must let all five through.
        let scripts = (0..5).map(|i| text_turn(&format!("reply {i}"))).collect();
        providers.add(Arc::new(ScriptedProvider::new(scripts)));
        let mut tools: ToolRegistry = Registry::new();
        tools.add(Arc::new(DelayedTool {
            name: "repeat",
            delay: Duration::ZERO,
        }));
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tools,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(AgentSpec {
                name: "limited".to_string(),
                provider: "scripted".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: model_request_budget(2),
                max_history_bytes: None,
            }),
        ));
        let session_id = "multi-prompt".to_string();
        let loop_runner = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { loop_runner.run_loop(&sid, input_rx).await });

        for i in 0..5 {
            input_tx
                .send(AgentInput::Prompt(format!("prompt {i}")))
                .await
                .unwrap();
            // Drain events until this turn's Idle-returning completion.
            let settled = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::Error(message) => panic!("unexpected fault: {message}"),
                        AgentEvent::PromptTurnComplete { .. } => break,
                        _ => {}
                    }
                }
            })
            .await;
            assert!(settled.is_ok(), "prompt {i} did not settle in time");
            assert_eq!(
                runner.state(&session_id).await.unwrap(),
                AgentState::Idle,
                "prompt {i} left the session in an unexpected state"
            );
        }

        loop_handle.abort();
    }

    /// A prompt turn stopped by its budget can be continued by a follow-up
    /// prompt, which gets an entirely fresh budget.
    ///
    /// This is the continuation contract: the engine never resumes stopped work
    /// on its own, but a new prompt must not inherit the spent budget either.
    #[tokio::test]
    async fn a_follow_up_prompt_gets_a_fresh_budget() {
        // One long-lived actor, one `run_loop` invocation, so the tracker is
        // the exact in-process state under test — not reset for free by
        // spawning a new task. The budget allows 2 model requests and the
        // provider loops with tool calls for its first 2 stream() calls,
        // guaranteeing exhaustion on the first prompt; every call after that
        // answers plainly, so the second prompt only succeeds if the loop
        // actually built it a fresh tracker.
        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.add(Arc::new(FaultThenRecoverProvider {
            call_number: AtomicUsize::new(0),
            threshold: 2,
        }));
        let mut tools: ToolRegistry = Registry::new();
        tools.add(Arc::new(DelayedTool {
            name: "repeat",
            delay: Duration::ZERO,
        }));
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tools,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(AgentSpec {
                name: "limited".to_string(),
                provider: "fault-then-recover".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: model_request_budget(2),
                max_history_bytes: None,
            }),
        ));
        let session_id = "recovers".to_string();
        let loop_runner = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { loop_runner.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("loop forever".to_string()))
            .await
            .unwrap();
        let exhausted = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let AgentEvent::BudgetExhausted { kind, .. } = event_rx.recv().await.unwrap() {
                    break kind;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(exhausted, BudgetKind::ModelRequests);
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        // Same actor, same input channel: a follow-up prompt continuing the
        // stopped session.
        input_tx
            .send(AgentInput::Prompt("try again".to_string()))
            .await
            .unwrap();
        let recovered = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::BudgetExhausted { .. } => {
                        panic!("the follow-up prompt inherited a spent budget")
                    }
                    AgentEvent::Error(message) => panic!("failed on continuation: {message}"),
                    AgentEvent::PromptTurnComplete { .. } => break,
                    _ => {}
                }
            }
        })
        .await;
        assert!(recovered.is_ok(), "follow-up prompt did not settle in time");
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        loop_handle.abort();
    }

    /// A single prompt turn that genuinely exceeds its model-request budget still
    /// stops. This is the safety-limit half of the per-prompt-turn reset: the
    /// tracker is rebuilt once, at the accepted prompt, and never again inside
    /// the same prompt turn just because model requests keep accumulating.
    #[tokio::test]
    async fn a_single_prompt_turn_exceeding_its_budget_still_stops() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.add(Arc::new(LoopingProvider {
            call_number: AtomicUsize::new(0),
        }));
        let mut tools: ToolRegistry = Registry::new();
        tools.add(Arc::new(DelayedTool {
            name: "repeat",
            delay: Duration::ZERO,
        }));
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tools,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(AgentSpec {
                name: "limited".to_string(),
                provider: "looping".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: model_request_budget(3),
                max_history_bytes: None,
            }),
        ));
        let session_id = "single-op-overflow".to_string();
        let loop_runner = Arc::clone(&runner);
        let sid = session_id.clone();
        let loop_handle = tokio::spawn(async move { loop_runner.run_loop(&sid, input_rx).await });

        input_tx
            .send(AgentInput::Prompt("loop forever".to_string()))
            .await
            .unwrap();
        let (kind, limit, usage) = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let AgentEvent::BudgetExhausted { kind, limit, usage } =
                    event_rx.recv().await.unwrap()
                {
                    break (kind, limit, usage);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(kind, BudgetKind::ModelRequests);
        assert_eq!(limit, 3);
        assert_eq!(usage.model_requests, 3);
        assert_eq!(runner.state(&session_id).await.unwrap(), AgentState::Idle);

        loop_handle.abort();
    }

    /// Concurrent tool completion (two ToolCompleted in a row).
    ///
    /// Scripted rather than single-shot: the tool batch is one model-request, and
    /// the turn only reaches `PromptTurnComplete` if the *second* call answers. A
    /// single-shot `MockProvider` returns an empty stream there, which is a
    /// provider that closed without `Done` — an error, not a completion.
    #[tokio::test]
    async fn concurrent_tool_completion() {
        let provider = ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCalls(vec![
                    ToolCall {
                        id: "a".into(),
                        name: "slow-a".to_string(),
                        args: "{}".into(),
                    },
                    ToolCall {
                        id: "b".into(),
                        name: "slow-b".to_string(),
                        args: "{}".into(),
                    },
                ]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
            vec![
                StreamEvent::TextChunk("both ran".into()),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::EndTurn,
                    usage: None,
                },
            ],
        ]);
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(DelayedTool {
                name: "slow-a",
                delay: Duration::from_millis(100),
            }),
            Arc::new(DelayedTool {
                name: "slow-b",
                delay: Duration::from_millis(100),
            }),
        ];
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            Arc::new(provider),
            tools,
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("concurrent", input_rx).await });
        let started_at = Instant::now();
        input_tx
            .send(AgentInput::Prompt("run both".to_string()))
            .await
            .unwrap();

        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = event_rx.recv().await.unwrap();
                let complete = matches!(event, AgentEvent::PromptTurnComplete { .. });
                events.push(event);
                if complete {
                    break;
                }
            }
        })
        .await
        .unwrap();

        let first_result = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ToolResult { .. }))
            .unwrap();
        assert_eq!(
            events[..first_result]
                .iter()
                .filter(|event| matches!(event, AgentEvent::ToolStarted { .. }))
                .count(),
            2
        );
        assert!(started_at.elapsed() < Duration::from_millis(190));
        assert_eq!(runner.state("concurrent").await.unwrap(), AgentState::Idle);
        loop_handle.abort();
    }

    #[tokio::test]
    async fn steers_wait_for_the_tool_batch_and_enter_history_separately_in_order() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "read".into(),
                    name: "slow-read".to_string(),
                    args: "{}".into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
            text_turn("steered answer"),
        ]));
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            provider.clone(),
            vec![Arc::new(DelayedTool {
                name: "slow-read",
                delay: Duration::from_millis(100),
            })],
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("steer-order", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("initial".to_string()))
            .await
            .unwrap();
        loop {
            if matches!(
                event_rx.recv().await.unwrap(),
                AgentEvent::ToolStarted { .. }
            ) {
                break;
            }
        }
        runner
            .steer(SteerRequest::new("s1", "first steer"))
            .await
            .unwrap();
        runner
            .steer(SteerRequest::new("s2", "second steer"))
            .await
            .unwrap();

        let mut applied = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::SteerApplied { id } => applied.push(id.as_str().to_string()),
                    AgentEvent::PromptTurnComplete { .. } => break,
                    AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(applied, ["s1", "s2"]);
        let histories = provider.histories();
        assert_eq!(histories.len(), 2);
        let users = histories[1]
            .iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(users, ["initial", "first steer", "second steer"]);
        loop_handle.abort();
    }

    #[tokio::test]
    async fn steer_limits_reject_the_new_message_without_evicting_accepted_ones() {
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "blocking",
            Arc::new(MockProvider::blocking("blocking", Vec::new())),
            Vec::new(),
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("steer-limits", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("initial".into()))
            .await
            .unwrap();

        for index in 0..9 {
            runner
                .steer(SteerRequest::new(format!("s{index}"), "x"))
                .await
                .unwrap();
        }
        let mut queued = 0;
        let rejected = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::SteerQueued { .. } => queued += 1,
                    AgentEvent::SteerRejected { id, reason } => break (id, reason),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(queued, 8);
        assert_eq!(rejected.0.as_str(), "s8");
        assert_eq!(rejected.1, pluto_engine::agent::SteerRejection::QueueLimit);

        input_tx.send(AgentInput::CancelRequested).await.unwrap();
        loop_handle.abort();
    }

    #[tokio::test]
    async fn steer_byte_limit_counts_utf8_bytes() {
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "blocking-bytes",
            Arc::new(MockProvider::blocking("blocking-bytes", Vec::new())),
            Vec::new(),
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("steer-bytes", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("initial".into()))
            .await
            .unwrap();
        runner
            .steer(SteerRequest::new("oversized", "界".repeat(10_923)))
            .await
            .unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let AgentEvent::SteerRejected { reason, .. } = event_rx.recv().await.unwrap() {
                    break reason;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(reason, pluto_engine::agent::SteerRejection::ByteLimit);
        loop_handle.abort();
    }

    #[tokio::test]
    async fn cancel_during_tool_execution_aborts_tools() {
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "slow".into(),
                    name: "slow".to_string(),
                    args: "{}".into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(DelayedTool {
            name: "slow",
            delay: Duration::from_secs(10),
        })];
        let (runner, input_tx, input_rx, mut event_rx) = build_mock_runner(provider, tools).await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("tool-cancel", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("run".to_string()))
            .await
            .unwrap();

        loop {
            if matches!(
                event_rx.recv().await.unwrap(),
                AgentEvent::ToolStarted { .. }
            ) {
                break;
            }
        }
        input_tx.send(AgentInput::CancelRequested).await.unwrap();
        let mut cancellation_events = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            cancellation_events.push(event.clone());
            if event == AgentEvent::PromptTurnCancelled {
                break;
            }
        }
        assert!(matches!(
            cancellation_events.as_slice(),
            [
                AgentEvent::ToolResult {
                    status: pluto_engine::agent::ToolStatus::Cancelled,
                    ..
                },
                AgentEvent::PromptTurnCancelled
            ]
        ));
        assert_eq!(runner.state("tool-cancel").await.unwrap(), AgentState::Idle);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), event_rx.recv())
                .await
                .is_err()
        );
        loop_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_during_real_bash_kills_descendant_process_group() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "bash-tree".into(),
                    name: "bash".to_string(),
                    args: r#"{"command":"sleep 600 & echo $! > descendant.pid; wait","execution":"host"}"#.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "mock",
            Arc::new(provider),
            vec![Arc::new(pluto_engine::tools::bash::BashTool)],
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("bash-tree-cancel", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("start process tree".to_string()))
            .await
            .unwrap();

        let (issuing_message_id, request_id) =
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let AgentEvent::ApprovalRequested {
                        issuing_message_id,
                        request_id,
                        ..
                    } = event_rx.recv().await.unwrap()
                    {
                        break (issuing_message_id, request_id);
                    }
                }
            })
            .await
            .expect("approval request timed out");
        input_tx
            .send(AgentInput::ApprovalResolved {
                issuing_message_id,
                request_id: request_id.into(),
                decision: ApprovalDecision::AllowOnce,
            })
            .await
            .unwrap();

        let mut collected = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = event_rx.recv().await.unwrap();
                let started = matches!(event, AgentEvent::ToolStarted { .. });
                collected.push(event);
                if started {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("ToolStarted timed out; events={collected:?}"));

        let pid_path = workspace.path().join("descendant.pid");
        let pid = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(contents) = std::fs::read_to_string(&pid_path)
                    && let Ok(pid) = contents.trim().parse::<libc::pid_t>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("descendant PID was not written; events={collected:?}"));

        input_tx.send(AgentInput::CancelRequested).await.unwrap();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!("PromptTurnCancelled timed out; pid={pid}; events={collected:?}")
                })
                .unwrap();
            collected.push(event.clone());
            if event == AgentEvent::PromptTurnCancelled {
                break;
            }
        }
        assert!(matches!(
            collected.iter().rev().nth(1),
            Some(AgentEvent::ToolResult {
                status: pluto_engine::agent::ToolStatus::Cancelled,
                ..
            })
        ));
        assert_eq!(
            runner.state("bash-tree-cancel").await.unwrap(),
            AgentState::Idle
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                // SAFETY: signal 0 only probes the kernel's process table.
                let result = unsafe { libc::kill(pid, 0) };
                if result == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("descendant {pid} survived cancellation; events={collected:?}"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), event_rx.recv())
                .await
                .is_err(),
            "event arrived after cancellation; pid={pid}; events={collected:?}"
        );
        loop_handle.abort();
    }

    #[tokio::test]
    async fn disallowed_tool_faults_without_execution() {
        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.add(Arc::new(MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "forbidden".into(),
                    name: "bash".to_string(),
                    args: "{}".into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        )));
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(256);
        let runner = Arc::new(AgentRunner::new(
            Arc::clone(&store),
            providers,
            Registry::new(),
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            event_tx,
            input_tx.clone(),
            Arc::new(AgentSpec {
                name: "no-tools".to_string(),
                provider: "mock".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::None,
                budget: model_request_budget(2),
                max_history_bytes: None,
            }),
        ));
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("disallowed", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("try".to_string()))
            .await
            .unwrap();

        let error = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::Error(message) => break message,
                    AgentEvent::ToolStarted { .. } => panic!("disallowed tool was started"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(error.contains("cannot use tool 'bash'"));
        assert!(matches!(
            runner.state("disallowed").await.unwrap(),
            AgentState::Faulted(message) if message.contains("cannot use tool 'bash'")
        ));
        loop_handle.abort();
    }

    /// A call whose arguments were cut off is a recoverable model mistake, not
    /// a fault: the tool layer reports it, the model re-issues the call, and
    /// what is replayed to the provider on that second request is `{}`, never
    /// the fragment. Drives the real runner and reads what the provider was
    /// actually handed.
    #[tokio::test]
    async fn a_truncated_call_is_reported_to_the_model_and_never_replayed_or_executed() {
        const TRUNCATED: &str =
            r#"{"absolute_path":"/workspace/a.ts","content":"export const a = 1; // In prac"#;
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "w1".into(),
                    name: "write_file".to_string(),
                    args: TRUNCATED.into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
            text_turn("retrying with less"),
        ]));
        let tool = Arc::new(MockTool::success("write_file", "written"));
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
            "scripted",
            provider.clone(),
            vec![tool.clone()],
            ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("truncated", input_rx).await });
        input_tx
            .send(AgentInput::Prompt("write it".into()))
            .await
            .unwrap();

        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut seen = Vec::new();
            loop {
                let event = event_rx.recv().await.expect("actor event");
                let done = matches!(
                    event,
                    AgentEvent::PromptTurnComplete { .. } | AgentEvent::Error(_)
                );
                seen.push(event);
                if done {
                    break seen;
                }
            }
        })
        .await
        .expect("the turn must finish");

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_))),
            "a truncated call faulted the turn: {events:?}"
        );
        // What the user is shown is what the model sent.
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolStarted { args, .. } if args == TRUNCATED
        )));
        let result = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolResult { output, status, .. } => Some((output, *status)),
                _ => None,
            })
            .expect("a tool result");
        assert_eq!(result.1, pluto_engine::agent::ToolStatus::Err);
        assert!(result.0.contains("truncated or malformed"), "{}", result.0);
        assert!(result.0.contains("Re-issue"), "{}", result.0);
        assert!(
            tool.result.lock().unwrap().is_some(),
            "the tool must not have been executed"
        );

        let histories = provider.histories();
        assert_eq!(histories.len(), 2);
        let replayed = histories[1]
            .iter()
            .flat_map(|message| &message.tool_calls)
            .find(|call| call.id.as_str() == "w1")
            .expect("the call is replayed on the second request");
        assert!(replayed.args.is_malformed());
        assert_eq!(replayed.args.wire(), "{}");
        loop_handle.abort();
    }

    /// A prompt is persisted exactly once, and `record_prompt` is the only
    /// method that writes one.
    ///
    /// The live-loop half of this invariant is covered by `full_turn_no_tools`,
    /// which asserts a two-message history. These cover the *loop-less* half:
    /// the mock drivers replace `run_loop` on the channel boundary, so nothing
    /// consumes `AgentInput::Prompt` and no accept path records it — the
    /// frontend calls `record_prompt` itself. A frontend that also writes the
    /// message directly to the store would duplicate it, which is what these
    /// tests exist to catch.
    mod prompt_recording {
        use super::*;

        /// The mock topology: `input_rx` is held open by nobody, exactly as it
        /// is when `mock::spawn` takes it instead of `run_loop`.
        #[tokio::test]
        async fn a_prompt_submitted_without_a_live_loop_is_recorded_once() {
            let provider = MockProvider::new("mock", vec![]);
            let (runner, input_tx, _input_rx, _event_rx) =
                build_mock_runner(provider, vec![]).await;

            runner.prompt("hi".to_string()).await.unwrap();
            runner.record_prompt("loopless", "hi").await.unwrap();

            let history = runner.history("loopless").await.unwrap();
            assert_eq!(history.len(), 1, "history: {history:?}");
            assert!(matches!(history[0].role, Role::User));
            assert_eq!(history[0].content, "hi");
            assert!(history[0].tool_calls.is_empty());
            assert!(history[0].tool_call_id.is_none());
            assert!(history[0].reasoning.is_none());

            drop(input_tx);
        }

        /// Ordering is preserved across successive records, so a replayed
        /// fixture reads back as the conversation it scripted.
        #[tokio::test]
        async fn successive_records_append_in_order() {
            let provider = MockProvider::new("mock", vec![]);
            let (runner, _input_tx, _input_rx, _event_rx) =
                build_mock_runner(provider, vec![]).await;

            runner.record_prompt("ordered", "first").await.unwrap();
            runner.record_prompt("ordered", "second").await.unwrap();

            let contents: Vec<_> = runner
                .history("ordered")
                .await
                .unwrap()
                .into_iter()
                .map(|message| message.content)
                .collect();
            assert_eq!(contents, ["first", "second"]);
        }
    }

    /// The agent switch surface. These cover the promise the queue makes: the
    /// swap reaches the engine, it never lands inside a turn, and the user is
    /// told which of the two happened.
    mod agent_switching {
        use super::*;

        /// Drain events until one matches, or fail the test.
        ///
        /// A switch is announced amid ordinary turn traffic, so every assertion
        /// here has to skip past chunks and notices; a bare `recv()` would make
        /// these tests fail on event ordering rather than on behavior.
        async fn wait_for(
            event_rx: &mut mpsc::Receiver<AgentEvent>,
            matches: impl Fn(&AgentEvent) -> bool,
        ) -> AgentEvent {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let event = event_rx.recv().await.expect("event channel closed");
                    if matches(&event) {
                        return event;
                    }
                }
            })
            .await
            .expect("timed out waiting for the expected event")
        }

        fn spec(
            name: &str,
            provider: &str,
            max_model_requests: usize,
            tools: ToolFilter,
        ) -> Arc<dyn Agent> {
            Arc::new(AgentSpec {
                name: name.to_string(),
                provider: provider.to_string(),
                system_prompt: format!("You are {name}."),
                tools,
                budget: model_request_budget(max_model_requests),
                max_history_bytes: None,
            })
        }

        /// A resolver over a fixed table, standing in for the CLI's catalog.
        fn resolver() -> pluto_engine::agent::SpecResolver {
            Arc::new(|selection: &pluto_engine::agent::AgentSelection| {
                match selection.agent.as_str() {
                    "test" => Ok(spec("test", "mock", 80, ToolFilter::All)),
                    "build" => Ok(spec("build", "mock", 80, ToolFilter::All)),
                    "reader" => Ok(spec(
                        "reader",
                        "mock",
                        1,
                        ToolFilter::subset(["read_file"]).unwrap(),
                    )),
                    other => Err(format!("unknown agent: {other}").into()),
                }
            })
        }

        #[tokio::test]
        async fn switching_between_turns_applies_immediately() {
            let provider = MockProvider::new("mock", vec![]);
            let (runner, _input_tx, _input_rx, _event_rx) =
                build_mock_runner(provider, vec![]).await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(resolver()),
            );

            runner.set_agent("reader").await.unwrap();

            assert_eq!(runner.selection().agent, "reader");
            // The model half is untouched by an agent switch — that is what
            // makes the two independent axes.
            assert_eq!(runner.selection().model, "mock");
        }

        #[tokio::test]
        async fn selecting_the_active_agent_is_accepted_without_a_duplicate_transition() {
            let provider = MockProvider::new("mock", vec![]);
            let (runner, input_tx, input_rx, mut event_rx) =
                build_mock_runner(provider, vec![]).await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(resolver()),
            );
            let loop_runner = Arc::clone(&runner);
            let handle =
                tokio::spawn(async move { loop_runner.run_loop("same-agent", input_rx).await });

            runner.request_agent_switch("test").await.unwrap();
            let accepted = wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::AgentSwitchAccepted { agent } if agent == "test")
            })
            .await;
            assert!(
                matches!(accepted, AgentEvent::AgentSwitchAccepted { agent } if agent == "test")
            );
            assert!(runner.history("same-agent").await.unwrap().is_empty());

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// A switch changes the request authority, but durable history still
        /// contains answers produced by the previous agent. The current
        /// system framing must tell the model which identity and schemas win;
        /// otherwise it can repeat a read-only agent's stale capability claim
        /// even though the build schemas are present.
        #[tokio::test]
        async fn the_request_after_a_switch_overrides_stale_capability_claims() {
            let provider = Arc::new(ScriptedProvider::new(vec![
                vec![
                    StreamEvent::TextChunk(
                        "I cannot modify files; I only have read_file.".to_string(),
                    ),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::TextChunk("Proceeding with the implementation.".to_string()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ]));
            let tools: Vec<Arc<dyn Tool>> = vec![
                Arc::new(DelayedTool {
                    name: "read_file",
                    delay: Duration::ZERO,
                }),
                Arc::new(DelayedTool {
                    name: "edit_file",
                    delay: Duration::ZERO,
                }),
            ];
            let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
                "mock",
                provider.clone(),
                tools,
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            )
            .await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(resolver()),
            );
            runner.set_agent("reader").await.unwrap();

            let loop_runner = Arc::clone(&runner);
            let handle =
                tokio::spawn(
                    async move { loop_runner.run_loop("capability-switch", input_rx).await },
                );

            input_tx
                .send(AgentInput::Prompt("Can you implement this?".to_string()))
                .await
                .unwrap();
            wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::PromptTurnComplete { .. })
            })
            .await;

            runner.request_agent_switch("build").await.unwrap();
            wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::AgentSwitchAccepted { agent } if agent == "build")
            })
            .await;

            input_tx
                .send(AgentInput::Prompt("Implement the plan.".to_string()))
                .await
                .unwrap();
            wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::PromptTurnComplete { .. })
            })
            .await;

            let histories = provider.histories();
            assert_eq!(histories.len(), 2);
            let switched_history = &histories[1];
            assert!(switched_history.iter().any(|message| {
                message.role == Role::Assistant && message.content.contains("I cannot modify files")
            }));
            let system = &switched_history[0];
            assert_eq!(system.role, Role::System);
            assert!(
                system.content.contains("complete and authoritative"),
                "{system:?}"
            );
            assert!(
                system.content.contains("earlier message's claims"),
                "{system:?}"
            );

            let tool_sets = provider.tool_sets();
            let names = |tools: &[serde_json::Value]| {
                let mut names = tools
                    .iter()
                    .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>();
                names.sort_unstable();
                names
            };
            assert_eq!(names(&tool_sets[0]), ["read_file"]);
            assert_eq!(names(&tool_sets[1]), ["edit_file", "read_file"]);

            let durable = runner.history("capability-switch").await.unwrap();
            let transition_index = durable
                .iter()
                .position(|message| {
                    message.role == Role::System
                        && message.content.contains("from 'reader'")
                        && message.content.contains("to 'build'")
                })
                .expect("accepted switch is durable system history");
            let old_answer_index = durable
                .iter()
                .position(|message| message.content.contains("I cannot modify files"))
                .expect("old agent response remains in history");
            let follow_up_index = durable
                .iter()
                .rposition(|message| message.role == Role::User)
                .expect("follow-up prompt remains in history");
            assert!(old_answer_index < transition_index);
            assert!(transition_index < follow_up_index);

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn switching_to_an_unknown_agent_leaves_the_active_one_alone() {
            let provider = MockProvider::new("mock", vec![]);
            let (runner, _input_tx, _input_rx, _event_rx) =
                build_mock_runner(provider, vec![]).await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(resolver()),
            );

            let error = runner.set_agent("ghost").await.unwrap_err();

            assert!(error.to_string().contains("ghost"), "{error}");
            assert_eq!(runner.selection().agent, "test");
        }

        /// Without a resolver, switching must fail loudly. A silent no-op here
        /// would look exactly like the cosmetic mode toggle this replaced.
        #[tokio::test]
        async fn switching_without_a_resolver_is_an_error_not_a_no_op() {
            let provider = MockProvider::new("mock", vec![]);
            let (runner, _input_tx, _input_rx, _event_rx) =
                build_mock_runner(provider, vec![]).await;

            let error = runner.set_agent("reader").await.unwrap_err();

            assert!(error.to_string().contains("disabled"), "{error}");
            assert_eq!(runner.selection().agent, "test");
        }

        /// The queue's whole contract in one test: asked for mid-turn, reported
        /// as queued rather than swallowed, and applied once the turn ends.
        #[tokio::test]
        async fn a_switch_requested_mid_turn_is_announced_and_applied_at_the_turn_boundary() {
            let provider = MockProvider::blocking(
                "mock",
                // No `Done`: the turn must still be in flight when the switch
                // is requested, which is the whole point of these two tests.
                vec![StreamEvent::TextChunk("thinking".to_string())],
            );
            let (runner, input_tx, input_rx, mut event_rx) =
                build_mock_runner(provider, vec![]).await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(resolver()),
            );

            let loop_runner = Arc::clone(&runner);
            let handle =
                tokio::spawn(async move { loop_runner.run_loop("queued", input_rx).await });

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();
            wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::TextChunk(_))
            })
            .await;

            runner.request_agent_switch("reader").await.unwrap();

            let queued = wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::AgentSwitchQueued { .. })
            })
            .await;
            assert!(matches!(
                &queued,
                AgentEvent::AgentSwitchQueued { agent } if agent == "reader"
            ));
            // Still the old agent: a queued switch must not take effect yet.
            assert_eq!(runner.selection().agent, "test");

            input_tx.send(AgentInput::CancelRequested).await.unwrap();

            let accepted = wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::AgentSwitchAccepted { .. })
            })
            .await;
            assert!(matches!(
                &accepted,
                AgentEvent::AgentSwitchAccepted { agent } if agent == "reader"
            ));
            assert_eq!(runner.selection().agent, "reader");

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// A bad name must be rejected while the user is still looking at the
        /// keystroke, not queued and then failed at some later boundary.
        #[tokio::test]
        async fn an_unknown_agent_is_rejected_at_request_time_even_mid_turn() {
            let provider = MockProvider::blocking(
                "mock",
                // No `Done`: the turn must still be in flight when the switch
                // is requested, which is the whole point of these two tests.
                vec![StreamEvent::TextChunk("thinking".to_string())],
            );
            let (runner, input_tx, input_rx, mut event_rx) =
                build_mock_runner(provider, vec![]).await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(resolver()),
            );

            let loop_runner = Arc::clone(&runner);
            let handle =
                tokio::spawn(async move { loop_runner.run_loop("rejected", input_rx).await });

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();
            wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::TextChunk(_))
            })
            .await;

            runner.request_agent_switch("ghost").await.unwrap();

            let rejected = wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::AgentSwitchRejected { .. })
            })
            .await;
            assert!(matches!(
                &rejected,
                AgentEvent::AgentSwitchRejected { agent, .. } if agent == "ghost"
            ));
            assert_eq!(runner.selection().agent, "test");

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// A swapped-in agent must run under its own budget, not the previous
        /// agent's: the tracker snapshots the spec at the accepted prompt,
        /// which must be the *current* agent's.
        #[tokio::test]
        async fn a_swapped_in_agent_brings_its_own_budget() {
            let provider = LoopingProvider {
                call_number: AtomicUsize::new(0),
            };
            let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_context(
                "mock",
                Arc::new(provider),
                vec![Arc::new(DelayedTool {
                    name: "repeat",
                    delay: Duration::from_millis(1),
                })],
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
            )
            .await;
            let runner = Arc::new(
                Arc::try_unwrap(runner)
                    .unwrap_or_else(|_| panic!("sole owner"))
                    .with_spec_resolver(Arc::new(
                        |selection: &pluto_engine::agent::AgentSelection| {
                            match selection.agent.as_str() {
                                // One model request, and every tool allowed so the
                                // budget is the only thing that can stop the loop.
                                "capped" => Ok(spec("capped", "mock", 1, ToolFilter::All)),
                                other => Err(format!("unknown agent: {other}").into()),
                            }
                        },
                    )),
            );

            runner.set_agent("capped").await.unwrap();

            let loop_runner = Arc::clone(&runner);
            let handle =
                tokio::spawn(async move { loop_runner.run_loop("capped", input_rx).await });

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();

            let exhausted = wait_for(&mut event_rx, |event| {
                matches!(event, AgentEvent::BudgetExhausted { .. })
            })
            .await;
            assert!(
                matches!(
                    &exhausted,
                    AgentEvent::BudgetExhausted { kind, limit, .. }
                        if *kind == BudgetKind::ModelRequests && *limit == 1
                ),
                "the swapped-in agent's limit of 1 should govern, got {exhausted:?}"
            );

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }
    }
    /// The dimensions that cannot be driven by model-request counting alone:
    /// wall-clock preemption, approval exclusion, and token accounting.
    ///
    /// The two active-time tests run on the real clock with a one-second
    /// budget — the smallest `max_active_secs` can express — rather than on a
    /// paused one. A paused clock auto-advances whenever the runtime is idle,
    /// and every one of these tests is idle across an sqlx pool acquire: both
    /// during `History::in_memory` at setup and during the history writes that
    /// budget termination itself performs. The clock jumps past the pool's
    /// acquire timeout and the store fails, which tests the pool rather than
    /// the budget. One real second is the honest trade.
    mod prompt_turn_budget {
        use super::*;

        async fn build_budgeted_runner(
            provider_id: &'static str,
            provider: Arc<dyn LlmProvider>,
            tools: Vec<Arc<dyn Tool>>,
            context: ExecutionContext,
            budget: PromptTurnBudget,
        ) -> (
            Arc<AgentRunner>,
            mpsc::Sender<AgentInput>,
            mpsc::Receiver<AgentEvent>,
            tokio::task::JoinHandle<std::result::Result<(), pluto_engine::agent::AgentError>>,
            Arc<History>,
        ) {
            let store = Arc::new(History::in_memory().await.unwrap());
            let mut providers: LlmProviderRegistry = Registry::new();
            providers.register(provider_id, provider);
            let mut tool_reg: ToolRegistry = Registry::new();
            for tool in tools {
                tool_reg.add(tool);
            }
            let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(256);
            let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
            let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
                name: "budgeted".to_string(),
                provider: provider_id.to_string(),
                system_prompt: "You are a test agent.".to_string(),
                tools: ToolFilter::All,
                budget,
                max_history_bytes: None,
            });
            // Default attempts, millisecond backoff: a stalled provider is still
            // retried, without a test waiting out the production schedule.
            let runner = Arc::new(
                AgentRunner::new(
                    Arc::clone(&store),
                    providers,
                    tool_reg,
                    context,
                    event_tx,
                    input_tx.clone(),
                    spec,
                )
                .with_retry_policy(pluto_engine::config::RetryConfig::new(3, 1, 2).unwrap()),
            );
            let loop_runner = Arc::clone(&runner);
            let handle =
                tokio::spawn(async move { loop_runner.run_loop("budgeted", input_rx).await });
            (runner, input_tx, event_rx, handle, store)
        }

        fn seconds_budget(secs: u64) -> PromptTurnBudget {
            PromptTurnBudget {
                max_active_secs: std::num::NonZeroU64::new(secs).expect("nonzero"),
                ..PromptTurnBudget::default()
            }
        }

        fn silence_budget(secs: u64) -> PromptTurnBudget {
            PromptTurnBudget {
                max_model_silence_secs: std::num::NonZeroU64::new(secs).expect("nonzero"),
                ..PromptTurnBudget::default()
            }
        }

        /// A request can stall before it creates an SSE stream at all. Drive
        /// the actor loop instead of calling `stream` directly: the contract is
        /// that the stored state becomes faulted and the frontend receives one
        /// actionable error rather than an endless Connecting spinner.
        #[tokio::test]
        async fn a_model_that_never_starts_responding_faults_the_prompt_turn() {
            let (runner, input_tx, mut event_rx, handle, _store) = build_budgeted_runner(
                "stalled-start",
                Arc::new(StalledStartProvider::new("stalled-start")),
                vec![],
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                silence_budget(1),
            )
            .await;

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();

            // Three attempts, each waiting out the one-second watchdog.
            let (error, retries) = tokio::time::timeout(Duration::from_secs(15), async {
                let mut retries = 0;
                loop {
                    match event_rx.recv().await.expect("actor event") {
                        AgentEvent::Error(message) => break (message, retries),
                        AgentEvent::PromptTurnComplete { .. }
                        | AgentEvent::BudgetExhausted { .. } => {
                            panic!("a stalled request must report a provider error")
                        }
                        AgentEvent::Progress(text) if text.contains("Retrying") => retries += 1,
                        _ => {}
                    }
                }
            })
            .await
            .expect("the model-start watchdog must end the wait");

            assert!(
                error.contains("stalled-start") && error.contains("start responding within 1"),
                "timeout must name both the provider and the recovery-relevant phase: {error}"
            );
            // A first-byte timeout is transient, so it is retried before it is
            // reported.
            assert_eq!(retries, 2);
            assert!(matches!(
                runner.state("budgeted").await.unwrap(),
                AgentState::Faulted(_)
            ));

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// Once output begins, the same liveness limit restarts for every
        /// provider event. A partial answer remains durable, while the user
        /// still gets a fault instead of a spinner that can outlive the
        /// transport indefinitely.
        #[tokio::test]
        async fn a_silent_model_stream_faults_and_preserves_partial_output() {
            let (runner, input_tx, mut event_rx, handle, _store) = build_budgeted_runner(
                "blocking",
                Arc::new(MockProvider::blocking(
                    "blocking",
                    vec![StreamEvent::TextChunk("partial answer".to_string())],
                )),
                vec![],
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                silence_budget(1),
            )
            .await;

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();

            let error = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match event_rx.recv().await.expect("actor event") {
                        AgentEvent::Error(message) => break message,
                        AgentEvent::PromptTurnComplete { .. }
                        | AgentEvent::BudgetExhausted { .. } => {
                            panic!("a silent stream must report a provider error")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("the stream watchdog must end the wait");

            assert!(
                error.contains("blocking") && error.contains("continue responding within 1"),
                "timeout must distinguish a stalled stream from a stalled start: {error}"
            );
            assert!(matches!(
                runner.state("budgeted").await.unwrap(),
                AgentState::Faulted(_)
            ));
            let history = runner.history("budgeted").await.unwrap();
            assert!(
                history
                    .iter()
                    .any(|message| message.content.contains("partial answer")),
                "the partial answer must survive the timeout: {history:?}"
            );

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// The deadline must preempt a stream that is still arriving, and the
        /// text streamed before it must survive: a user who waited four hours
        /// for partial work must not be handed an empty transcript.
        #[tokio::test]
        async fn the_active_time_deadline_preempts_a_stream_and_keeps_its_partial_text() {
            let (runner, input_tx, mut event_rx, handle, _store) = build_budgeted_runner(
                "blocking",
                // Streams one chunk, then never finishes. Only the deadline can
                // end this prompt turn.
                Arc::new(MockProvider::blocking(
                    "blocking",
                    vec![StreamEvent::TextChunk("partial answer".to_string())],
                )),
                vec![],
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                seconds_budget(1),
            )
            .await;

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();

            let (kind, limit, usage) = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::BudgetExhausted { kind, limit, usage } => {
                            break (kind, limit, usage);
                        }
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("the deadline must end the prompt turn");

            assert_eq!(kind, BudgetKind::ActiveTime);
            assert_eq!(limit, 1);
            assert!(
                usage.active_millis >= 1_000,
                "the reported active time must cover the whole limit, got {}ms",
                usage.active_millis
            );
            assert_eq!(runner.state("budgeted").await.unwrap(), AgentState::Idle);

            let history = runner.history("budgeted").await.unwrap();
            assert!(
                history
                    .iter()
                    .any(|message| message.content.contains("partial answer")),
                "the streamed text must be persisted before the prompt turn stops: {history:?}"
            );

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// Time spent waiting for a human to answer an approval prompt is the
        /// user's, not the prompt turn's. Advancing the clock well past the limit
        /// while parked in `AwaitingApproval` must not end the prompt turn.
        #[tokio::test]
        async fn approval_latency_does_not_consume_active_time() {
            let workspace = tempfile::tempdir().unwrap();
            let (_runner, input_tx, mut event_rx, handle, _store) = build_budgeted_runner(
                "scripted",
                Arc::new(ScriptedProvider::new(vec![
                    vec![
                        StreamEvent::ToolCalls(vec![ToolCall {
                            id: "needs-approval".into(),
                            name: "bash".to_string(),
                            args: r#"{"command":"printf done"}"#.into(),
                        }]),
                        StreamEvent::Done {
                            stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                            usage: None,
                        },
                    ],
                    text_turn("finished"),
                ])),
                vec![Arc::new(pluto_engine::tools::bash::BashTool)],
                ExecutionContext::with_policy(
                    workspace.path().to_path_buf(),
                    ExecutionPolicy::default(),
                ),
                seconds_budget(1),
            )
            .await;

            input_tx
                .send(AgentInput::Prompt("run it".to_string()))
                .await
                .unwrap();

            let (issuing_message_id, request_id) =
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        match event_rx.recv().await.unwrap() {
                            AgentEvent::ApprovalRequested {
                                issuing_message_id,
                                request_id,
                                ..
                            } => break (issuing_message_id, request_id),
                            AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                            _ => {}
                        }
                    }
                })
                .await
                .expect("the tool must ask for approval");

            // Twice the whole budget, spent entirely in AwaitingApproval.
            // There is no timer running here at all — that absence is the
            // mechanism, and this wait is what would expose one if there were.
            tokio::time::sleep(Duration::from_millis(2_000)).await;

            input_tx
                .send(AgentInput::ApprovalResolved {
                    issuing_message_id,
                    request_id: request_id.into(),
                    decision: ApprovalDecision::AllowOnce,
                })
                .await
                .unwrap();

            let completed = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::PromptTurnComplete { .. } => break,
                        AgentEvent::BudgetExhausted { kind, usage, .. } => panic!(
                            "approval latency was charged to the budget: {kind:?}, {usage:?}"
                        ),
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await;
            assert!(
                completed.is_ok(),
                "the prompt turn must finish after approval"
            );

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// A shutdown sent anywhere around the active-time deadline stops the
        /// actor, staggered across the timer so no single interleaving is
        /// assumed.
        ///
        /// This is a liveness check, not a guard against cleanup swallowing a
        /// queued control input. That window is the sub-millisecond span of
        /// `halt_background_work` plus the drain, and this test does *not* hit
        /// it: a shutdown arriving even slightly later is received on the next
        /// pass of the loop. The guard is
        /// `runner::tests::cleanup_drops_prompt_turn_traffic_and_keeps_control_inputs`,
        /// which drives the drain directly. This test exercises the real actor
        /// across the deadline and catches a shutdown path that deadlocks or
        /// never terminates.
        #[tokio::test]
        async fn a_shutdown_racing_the_deadline_still_stops_the_actor() {
            for offset_millis in [0, 500, 1_000, 1_050, 1_500] {
                let (_runner, input_tx, event_rx, handle, _store) = build_budgeted_runner(
                    "blocking",
                    Arc::new(MockProvider::blocking(
                        "blocking",
                        vec![StreamEvent::TextChunk("partial".to_string())],
                    )),
                    vec![],
                    ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                    seconds_budget(1),
                )
                .await;

                input_tx
                    .send(AgentInput::Prompt("go".to_string()))
                    .await
                    .unwrap();

                let sender = input_tx.clone();
                let shutdown = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(offset_millis)).await;
                    // The channel may already be closing if the actor stopped
                    // first; that is a pass, not a failure.
                    let _ = sender.send(AgentInput::ShutdownRequested).await;
                });

                let stopped = tokio::time::timeout(Duration::from_secs(10), handle).await;
                assert!(
                    stopped.is_ok(),
                    "the actor never stopped with a shutdown sent {offset_millis}ms in; \
                     it was most likely dropped during deadline cleanup"
                );
                stopped
                    .expect("joined")
                    .expect("task did not panic")
                    .expect("run_loop returned an error");

                shutdown.await.expect("shutdown sender panicked");
                // `input_tx` was held alive across the join above, so the loop
                // cannot have exited because every sender was dropped — it
                // exited on the shutdown.
                drop(input_tx);
                drop(event_rx);
            }
        }

        fn tool_call_turn(id: &str, input_tokens: u64, output_tokens: u64) -> Vec<StreamEvent> {
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: id.into(),
                    name: "repeat".to_string(),
                    args: "{}".into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: Some(TokenUsage {
                        input_tokens,
                        output_tokens,
                        ..Default::default()
                    }),
                },
            ]
        }

        /// A response that lands on the token cap and still asks for tools must
        /// not run them — and the calls it made must be closed as cancelled, or
        /// the persisted assistant message carries tool calls with no replies
        /// and the next request to the provider is malformed.
        #[tokio::test]
        async fn a_token_cap_stops_before_dispatching_the_tools_it_asked_for() {
            let (runner, input_tx, mut event_rx, handle, _store) = build_budgeted_runner(
                "scripted",
                Arc::new(ScriptedProvider::new(vec![tool_call_turn(
                    "over-budget",
                    600,
                    500,
                )])),
                vec![Arc::new(DelayedTool {
                    name: "repeat",
                    delay: Duration::ZERO,
                })],
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                PromptTurnBudget {
                    max_total_tokens: std::num::NonZeroU64::new(1_000),
                    ..PromptTurnBudget::default()
                },
            )
            .await;

            input_tx
                .send(AgentInput::Prompt("spend it".to_string()))
                .await
                .unwrap();

            let mut cancelled_result = false;
            let (kind, limit, usage) = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::ToolStarted { name, .. } => {
                            panic!("no tool may run once the token cap is reached: {name}")
                        }
                        AgentEvent::ToolResult { status, .. } => {
                            assert_eq!(
                                status,
                                pluto_engine::agent::ToolStatus::Cancelled,
                                "the undispatched call must be closed as cancelled"
                            );
                            // Ordering is part of the contract: a frontend
                            // closes tool rows on their results, so a result
                            // arriving after the terminal event would leave one
                            // rendering as running forever.
                            cancelled_result = true;
                        }
                        AgentEvent::BudgetExhausted { kind, limit, usage } => {
                            break (kind, limit, usage);
                        }
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("the token cap must stop the prompt turn");

            assert!(
                cancelled_result,
                "the cancelled ToolResult must be emitted before BudgetExhausted"
            );
            assert_eq!(kind, BudgetKind::TotalTokens);
            assert_eq!(limit, 1_000);
            assert_eq!(usage.reported_input_tokens, 600);
            assert_eq!(usage.reported_output_tokens, 500);
            assert_eq!(runner.state("budgeted").await.unwrap(), AgentState::Idle);

            // Provider-valid history: every persisted tool call has a reply.
            let history = runner.history("budgeted").await.unwrap();
            let requested: HashSet<_> = history
                .iter()
                .flat_map(|message| message.tool_calls.iter())
                .map(|call| call.id.clone())
                .collect();
            let answered: HashSet<_> = history
                .iter()
                .filter_map(|message| message.tool_call_id.clone().map(ToolCallId::from))
                .collect();
            assert_eq!(
                requested, answered,
                "every tool call must have a result in history"
            );

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }

        /// A provider that reports no usage cannot be held to a token cap. That
        /// is worth saying once — and only once, or a long prompt turn buries its
        /// own transcript under the same warning.
        #[tokio::test]
        async fn missing_token_usage_warns_once_per_prompt_turn() {
            let (_runner, input_tx, mut event_rx, handle, _store) = build_budgeted_runner(
                "scripted",
                // Three model requests, none reporting usage: two tool turns and
                // a final answer.
                Arc::new(ScriptedProvider::new(vec![
                    vec![
                        StreamEvent::ToolCalls(vec![ToolCall {
                            id: "first".into(),
                            name: "repeat".to_string(),
                            args: "{}".into(),
                        }]),
                        StreamEvent::Done {
                            stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                            usage: None,
                        },
                    ],
                    vec![
                        StreamEvent::ToolCalls(vec![ToolCall {
                            id: "second".into(),
                            name: "repeat".to_string(),
                            args: "{}".into(),
                        }]),
                        StreamEvent::Done {
                            stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                            usage: None,
                        },
                    ],
                    text_turn("done"),
                ])),
                vec![Arc::new(DelayedTool {
                    name: "repeat",
                    delay: Duration::ZERO,
                })],
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                PromptTurnBudget {
                    max_total_tokens: std::num::NonZeroU64::new(1_000),
                    ..PromptTurnBudget::default()
                },
            )
            .await;

            input_tx
                .send(AgentInput::Prompt("go".to_string()))
                .await
                .unwrap();

            let mut warnings = 0usize;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match event_rx.recv().await.unwrap() {
                        AgentEvent::BudgetWarning(warning) => {
                            assert_eq!(warning, BudgetWarning::TokenUsageUnavailable);
                            warnings += 1;
                        }
                        // Nonterminal: the prompt turn runs to a normal
                        // completion despite the unenforceable cap.
                        AgentEvent::PromptTurnComplete { .. } => break,
                        AgentEvent::BudgetExhausted { kind, .. } => {
                            panic!(
                                "an unenforceable token cap must not stop the prompt turn: {kind:?}"
                            )
                        }
                        AgentEvent::Error(message) => panic!("unexpected error: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("the prompt turn must complete");

            assert_eq!(warnings, 1, "the warning must be emitted exactly once");

            input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
            handle.await.unwrap().unwrap();
        }
    }
    /// A real history trim must revoke the evidence a mutation established.
    ///
    /// Driven through the runner's own trim handling, not a hand-placed
    /// `forget_call`: calling it from the test would prove that the runner
    /// *records* artifacts but never that anything invalidates them.
    ///
    /// Here the write result is large, the history budget is small, and the
    /// second request's assembly elides that result. The runner turns the
    /// elided call ids into `forget_call`, and the next edit must be refused.
    #[tokio::test]
    async fn a_real_history_trim_revokes_the_evidence_a_write_established() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let target = context.workspace_root().join("subject.txt");
        let ledger = context.read_ledger_handle();

        // Large enough that its tool result cannot survive the budget below.
        let bulk: String = (0..600)
            .map(|i| format!("line {i} of the subject\n"))
            .collect();

        let provider = MultiTurnProvider::new(
            "mock",
            vec![
                vec![
                    StreamEvent::ToolCalls(vec![ToolCall {
                        id: "write-1".into(),
                        name: "write_file".to_string(),
                        args: serde_json::json!({
                            "absolute_path": target, "content": bulk, "mode": "create"
                        })
                        .to_string()
                        .into(),
                    }]),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::TextChunk("done".to_string()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ],
        );

        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register("mock", Arc::new(provider));
        let mut tool_reg: ToolRegistry = Registry::new();
        tool_reg.add(Arc::new(pluto_engine::tools::fs::WriteFileTool));
        tool_reg.add(Arc::new(pluto_engine::tools::fs::EditFileTool));
        let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "test".to_string(),
            provider: "mock".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            // The smallest budget that can assemble a request at all, which
            // the bulky write result above cannot fit inside.
            max_history_bytes: Some(4096),
        });
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tool_reg,
            context,
            event_tx,
            input_tx.clone(),
            spec,
        ));
        let loop_runner = Arc::clone(&runner);
        let loop_handle = tokio::spawn(async move { loop_runner.run_loop("trim", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("write it".to_string()))
            .await
            .unwrap();

        // Wait for the turn to finish, which is after the second request has
        // been assembled — the point at which trimming happens.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let AgentEvent::PromptTurnComplete { .. } = event_rx.recv().await.unwrap() {
                    break;
                }
            }
        })
        .await
        .expect("the turn never completed");

        assert!(target.exists(), "the write must have happened");
        assert!(
            ledger.previous_read(&target).is_none(),
            "a trim that elided the write result must have revoked its evidence"
        );

        let refused = pluto_engine::tools::fs::EditFileTool
            .execute(
                &serde_json::json!({
                    "absolute_path": target,
                    "edits": [{ "old_text": "line 0 of the subject", "new_text": "LINE 0" }]
                })
                .to_string(),
                runner.execution_context(),
                pluto_engine::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .expect_err("evidence revoked by a trim must not still authorize an edit");
        assert!(
            refused
                .to_string()
                .contains("has not been read in this session"),
            "{refused}"
        );

        loop_handle.abort();
    }

    /// A failed edit can establish revision-only evidence before it returns.
    /// That evidence is just as dangerous after its error result is elided as
    /// evidence from a successful read: the model can no longer see the result
    /// that established it. This crosses the real runner boundary so deleting
    /// its error-artifact recording makes the assertion fail.
    #[tokio::test]
    async fn a_real_history_trim_revokes_evidence_from_a_failed_edit() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let target = context.workspace_root().join("subject.txt");
        std::fs::write(&target, "anchor\n").unwrap();
        let ledger = context.read_ledger_handle();
        let noise = "x".repeat(1_024);
        let noise_calls = (0..10)
            .map(|index| ToolCall {
                id: format!("write-{index}").into(),
                name: "write_file".to_string(),
                args: serde_json::json!({
                    "absolute_path": context.workspace_root().join(format!("noise-{index}.txt")),
                    "content": noise.clone(),
                    "mode": "create"
                })
                .to_string()
                .into(),
            })
            .collect::<Vec<_>>();

        let provider = MultiTurnProvider::new(
            "mock",
            vec![
                vec![
                    StreamEvent::ToolCalls(vec![ToolCall {
                        id: "edit-failed".into(),
                        name: "edit_file".to_string(),
                        args: serde_json::json!({
                            "absolute_path": target,
                            "edits": [{ "old_text": "anchor", "new_text": "changed" }]
                        })
                        .to_string()
                        .into(),
                    }]),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::ToolCalls(noise_calls),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                        usage: None,
                    },
                ],
                vec![
                    StreamEvent::TextChunk("done".to_string()),
                    StreamEvent::Done {
                        stop_reason: pluto_engine::providers::StopReason::EndTurn,
                        usage: None,
                    },
                ],
            ],
        );

        let store = Arc::new(History::in_memory().await.unwrap());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register("mock", Arc::new(provider));
        let mut tool_reg: ToolRegistry = Registry::new();
        tool_reg.add(Arc::new(pluto_engine::tools::fs::EditFileTool));
        tool_reg.add(Arc::new(pluto_engine::tools::fs::WriteFileTool));
        let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "test".to_string(),
            provider: "mock".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: Some(4096),
        });
        let runner = Arc::new(AgentRunner::new(
            store,
            providers,
            tool_reg,
            context,
            event_tx,
            input_tx.clone(),
            spec,
        ));
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("trim-failed", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("make the edit".to_string()))
            .await
            .unwrap();

        let (saw_failure, saw_trim) = tokio::time::timeout(Duration::from_secs(5), async {
            let mut saw_failure = false;
            let mut saw_trim = false;
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ToolResult { id, status, .. } if id == "edit-failed" => {
                        assert_eq!(status, pluto_engine::agent::ToolStatus::Err);
                        saw_failure = true;
                    }
                    AgentEvent::Progress(message) if message.contains("elided") => {
                        saw_trim = true;
                    }
                    AgentEvent::Notice(message) => {
                        panic!("a trim must not end the turn: {message}")
                    }
                    AgentEvent::PromptTurnComplete { .. } => break (saw_failure, saw_trim),
                    AgentEvent::Error(message) => panic!("unexpected runner error: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the failed-edit turn never completed");

        assert!(saw_failure, "the first edit must be the refused call");
        assert!(
            saw_trim,
            "the failed edit result must be elided by history trim"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "anchor\n");
        assert!(
            ledger.previous_read(&target).is_none(),
            "trimming a failed edit result must revoke its revision evidence"
        );

        let refused = pluto_engine::tools::fs::EditFileTool
            .execute(
                &serde_json::json!({
                    "absolute_path": target,
                    "edits": [{ "old_text": "anchor", "new_text": "changed" }]
                })
                .to_string(),
                runner.execution_context(),
                pluto_engine::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .expect_err("the trimmed failed edit must not continue authorizing anchors");
        assert!(
            refused
                .to_string()
                .contains("has not been read in this session"),
            "{refused}"
        );

        loop_handle.abort();
    }

    /// A tool result that cannot be persisted must end the turn.
    ///
    /// The spawned tool task is the only thing that observes its own save
    /// failure. Returning the error from it ends the task and leaves the actor
    /// in `ExecutingTools` waiting for a completion input that no longer has a
    /// sender: no terminal event ever reaches a frontend, and the assistant
    /// tool call keeps no reply on disk.
    ///
    /// The failure is injected as a trigger scoped to tool-result inserts, so
    /// the `tool_cancelled` and `turn_interrupted` writes the recovery depends
    /// on still succeed — the store is degraded, not dead.
    #[tokio::test]
    async fn a_tool_result_that_cannot_be_persisted_faults_the_turn() {
        use pluto_engine::history::{HistoryEntry, InterruptionCause};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let store = Arc::new(History::connect(&path).await.unwrap());

        let injector = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_tool_results BEFORE INSERT ON messages
               WHEN NEW.role = 'tool' AND NEW.entry_kind = 'message'
               BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END",
        )
        .execute(&injector)
        .await
        .unwrap();

        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "unsaveable".into(),
                    name: "mock".to_string(),
                    args: "{}".into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_store(
            "mock",
            Arc::new(provider),
            vec![Arc::new(MockTool::success("mock", "output"))],
            ExecutionContext::with_test_policy(dir.path().to_path_buf()),
            Arc::clone(&store),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("lost-result", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("run the tool".to_string()))
            .await
            .unwrap();

        let (error, results) = tokio::time::timeout(Duration::from_secs(10), async {
            let mut results = Vec::new();
            loop {
                match event_rx.recv().await.unwrap() {
                    AgentEvent::ToolResult { id, status, .. } => results.push((id, status)),
                    AgentEvent::Error(message) => break (message, results),
                    AgentEvent::PromptTurnComplete { .. } => {
                        panic!("a turn whose tool result was lost must not report completion")
                    }
                    AgentEvent::Notice(message) => {
                        panic!("a lost tool result is a fault, not a quiet end: {message}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the actor never reported the lost tool result");

        assert!(
            error.contains("unsaveable") && error.contains("could not be persisted"),
            "the fault must name the call and the reason: {error}"
        );
        assert_eq!(
            results,
            vec![(
                "unsaveable".to_string(),
                pluto_engine::agent::ToolStatus::Cancelled
            )],
            "the unanswered call must be reported cancelled, never successful"
        );

        let entries = store.load_entries("lost-result").await.unwrap();
        assert!(
            entries.contains(&HistoryEntry::ToolCancelled {
                tool_call_id: ToolCallId::new("unsaveable".to_string()),
                cause: InterruptionCause::AgentFault,
            }),
            "the assistant tool call must keep a reply on disk: {entries:#?}"
        );
        assert!(
            entries.contains(&HistoryEntry::TurnInterrupted {
                cause: InterruptionCause::AgentFault,
            }),
            "{entries:#?}"
        );

        // The actor has to still be running: a fault ends the turn, not the
        // session.
        input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), loop_handle)
            .await
            .expect("the actor did not shut down after the fault")
            .unwrap()
            .unwrap();
    }

    /// A fault whose cancellation records also fail to write must leave the
    /// session recoverable.
    ///
    /// `History::resume` reconciles `ExecutingTools` and skips `Faulted`, so
    /// recording the fault before the records land is what makes the unanswered
    /// tool call permanent: the storage comes back, the session restarts, and
    /// nothing ever closes the call.
    #[tokio::test]
    async fn a_fault_that_cannot_reconcile_is_recovered_by_the_next_resume() {
        use pluto_engine::history::{
            HistoryEntry, InterruptionCause, SessionSelector, WorkspaceKey,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluto.db");
        let store = Arc::new(History::connect(&path).await.unwrap());
        store
            .register_session("unreconciled", &WorkspaceKey::new(dir.path()))
            .await
            .unwrap();

        // Rejects every reply to a tool call — the result *and* the
        // `tool_cancelled` record reconciliation depends on — so the fault
        // handler cannot close the turn either.
        let injector = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_tool_replies BEFORE INSERT ON messages
               WHEN NEW.tool_call_id IS NOT NULL
               BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END",
        )
        .execute(&injector)
        .await
        .unwrap();

        let provider = MockProvider::new(
            "mock",
            vec![
                StreamEvent::ToolCalls(vec![ToolCall {
                    id: "stranded".into(),
                    name: "mock".to_string(),
                    args: "{}".into(),
                }]),
                StreamEvent::Done {
                    stop_reason: pluto_engine::providers::StopReason::ToolCalls,
                    usage: None,
                },
            ],
        );
        let (runner, input_tx, input_rx, mut event_rx) = build_runner_with_store(
            "mock",
            Arc::new(provider),
            vec![Arc::new(MockTool::success("mock", "output"))],
            ExecutionContext::with_test_policy(dir.path().to_path_buf()),
            Arc::clone(&store),
        )
        .await;
        let loop_runner = Arc::clone(&runner);
        let loop_handle =
            tokio::spawn(async move { loop_runner.run_loop("unreconciled", input_rx).await });

        input_tx
            .send(AgentInput::Prompt("run the tool".to_string()))
            .await
            .unwrap();

        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let AgentEvent::Error(message) = event_rx.recv().await.unwrap() {
                    break message;
                }
            }
        })
        .await
        .expect("the actor never reported the fault");
        assert!(
            error.contains("unable to reconcile"),
            "the fault must say the records could not be written: {error}"
        );

        // A prompt now would persist a new state over the one recovery needs,
        // so it is refused rather than accepted onto a broken transcript.
        input_tx
            .send(AgentInput::Prompt("try again".to_string()))
            .await
            .unwrap();
        let refusal = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let AgentEvent::Error(message) = event_rx.recv().await.unwrap() {
                    break message;
                }
            }
        })
        .await
        .expect("the refused prompt produced no terminal event");
        assert!(
            refusal.contains("cannot start a new prompt turn"),
            "{refusal}"
        );

        input_tx.send(AgentInput::ShutdownRequested).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), loop_handle)
            .await
            .expect("the actor did not shut down")
            .unwrap()
            .unwrap();

        // The storage recovers, and a later process resumes the session.
        sqlx::query("DROP TRIGGER reject_tool_replies")
            .execute(&injector)
            .await
            .unwrap();
        let restarted = Arc::new(History::connect(&path).await.unwrap());
        let resumed = restarted
            .resume(SessionSelector::Id("unreconciled".to_string()))
            .await
            .unwrap();

        assert!(
            resumed.entries.contains(&HistoryEntry::ToolCancelled {
                tool_call_id: ToolCallId::new("stranded".to_string()),
                cause: InterruptionCause::ProcessEnded,
            }),
            "resume must close the call the fault could not: {:#?}",
            resumed.entries
        );
    }
}

// ---------------------------------------------------------------------------
// Retrying a provider failure that precedes any use of the response
// ---------------------------------------------------------------------------

/// Drives the real runner against a provider that scripts what each request
/// does. Every behavior asserted here is one the user sees: what reaches the
/// transcript, what the provider was asked, whether the turn ends.
mod provider_retry {
    use super::*;
    use pluto_engine::config::RetryConfig;
    use pluto_engine::providers::{LlmProviderRegistry, StopReason};
    use pluto_engine::registry::Registry;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const SESSION: &str = "retry";

    /// What one provider request does, in the order requests arrive.
    #[derive(Debug)]
    enum Request {
        /// `stream()` itself fails: no stream ever exists.
        Refuse(ProviderError),
        /// A stream that yields these items and then ends.
        Stream(Vec<std::result::Result<StreamEvent, ProviderError>>),
    }

    #[derive(Debug)]
    struct FlakyProvider {
        script: Mutex<VecDeque<Request>>,
        requests: AtomicUsize,
    }

    impl FlakyProvider {
        fn new(script: Vec<Request>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
                requests: AtomicUsize::new(0),
            })
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    impl Named for FlakyProvider {
        fn name(&self) -> &'static str {
            "flaky"
        }
    }

    #[async_trait]
    impl LlmProvider for FlakyProvider {
        async fn stream(
            &self,
            _history: &[Message],
            _tools: &[serde_json::Value],
            _options: LlmRequestOptions,
        ) -> std::result::Result<TokenStream, ProviderError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            // Past the end of the script is a non-retryable error, so an
            // unexpected extra request fails the test instead of hanging it.
            let next = self.script.lock().unwrap().pop_front().unwrap_or_else(|| {
                Request::Refuse(ProviderError::Configuration {
                    provider: "flaky".to_string(),
                    message: "the script has no request left".to_string(),
                })
            });
            match next {
                Request::Refuse(error) => Err(error),
                Request::Stream(items) => Ok(Box::pin(stream! {
                    for item in items {
                        yield item;
                    }
                })),
            }
        }
    }

    #[derive(Debug)]
    struct NoopTool;

    impl Named for NoopTool {
        fn name(&self) -> &'static str {
            "repeat"
        }
    }

    #[async_trait]
    impl Tool for NoopTool {
        fn description(&self) -> &'static str {
            "does nothing, repeatedly"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: pluto_engine::tools::ExecutionGrant,
        ) -> std::result::Result<ToolOutput, ToolError> {
            Ok("ok".to_string().into())
        }
    }

    struct Session {
        runner: Arc<AgentRunner>,
        input_tx: mpsc::Sender<AgentInput>,
        event_rx: mpsc::Receiver<AgentEvent>,
        _loop: tokio::task::JoinHandle<std::result::Result<(), pluto_engine::agent::AgentError>>,
    }

    /// Short enough to keep the suite fast, long enough to be a real wait.
    fn fast() -> RetryConfig {
        RetryConfig::new(3, 1, 2).unwrap()
    }

    async fn start(
        provider: Arc<FlakyProvider>,
        budget: PromptTurnBudget,
        retry: RetryConfig,
    ) -> Session {
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register("flaky", provider);
        let mut tools: ToolRegistry = Registry::new();
        tools.add(Arc::new(NoopTool));
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(256);
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(256);
        let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
            name: "retrying".to_string(),
            provider: "flaky".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            budget,
            max_history_bytes: None,
        });
        let runner = Arc::new(
            AgentRunner::new(
                Arc::new(History::in_memory().await.unwrap()),
                providers,
                tools,
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                event_tx,
                input_tx.clone(),
                spec,
            )
            .with_retry_policy(retry),
        );
        let loop_runner = Arc::clone(&runner);
        let handle = tokio::spawn(async move { loop_runner.run_loop(SESSION, input_rx).await });
        input_tx
            .send(AgentInput::Prompt("go".to_string()))
            .await
            .unwrap();
        Session {
            runner,
            input_tx,
            event_rx,
            _loop: handle,
        }
    }

    impl Session {
        /// Events up to and including the first one `stop` accepts.
        async fn until(&mut self, stop: impl Fn(&AgentEvent) -> bool) -> Vec<AgentEvent> {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut seen = Vec::new();
                loop {
                    let event = self.event_rx.recv().await.expect("actor event");
                    let done = stop(&event);
                    seen.push(event);
                    if done {
                        break seen;
                    }
                }
            })
            .await
            .expect("the turn did not reach the awaited event")
        }

        async fn until_terminal(&mut self) -> Vec<AgentEvent> {
            self.until(|event| {
                matches!(
                    event,
                    AgentEvent::PromptTurnComplete { .. }
                        | AgentEvent::Error(_)
                        | AgentEvent::BudgetExhausted { .. }
                        | AgentEvent::PromptTurnCancelled
                )
            })
            .await
        }
    }

    /// An upstream's own 500, reported inside a 200 stream.
    fn upstream_500() -> ProviderError {
        ProviderError::Protocol {
            provider: "flaky".to_string(),
            message: "the provider reported an error mid-stream: Upstream error from \
                      OpenInference: Internal server error"
                .to_string(),
        }
    }

    fn text_reply(text: &str) -> Request {
        Request::Stream(vec![
            Ok(StreamEvent::TextChunk(text.to_string())),
            Ok(StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: None,
            }),
        ])
    }

    fn text_chunks(events: &[AgentEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::TextChunk(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn retry_notices(events: &[AgentEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Progress(text) if text.contains("Retrying") => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn errors(events: &[AgentEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Error(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_transient_error_before_any_output_is_retried_without_duplicating_the_reply() {
        let provider = FlakyProvider::new(vec![
            Request::Stream(vec![Err(upstream_500())]),
            text_reply("hello"),
        ]);
        // One model request: a retry charged to the budget would stop the turn.
        let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 2);
        assert!(matches!(
            events.last(),
            Some(AgentEvent::PromptTurnComplete { response }) if response == "hello"
        ));
        assert_eq!(text_chunks(&events), ["hello"], "{events:?}");
        assert!(errors(&events).is_empty(), "{events:?}");
        assert_eq!(retry_notices(&events).len(), 1, "{events:?}");
        let assistant: Vec<_> = session
            .runner
            .history(SESSION)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| message.role == Role::Assistant)
            .collect();
        assert_eq!(assistant.len(), 1, "{assistant:?}");
        assert_eq!(assistant[0].content, "hello");
    }

    // The retry stays inside one model-request budget tick, while source
    // usage records every provider attempt. A budget of two is exhausted by
    // the third logical model request after three provider attempts.
    #[tokio::test]
    async fn a_retry_is_not_charged_to_the_model_request_budget() {
        let calls_a_tool = |id: &str| {
            Request::Stream(vec![
                Ok(StreamEvent::ToolCalls(vec![ToolCall {
                    id: id.into(),
                    name: "repeat".to_string(),
                    args: "{}".into(),
                }])),
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::ToolCalls,
                    usage: None,
                }),
            ])
        };
        let provider = FlakyProvider::new(vec![
            Request::Stream(vec![Err(upstream_500())]),
            calls_a_tool("c1"),
            calls_a_tool("c2"),
        ]);
        let mut session = start(provider.clone(), model_request_budget(2), fast()).await;

        let events = session.until_terminal().await;

        let Some(AgentEvent::BudgetExhausted { kind, usage, .. }) = events.last() else {
            panic!("expected the budget to be exhausted: {events:?}");
        };
        assert_eq!(*kind, BudgetKind::ModelRequests);
        assert_eq!(
            usage.model_requests, 3,
            "all provider attempts are source work: {usage:?}"
        );
        assert_eq!(provider.requests(), 3);
    }

    #[tokio::test]
    async fn a_failure_reported_as_a_stream_event_is_retried_too() {
        let provider = FlakyProvider::new(vec![
            Request::Stream(vec![Ok(StreamEvent::Error(upstream_500()))]),
            text_reply("recovered"),
        ]);
        let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 2);
        assert_eq!(text_chunks(&events), ["recovered"]);
    }

    /// A rate limit arrives before any stream exists.
    #[tokio::test]
    async fn a_request_refused_before_streaming_is_retried() {
        let provider = FlakyProvider::new(vec![
            Request::Refuse(ProviderError::RateLimited {
                provider: "flaky".to_string(),
                retry_after: String::new(),
            }),
            text_reply("through"),
        ]);
        let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 2);
        assert_eq!(text_chunks(&events), ["through"]);
        assert_eq!(retry_notices(&events).len(), 1);
    }

    #[tokio::test]
    async fn every_attempt_failing_ends_the_turn_after_exactly_max_attempts() {
        let provider = FlakyProvider::new(vec![
            Request::Stream(vec![Err(upstream_500())]),
            Request::Stream(vec![Err(upstream_500())]),
            Request::Stream(vec![Err(upstream_500())]),
            text_reply("one request too many"),
        ]);
        let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 3);
        assert_eq!(retry_notices(&events).len(), 2, "{events:?}");
        let errors = errors(&events);
        assert_eq!(errors.len(), 1, "{events:?}");
        assert!(errors[0].contains("Upstream error from OpenInference"));
        assert!(matches!(
            session.runner.state(SESSION).await.unwrap(),
            AgentState::Faulted(_)
        ));
    }

    #[tokio::test]
    async fn one_attempt_turns_retrying_off() {
        let provider = FlakyProvider::new(vec![
            Request::Stream(vec![Err(upstream_500())]),
            text_reply("never requested"),
        ]);
        let mut session = start(
            provider.clone(),
            model_request_budget(1),
            RetryConfig::new(1, 1, 1).unwrap(),
        )
        .await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 1);
        assert!(retry_notices(&events).is_empty());
        assert_eq!(errors(&events).len(), 1);
    }

    /// Once any part of the response has been used, an error is final and the
    /// partial turn is kept — the behavior before retrying existed. Each case
    /// sends a different kind of "something already left the task"; the
    /// second request is scripted to succeed so a wrongly granted retry shows
    /// as a completed turn instead of an error.
    async fn assert_final_after(
        first: Vec<std::result::Result<StreamEvent, ProviderError>>,
    ) -> (Session, Vec<AgentEvent>) {
        let provider = FlakyProvider::new(vec![
            Request::Stream(first),
            text_reply("SHOULD NOT BE REQUESTED"),
        ]);
        let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 1, "{events:?}");
        assert!(retry_notices(&events).is_empty(), "{events:?}");
        assert_eq!(errors(&events).len(), 1, "{events:?}");
        assert!(matches!(
            session.runner.state(SESSION).await.unwrap(),
            AgentState::Faulted(_)
        ));
        (session, events)
    }

    #[tokio::test]
    async fn an_error_after_text_is_final_and_the_partial_turn_is_saved() {
        let (session, events) = assert_final_after(vec![
            Ok(StreamEvent::TextChunk("partial".to_string())),
            Err(upstream_500()),
        ])
        .await;

        assert_eq!(text_chunks(&events), ["partial"]);
        let history = session.runner.history(SESSION).await.unwrap();
        assert!(
            history
                .iter()
                .any(|message| message.role == Role::Assistant && message.content == "partial"),
            "{history:?}"
        );
    }

    /// `assistant_text` is still empty while a tool call is being drafted, so
    /// a check on it alone would retry here and show the user a second,
    /// different draft.
    #[tokio::test]
    async fn an_error_after_a_tool_call_draft_is_final() {
        assert_final_after(vec![
            Ok(StreamEvent::ToolCallDraft(ToolCallDraft {
                index: 0,
                name: "write_file".to_string(),
                args_bytes: 10,
            })),
            Err(upstream_500()),
        ])
        .await;
    }

    #[tokio::test]
    async fn an_error_after_reasoning_is_final() {
        assert_final_after(vec![
            Ok(StreamEvent::ReasoningChunk("weighing it".to_string())),
            Err(upstream_500()),
        ])
        .await;
    }

    /// Nothing is sent for an assembled call, yet a retry would discard it.
    #[tokio::test]
    async fn an_error_after_an_assembled_tool_call_is_final() {
        assert_final_after(vec![
            Ok(StreamEvent::ToolCalls(vec![ToolCall {
                id: "c1".into(),
                name: "repeat".to_string(),
                args: "{}".into(),
            }])),
            Err(upstream_500()),
        ])
        .await;
    }

    /// Statuses through the real runner, not only the predicate: 4xx other than
    /// 408 and 429 mean the request itself is wrong.
    #[tokio::test]
    async fn only_transient_http_statuses_are_retried() {
        for (status, retried) in [
            (400, false),
            (401, false),
            (404, false),
            (408, true),
            (429, true),
            (500, true),
            (503, true),
        ] {
            let provider = FlakyProvider::new(vec![
                Request::Refuse(ProviderError::Rejected {
                    provider: "flaky".to_string(),
                    status,
                    message: "rejected".to_string(),
                    hint: String::new(),
                }),
                text_reply("second request"),
            ]);
            let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

            let events = session.until_terminal().await;

            assert_eq!(
                provider.requests(),
                if retried { 2 } else { 1 },
                "HTTP {status}: {events:?}"
            );
            assert_eq!(
                errors(&events).is_empty(),
                retried,
                "HTTP {status}: {events:?}"
            );
        }
    }

    /// A misconfiguration cannot be retried into working, so it is reported at
    /// once rather than after a backoff.
    #[tokio::test]
    async fn a_configuration_error_is_not_retried() {
        let provider = FlakyProvider::new(vec![
            Request::Refuse(ProviderError::Configuration {
                provider: "flaky".to_string(),
                message: "missing base_url".to_string(),
            }),
            text_reply("never requested"),
        ]);
        let mut session = start(provider.clone(), model_request_budget(1), fast()).await;

        let events = session.until_terminal().await;

        assert_eq!(provider.requests(), 1);
        assert_eq!(errors(&events).len(), 1);
    }

    #[tokio::test]
    async fn cancelling_during_the_backoff_is_prompt_and_makes_no_further_request() {
        let provider = FlakyProvider::new(vec![
            Request::Stream(vec![Err(upstream_500())]),
            text_reply("must not be requested"),
        ]);
        // 5 to 10 seconds of backoff: far longer than the assertion allows.
        let mut session = start(
            provider.clone(),
            model_request_budget(1),
            RetryConfig::new(3, 10_000, 10_000).unwrap(),
        )
        .await;
        session
            .until(|event| matches!(event, AgentEvent::Progress(text) if text.contains("Retrying")))
            .await;

        let cancelled_at = Instant::now();
        session
            .input_tx
            .send(AgentInput::CancelRequested)
            .await
            .unwrap();
        let events = session
            .until(|event| matches!(event, AgentEvent::PromptTurnCancelled))
            .await;

        assert!(
            cancelled_at.elapsed() < Duration::from_secs(1),
            "cancellation waited out the backoff: {:?}",
            cancelled_at.elapsed()
        );
        assert!(errors(&events).is_empty(), "{events:?}");
        assert_eq!(provider.requests(), 1);
        assert_eq!(
            session.runner.state(SESSION).await.unwrap(),
            AgentState::Idle
        );
    }
}
