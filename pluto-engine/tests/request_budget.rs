//! Requests whose estimated size cannot fit the model window fail before any
//! provider call.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pluto_engine::agent::{
    Agent, AgentEvent, AgentInput, AgentRunner, AgentSelection, ContextSnapshot, PromptTurnBudget,
    ResolvedHistoryBudget, SpecResolver, ToolFilter,
};
use pluto_engine::config::CompactionMode;
use pluto_engine::history::{History, Message, Role};
use pluto_engine::providers::{
    LlmProvider, LlmProviderRegistry, LlmRequestOptions, ProviderError, StopReason, StreamEvent,
    TokenStream,
};
use pluto_engine::registry::{Named, Registry};
use pluto_engine::tools::{ExecutionContext, PlanItem, PlanStatus, ToolRegistry, build_registry};
use tokio::sync::mpsc;

const SESSION: &str = "request-budget";
const WINDOW: u32 = 32_000;

#[derive(Debug, Default)]
struct Recording {
    requests: Mutex<Vec<Vec<Message>>>,
    schema_bytes: Mutex<usize>,
    /// Streams one chunk and never finishes, to hold a turn open.
    hold_open: std::sync::atomic::AtomicBool,
}

#[derive(Debug)]
struct RecordingProvider(Arc<Recording>);

impl Named for RecordingProvider {
    fn name(&self) -> &'static str {
        "mock"
    }
}

#[async_trait]
impl LlmProvider for RecordingProvider {
    async fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
        _options: LlmRequestOptions,
    ) -> Result<TokenStream, ProviderError> {
        *self.0.schema_bytes.lock().unwrap() = serde_json::to_vec(tools).unwrap().len();
        self.0.requests.lock().unwrap().push(history.to_vec());
        let hold_open = self.0.hold_open.load(std::sync::atomic::Ordering::SeqCst);
        Ok(Box::pin(async_stream::stream! {
            yield Ok(StreamEvent::TextChunk("ok".to_string()));
            if hold_open {
                std::future::pending::<()>().await;
            }
            yield Ok(StreamEvent::Done { stop_reason: StopReason::EndTurn, usage: None });
        }))
    }
}

#[derive(Debug, Clone)]
struct SizedAgent {
    name: &'static str,
    prompt_bytes: usize,
    window: u32,
    explicit: Option<usize>,
}

impl SizedAgent {
    fn automatic(prompt_bytes: usize, window: u32) -> Self {
        Self {
            name: "test",
            prompt_bytes,
            window,
            explicit: None,
        }
    }

    fn arc(self) -> Arc<dyn Agent> {
        let prompt = "p".repeat(self.prompt_bytes);
        Arc::new(Built {
            agent: self,
            prompt,
        })
    }
}

#[derive(Debug)]
struct Built {
    agent: SizedAgent,
    prompt: String,
}

impl Agent for Built {
    fn name(&self) -> &str {
        self.agent.name
    }

    fn provider_id(&self) -> &str {
        "mock"
    }

    fn system_prompt(&self) -> &str {
        &self.prompt
    }

    fn allowed_tools(&self) -> ToolFilter {
        ToolFilter::All
    }

    fn prompt_turn_budget(&self) -> PromptTurnBudget {
        PromptTurnBudget::default()
    }

    fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
        self.agent.explicit.map_or(
            ResolvedHistoryBudget::Automatic,
            ResolvedHistoryBudget::Explicit,
        )
    }

    fn automatic_budget_inputs(&self) -> (u32, Option<u32>) {
        (self.agent.window, None)
    }
}

/// `test` fits every window used here. `medium` fits the large one only, and
/// `huge` fits neither. Model `small` shrinks the window.
fn resolver() -> SpecResolver {
    Arc::new(|selection: &AgentSelection| {
        let window = if selection.model == "small" {
            8_000
        } else {
            200_000
        };
        let (name, prompt_bytes) = match selection.agent.as_str() {
            "test" => ("test", 100),
            "medium" => ("medium", 30_000),
            "huge" => ("huge", 600_000),
            other => return Err(format!("unknown agent: {other}").into()),
        };
        Ok(SizedAgent {
            name,
            prompt_bytes,
            window,
            explicit: None,
        }
        .arc())
    })
}

struct Harness {
    runner: Arc<AgentRunner>,
    recording: Arc<Recording>,
    input_tx: mpsc::Sender<AgentInput>,
    events: mpsc::Receiver<AgentEvent>,
    actor: tokio::task::JoinHandle<pluto_engine::agent::Result<()>>,
}

impl Harness {
    async fn start(agent: Arc<dyn Agent>) -> Self {
        Self::start_with_tools(agent, ToolRegistry::new()).await
    }

    async fn start_with_tools(agent: Arc<dyn Agent>, tools: ToolRegistry) -> Self {
        let recording = Arc::new(Recording::default());
        let mut providers: LlmProviderRegistry = Registry::new();
        providers.register("mock", Arc::new(RecordingProvider(Arc::clone(&recording))));
        let (event_tx, events) = mpsc::channel(1_024);
        let (input_tx, input_rx) = mpsc::channel(64);
        let runner = Arc::new(
            AgentRunner::new(
                Arc::new(History::in_memory().await.unwrap()),
                providers,
                tools,
                ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
                event_tx,
                input_tx.clone(),
                agent,
            )
            .with_spec_resolver(resolver()),
        );
        let loop_runner = Arc::clone(&runner);
        let actor = tokio::spawn(async move { loop_runner.run_loop(SESSION, input_rx).await });
        Self {
            runner,
            recording,
            input_tx,
            events,
            actor,
        }
    }

    async fn wait_for<T>(&mut self, mut pick: impl FnMut(&AgentEvent) -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = self.events.recv().await.expect("event channel closed");
                if let Some(value) = pick(&event) {
                    return value;
                }
            }
        })
        .await
        .expect("timed out waiting for the expected event")
    }

    async fn submit(&self, text: &str) {
        self.input_tx
            .send(AgentInput::Prompt(text.to_string()))
            .await
            .unwrap();
    }

    /// Submit a prompt and wait for the turn to complete or fail.
    async fn turn(&mut self, text: &str) -> Result<ContextSnapshot, String> {
        self.submit(text).await;
        let mut snapshot = None;
        self.wait_for(|event| match event {
            AgentEvent::ContextSnapshot(seen) => {
                snapshot = Some(seen.clone());
                None
            }
            AgentEvent::PromptTurnComplete { .. } => Some(Ok(())),
            AgentEvent::Error(error) => Some(Err(error.clone())),
            _ => None,
        })
        .await?;
        Ok(snapshot.expect("a request was sized"))
    }

    fn requests(&self) -> Vec<Vec<Message>> {
        self.recording.requests.lock().unwrap().clone()
    }

    async fn stop(self) {
        self.input_tx
            .send(AgentInput::ShutdownRequested)
            .await
            .unwrap();
        self.actor.await.unwrap().unwrap();
    }
}

/// The documented arithmetic, restated for a model with no advertised output.
fn cap(window: usize, overhead_bytes: usize) -> usize {
    let output = (window / 4).min(32_768);
    let safety = (window / 100).clamp(1_024, 8_192);
    (window - output - safety - overhead_bytes.div_ceil(3)) * 3
}

async fn measured_overhead(prompt_bytes: usize) -> usize {
    let mut harness = Harness::start(SizedAgent::automatic(prompt_bytes, WINDOW).arc()).await;
    let snapshot = harness.turn("probe").await.unwrap();
    harness.stop().await;
    usize::try_from(snapshot.overhead_bytes.unwrap()).unwrap()
}

fn explicit(bytes: usize) -> Arc<dyn Agent> {
    SizedAgent {
        explicit: Some(bytes),
        ..SizedAgent::automatic(100, WINDOW)
    }
    .arc()
}

#[tokio::test]
async fn overhead_that_leaves_too_little_history_fails_before_any_request() {
    let mut harness = Harness::start(SizedAgent::automatic(70_000, WINDOW).arc()).await;

    let error = harness.turn("go").await.unwrap_err();

    for part in [
        "invalid agent configuration",
        "32000 tokens",
        "less than 4096 bytes",
        "base prompt 70000",
        "system message ",
        "tool schemas 2",
        "plan 0",
        "larger context window",
        "estimates",
    ] {
        assert!(error.contains(part), "missing {part:?}: {error}");
    }
    assert!(harness.requests().is_empty());
    harness.stop().await;
}

/// The smallest usable history is 4 KiB, not merely a positive number.
#[tokio::test]
async fn the_history_floor_is_four_kibibytes() {
    let fixed = measured_overhead(100).await - 100;
    let history_tokens = |prompt: usize| cap(WINDOW as usize, fixed + prompt) / 3;
    let mut prompt = 60_000;
    while history_tokens(prompt) >= 4_096_usize.div_ceil(3) {
        prompt += 1;
    }

    let mut over = Harness::start(SizedAgent::automatic(prompt, WINDOW).arc()).await;
    over.turn("go").await.unwrap_err();
    assert!(over.requests().is_empty());
    over.stop().await;

    let mut under = Harness::start(SizedAgent::automatic(prompt - 3, WINDOW).arc()).await;
    under.turn("go").await.unwrap();
    assert_eq!(under.requests().len(), 1);
    under.stop().await;
}

#[tokio::test]
async fn an_explicit_budget_passes_at_the_cap_and_fails_one_byte_above_it() {
    let with_tools = |budget| Harness::start_with_tools(explicit(budget), build_registry());
    let mut probe = with_tools(4_096).await;
    probe.turn("probe").await.unwrap();
    let schema_bytes = *probe.recording.schema_bytes.lock().unwrap();
    assert!(schema_bytes > 1_000, "the schemas must weigh on the cap");
    // A message is sized as its content plus 32 bytes of framing.
    let cap = cap(
        WINDOW as usize,
        probe.requests()[0][0].content.len() + 32 + schema_bytes,
    );
    probe.stop().await;

    let mut at_cap = with_tools(cap).await;
    let snapshot = at_cap.turn("go").await.unwrap();
    assert_eq!(snapshot.history_budget_bytes, Some(cap as u64));
    assert_eq!(at_cap.requests().len(), 1);
    at_cap.stop().await;

    let mut above = with_tools(cap + 1).await;
    let error = above.turn("go").await.unwrap_err();
    for part in [
        format!("max_history_bytes = {}", cap + 1),
        format!("cap of {cap} bytes"),
        "estimates".to_string(),
    ] {
        assert!(error.contains(&part), "missing {part:?}: {error}");
    }
    assert!(above.requests().is_empty());
    above.stop().await;
}

#[tokio::test]
async fn an_explicit_budget_below_the_cap_still_trims_to_it() {
    const BUDGET: usize = 8 * 1024;
    let mut harness = Harness::start(explicit(BUDGET)).await;
    for index in 0..6 {
        harness
            .runner
            .record_prompt(SESSION, &format!("{index}{}", "h".repeat(3_000)))
            .await
            .unwrap();
    }

    let snapshot = harness.turn("latest").await.unwrap();

    assert_eq!(snapshot.history_budget_bytes, Some(BUDGET as u64));
    let request = harness.requests().remove(0);
    let history: Vec<_> = request.iter().filter(|m| m.role != Role::System).collect();
    let bytes: usize = history.iter().map(|m| m.content.len()).sum();
    assert!(bytes <= BUDGET, "{bytes}");
    assert!(history.len() < 7, "nothing was trimmed");
    assert_eq!(history.last().unwrap().content, "latest");
    harness.stop().await;
}

#[tokio::test]
async fn the_plan_counts_against_an_explicit_budget() {
    let cap = cap(WINDOW as usize, measured_overhead(100).await);
    let mut harness = Harness::start(explicit(cap)).await;
    harness
        .runner
        .execution_context()
        .plan_handle()
        .replace(vec![PlanItem {
            content: "Write the report".to_string(),
            status: PlanStatus::Pending,
        }]);

    let error = harness.turn("go").await.unwrap_err();

    assert!(error.contains("plan "), "{error}");
    assert!(!error.contains("plan 0."), "{error}");
    assert!(harness.requests().is_empty());
    harness.stop().await;
}

#[tokio::test]
async fn compaction_off_leaves_an_automatic_budget_unbounded() {
    let mut harness = Harness::start(SizedAgent::automatic(70_000, WINDOW).arc()).await;
    harness.runner.set_compaction_mode(CompactionMode::Off);

    let snapshot = harness.turn("go").await.unwrap();

    assert_eq!(snapshot.history_budget_bytes, None);
    assert_eq!(harness.requests().len(), 1);
    harness.runner.set_agent("huge").await.unwrap();
    harness.turn("again").await.unwrap();
    assert_eq!(harness.requests().len(), 2);
    harness.stop().await;
}

#[tokio::test]
async fn compaction_off_still_checks_an_explicit_budget() {
    let mut harness = Harness::start(explicit(1_000_000)).await;
    harness.runner.set_compaction_mode(CompactionMode::Off);

    harness.turn("go").await.unwrap_err();

    assert!(harness.requests().is_empty());
    harness.stop().await;
}

#[tokio::test]
async fn a_rejected_model_switch_keeps_the_old_model_usable() {
    let mut harness = Harness::start(SizedAgent::automatic(100, 200_000).arc()).await;
    harness.runner.set_agent("medium").await.unwrap();
    let before = harness.runner.selection();

    harness.runner.request_model_switch("small").await.unwrap();

    let reason = harness
        .wait_for(|event| match event {
            AgentEvent::ModelSwitchRejected { reason, .. } => Some(reason.clone()),
            AgentEvent::ModelSwitchAccepted { .. } => panic!("the switch was accepted"),
            _ => None,
        })
        .await;
    assert!(reason.contains("8000 tokens"), "{reason}");
    assert_eq!(harness.runner.selection(), before);
    let snapshot = harness.turn("go").await.unwrap();
    assert_eq!(snapshot.context_window_tokens, Some(200_000));
    assert_eq!(harness.requests().len(), 1);
    harness.stop().await;
}

#[tokio::test]
async fn a_rejected_agent_switch_keeps_the_old_agent_usable() {
    let mut harness = Harness::start(SizedAgent::automatic(100, 200_000).arc()).await;
    let before = harness.runner.selection();

    harness.runner.request_agent_switch("huge").await.unwrap();

    let reason = harness
        .wait_for(|event| match event {
            AgentEvent::AgentSwitchRejected { reason, .. } => Some(reason.clone()),
            AgentEvent::AgentSwitchAccepted { .. } => panic!("the switch was accepted"),
            _ => None,
        })
        .await;
    assert!(reason.contains("agent 'huge'"), "{reason}");
    assert_eq!(harness.runner.selection(), before);
    harness.turn("go").await.unwrap();
    assert_eq!(harness.requests()[0][0].role, Role::System);
    assert!(harness.requests()[0][0].content.len() < 10_000);
    harness.stop().await;
}

/// `huge` fits no model and `medium` does not fit `small`, so every single
/// change from `(huge, small)` lands on another pair that does not fit.
#[tokio::test]
async fn an_oversized_selection_can_be_left_one_change_at_a_time() {
    let mut harness = Harness::start(
        SizedAgent {
            name: "huge",
            prompt_bytes: 600_000,
            window: 8_000,
            explicit: None,
        }
        .arc(),
    )
    .await;
    harness.runner.set_model("small").await.unwrap();

    harness.runner.request_agent_switch("medium").await.unwrap();
    harness
        .wait_for(|event| match event {
            AgentEvent::AgentSwitchAccepted { .. } => Some(()),
            AgentEvent::AgentSwitchRejected { reason, .. } => panic!("{reason}"),
            _ => None,
        })
        .await;
    harness.turn("too big").await.unwrap_err();
    assert!(harness.requests().is_empty());

    harness.runner.set_model("large").await.unwrap();
    harness.turn("go").await.unwrap();
    assert_eq!(harness.requests().len(), 1);

    harness.runner.set_agent("huge").await.unwrap_err();
    harness.stop().await;
}

/// The queued switch fitted when it was requested, and a model switch made it
/// oversized before the turn ended.
#[tokio::test]
async fn a_queued_switch_is_checked_again_when_it_is_applied() {
    let mut harness = Harness::start(SizedAgent::automatic(100, 200_000).arc()).await;
    harness
        .recording
        .hold_open
        .store(true, std::sync::atomic::Ordering::SeqCst);
    harness.submit("go").await;
    harness
        .wait_for(|event| matches!(event, AgentEvent::TextChunk(_)).then_some(()))
        .await;
    harness.runner.request_agent_switch("medium").await.unwrap();
    harness
        .wait_for(|event| matches!(event, AgentEvent::AgentSwitchQueued { .. }).then_some(()))
        .await;
    harness.runner.set_model("small").await.unwrap();

    harness
        .input_tx
        .send(AgentInput::CancelRequested)
        .await
        .unwrap();

    harness
        .wait_for(|event| match event {
            AgentEvent::AgentSwitchRejected { .. } => Some(()),
            AgentEvent::AgentSwitchAccepted { .. } => panic!("the switch was accepted"),
            _ => None,
        })
        .await;
    assert_eq!(harness.runner.selection().agent, "test");
    harness
        .recording
        .hold_open
        .store(false, std::sync::atomic::Ordering::SeqCst);
    harness.turn("again").await.unwrap();
    assert_eq!(harness.requests().len(), 2);
    harness.stop().await;
}
