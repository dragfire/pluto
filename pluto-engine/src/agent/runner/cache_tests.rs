//! What the provider prompt cache relies on, driven through the runner loop.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::agent::{
    Agent, AgentEvent, AgentRunner, AgentSpec, PromptTurnBudget, ResolvedHistoryBudget, ToolFilter,
};
use crate::config::{CompactionMode, InstructionsConfig, RetryConfig};
use crate::context::{ContextAssembler, message_bytes};
use crate::history::History;
use crate::instructions::runner_tests::{Harness, Step, Workspace};
use crate::providers::{StopReason, StreamEvent, TokenUsage};
use crate::store::{
    Message, Role, assert_extends, first_divergence, flatten_identified, msg_bytes,
};

/// The request without its trailing plan message, and that message.
fn split_plan(request: &[Message]) -> (&[Message], Option<&str>) {
    match request.split_last() {
        Some((last, rest)) if !rest.is_empty() && last.role == Role::System => {
            (rest, Some(&last.content))
        }
        _ => (request, None),
    }
}

fn assert_append_only(requests: &[Vec<Message>]) {
    for (index, pair) in requests.windows(2).enumerate() {
        let (previous, _) = split_plan(&pair[0]);
        let (next, _) = split_plan(&pair[1]);
        assert_extends(previous, next, &format!("request {}", index + 1));
        assert!(next.len() > previous.len(), "request {}", index + 1);
    }
}

fn assert_keys_sorted(value: &Value) {
    match value {
        Value::Object(map) => {
            let keys: Vec<&String> = map.keys().collect();
            assert!(keys.is_sorted(), "unsorted schema keys: {keys:?}");
            map.values().for_each(assert_keys_sorted);
        }
        Value::Array(items) => items.iter().for_each(assert_keys_sorted),
        _ => {}
    }
}

fn stubs(request: &[Message]) -> usize {
    request
        .iter()
        .filter(|message| message.content.contains("cleared to fit"))
        .count()
}

#[tokio::test]
async fn untrimmed_turns_append_under_a_fixed_system_message_and_tools_field() {
    let ws = Workspace::new();
    ws.write("AGENTS.md", "ROOT_BEFORE")
        .write("a/AGENTS.md", "NESTED_BEFORE")
        .write("a/one.txt", "one")
        .write("a/two.txt", "two")
        .write("b/AGENTS.md", "LATER_BEFORE")
        .write("b/one.txt", "three");
    let mut harness = Harness::plain(&ws).await;

    harness.call(vec![ws.read("a/one.txt")]).await;
    ws.write("AGENTS.md", "ROOT_AFTER")
        .write("a/AGENTS.md", "NESTED_AFTER");
    harness
        .turn(vec![
            Step::Calls(vec![ws.read("a/two.txt")]),
            Step::Calls(vec![ws.read("b/one.txt"), ws.read("a/one.txt")]),
            Step::Text,
        ])
        .await;
    ws.write("b/AGENTS.md", "LATER_AFTER");
    harness.call(vec![ws.read("b/one.txt")]).await;

    let requests = harness.requests();
    assert_eq!(requests.len(), 7);
    assert_append_only(&requests);

    let last = requests.last().unwrap();
    assert!(last[0].content.contains("ROOT_BEFORE"));
    let sent = String::from_utf8(msg_bytes(last)).unwrap();
    assert!(sent.contains("NESTED_BEFORE") && sent.contains("LATER_BEFORE"));
    assert!(!sent.contains("_AFTER"), "{sent}");

    let tools = harness.tool_payloads();
    assert_eq!(tools.len(), requests.len());
    for (index, payload) in tools.iter().enumerate() {
        assert_eq!(
            String::from_utf8_lossy(payload),
            String::from_utf8_lossy(&tools[0]),
            "tools field of request {index}"
        );
    }
    let schemas: Vec<Value> = serde_json::from_slice(&tools[0]).unwrap();
    assert!(!schemas.is_empty());
    schemas.iter().for_each(assert_keys_sorted);
    let names: Vec<&str> = schemas
        .iter()
        .map(|schema| schema["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.is_sorted(), "{names:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_plan_change_moves_only_the_tail_system_message() {
    let ws = Workspace::new();
    ws.write("file.txt", "x");
    let mut harness = Harness::plain(&ws).await;
    let plan = |items: &[&str]| {
        let items: Vec<Value> = items
            .iter()
            .map(|content| json!({ "content": content, "status": "pending" }))
            .collect();
        Step::Calls(vec![("update_plan", json!({ "items": items }))])
    };

    harness
        .turn(vec![
            Step::Calls(vec![ws.read("file.txt")]),
            plan(&["first step"]),
            plan(&["second step"]),
            Step::Calls(vec![ws.read("file.txt")]),
            plan(&[]),
            Step::Text,
        ])
        .await;

    let requests = harness.requests();
    let expected = [
        None,
        None,
        Some("first step"),
        Some("second step"),
        Some("second step"),
        None,
    ];
    assert_eq!(requests.len(), expected.len());
    for (index, (request, expected)) in requests.iter().zip(expected).enumerate() {
        let (history, plan) = split_plan(request);
        match expected {
            Some(item) => assert!(
                plan.is_some_and(|plan| plan.contains(item)),
                "request {index}: {plan:?}"
            ),
            None => assert_eq!(plan, None, "request {index}"),
        }
        // System message, prompt, then one call and one result per earlier step.
        assert_eq!(history.len(), 2 + 2 * index, "request {index}");
        assert_eq!(
            request.iter().filter(|m| m.role == Role::System).count(),
            1 + usize::from(expected.is_some()),
            "request {index}"
        );
    }
    assert_append_only(&requests);
    harness.shutdown().await;
}

#[tokio::test]
async fn compaction_keeps_the_system_message_and_requests_append_again_after_it() {
    let ws = Workspace::new();
    for i in 0..10 {
        ws.write(&format!("big{i}.txt"), "filler line\n".repeat(500));
    }
    ws.write("small.txt", "x");
    let mut harness = Harness::new(
        ws.context(),
        ws.snapshot(&InstructionsConfig::default()),
        Some(48 * 1024),
        CompactionMode::Summarize,
    )
    .await;
    let compactions = |harness: &Harness| {
        harness
            .seen_events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ContextCompacted { .. }))
            .count()
    };

    for i in 0..10 {
        harness.call(vec![ws.read(&format!("big{i}.txt"))]).await;
        if compactions(&harness) > 0 {
            break;
        }
    }
    harness.call(vec![ws.read("small.txt")]).await;
    harness.call(vec![ws.read("small.txt")]).await;

    assert_eq!(compactions(&harness), 1);
    let requests = harness.requests();
    // `requests` leaves the summarization request out, and so must the reports.
    let usage_reports = harness
        .seen_events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::StreamUsage { .. } | AgentEvent::RequestUsageUnreported
            )
        })
        .count();
    assert_eq!(usage_reports, requests.len());
    let checkpointed = requests
        .iter()
        .position(|request| {
            request
                .iter()
                .any(|m| m.content.starts_with("## Task and constraints"))
        })
        .expect("the fixture must compact");
    assert!(
        requests.len() - checkpointed > 4,
        "requests must follow the checkpoint"
    );
    for request in &requests {
        assert_eq!(request[0], requests[0][0]);
        assert_eq!(stubs(request), 0, "the fixture must compact, not trim");
    }
    assert_append_only(&requests[..checkpointed]);
    assert!(
        first_divergence(&requests[checkpointed - 1], &requests[checkpointed])
            .is_some_and(|index| index > 0)
    );
    assert_append_only(&requests[checkpointed..]);
    harness.shutdown().await;
}

/// The same script run unbounded and under a budget, so each budgeted request
/// can be attributed to the trim that produced it.
struct Trimmed {
    requests: Vec<Vec<Message>>,
    /// Messages the trim elided or dropped, per request.
    touched: Vec<usize>,
    dropped: Vec<usize>,
    /// Steps of the trim target the untrimmed history had crossed.
    steps: Vec<usize>,
}

async fn trimmed_session(turns: usize) -> Trimmed {
    const BUDGET: usize = 32 * 1024;
    let ws = Workspace::new();
    for i in 0..turns * 10 {
        ws.write(&format!("f{i:03}.txt"), "filler line\n".repeat(150));
    }
    let snapshot = ws.snapshot(&InstructionsConfig::default());
    let mut runs = Vec::new();
    for (budget, mode) in [
        (None, CompactionMode::Off),
        (Some(BUDGET), CompactionMode::Trim),
    ] {
        let mut harness = Harness::new(ws.context(), Arc::clone(&snapshot), budget, mode).await;
        for turn in 0..turns {
            let steps = (0..10)
                .map(|i| Step::Calls(vec![ws.read(&format!("f{:03}.txt", turn * 10 + i))]))
                .chain([Step::Text])
                .collect();
            harness.turn(steps).await;
        }
        let identified = flatten_identified(
            harness
                .history
                .load_identified_entries("nested-session")
                .await
                .unwrap(),
        );
        runs.push((harness.requests(), identified));
        harness.shutdown().await;
    }
    let (requests, _) = runs.pop().unwrap();
    let (untrimmed, identified) = runs.pop().unwrap();
    assert_append_only(&untrimmed);
    assert_eq!(requests.len(), untrimmed.len());

    let mut steps = Vec::new();
    let mut dropped = Vec::new();
    let touched = requests
        .iter()
        .zip(untrimmed)
        .enumerate()
        .map(|(index, (request, mut whole))| {
            let system = whole.remove(0);
            let total: usize = whole.iter().map(message_bytes).sum();
            steps.push(total.saturating_sub(BUDGET).div_ceil(BUDGET / 2));
            let identified_request = identified[..whole.len()].to_vec();
            assert_eq!(
                identified_request
                    .iter()
                    .map(|entry| entry.message.clone())
                    .collect::<Vec<_>>(),
                whole,
                "request {index} against its durable rows"
            );
            let prepared = ContextAssembler {
                system_message: &system.content,
                budget: Some(BUDGET),
                plan: None,
            }
            .assemble_identified(identified_request, 0, true);
            assert_extends(
                &prepared.messages,
                request,
                &format!("request {index} against its own trim"),
            );
            assert_eq!(prepared.messages.len(), request.len());
            dropped.push(prepared.dropped);
            prepared.touched()
        })
        .collect();
    Trimmed {
        requests,
        touched,
        dropped,
        steps,
    }
}

/// Where each request stops repeating the one before it.
fn rewrites(requests: &[Vec<Message>]) -> Vec<(usize, usize)> {
    requests
        .windows(2)
        .enumerate()
        .filter_map(|(index, pair)| first_divergence(&pair[0], &pair[1]).map(|at| (index + 1, at)))
        .collect()
}

#[tokio::test]
async fn while_elision_suffices_a_trim_rewrites_in_steps_and_the_prefix_holds_between() {
    let Trimmed {
        requests, touched, ..
    } = trimmed_session(3).await;

    let rewrites = rewrites(&requests);

    assert!(rewrites.len() >= 2, "{rewrites:?}");
    for &(index, at) in &rewrites {
        assert!(at > 1, "request {index} rewrote message {at}");
        assert!(touched[index] > 0, "request {index} was not trimmed");
        assert!(stubs(&requests[index]) > stubs(&requests[index - 1]));
    }
    for pair in rewrites.windows(2) {
        assert!(pair[1].0 - pair[0].0 >= 7, "{rewrites:?}");
    }
    assert!(touched.last() > Some(&0));
}

#[tokio::test]
async fn past_elision_a_trimmed_request_is_rewritten_only_at_a_step() {
    let Trimmed {
        requests,
        dropped,
        steps,
        ..
    } = trimmed_session(12).await;

    let mut gone = HashSet::new();
    let mut seen = HashSet::new();
    for (index, request) in requests.iter().enumerate() {
        if index > 0 && steps[index] == steps[index - 1] {
            assert_extends(
                &requests[index - 1],
                request,
                &format!("request {index} between steps"),
            );
        }
        let sent: HashSet<&str> = request
            .iter()
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect();
        let returned: Vec<_> = gone.intersection(&sent).collect();
        assert!(returned.is_empty(), "request {index}: {returned:?}");
        gone.extend(seen.difference(&sent).copied());
        seen.extend(sent);
        assert_eq!(request[0], requests[0][0]);
    }
    assert!(!gone.is_empty() && dropped.last() > Some(&0));
    assert!(steps.last() >= Some(&8), "{steps:?}");
}

/// An agent whose window, and so whose automatic budget, a test chooses.
#[derive(Debug)]
struct Windowed(AgentSpec);

const WINDOW_TOKENS: u32 = 40_000;

impl Agent for Windowed {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn provider_id(&self) -> &str {
        self.0.provider_id()
    }
    fn system_prompt(&self) -> &str {
        self.0.system_prompt()
    }
    fn allowed_tools(&self) -> ToolFilter {
        self.0.allowed_tools()
    }
    fn prompt_turn_budget(&self) -> PromptTurnBudget {
        self.0.prompt_turn_budget()
    }
    fn max_history_bytes(&self) -> usize {
        self.0.max_history_bytes()
    }
    fn resolved_history_budget(&self) -> ResolvedHistoryBudget {
        ResolvedHistoryBudget::Automatic
    }
    fn automatic_budget_inputs(&self) -> (u32, Option<u32>) {
        (WINDOW_TOKENS, None)
    }
}

#[tokio::test]
async fn plan_edits_leave_the_trim_budget_of_a_trimmed_session_alone() {
    let ws = Workspace::new();
    for i in 0..60 {
        ws.write(&format!("f{i:02}.txt"), "filler line\n".repeat(200));
    }
    let snapshot = ws.snapshot(&InstructionsConfig::default());
    let steps = || {
        let mut items = Vec::new();
        (0..60)
            .map(|i| {
                if i % 6 != 5 {
                    return Step::Calls(vec![ws.read(&format!("f{i:02}.txt"))]);
                }
                items.push(json!({
                    "content": format!("step {i}: {}", "detail ".repeat(12)),
                    "status": "pending",
                }));
                Step::Calls(vec![("update_plan", json!({ "items": items }))])
            })
            .chain([Step::Text])
            .collect::<Vec<_>>()
    };
    let mut runs = Vec::new();
    let mut seen_events = Vec::new();
    for mode in [CompactionMode::Off, CompactionMode::Trim] {
        let mut harness = Harness::with_agent(
            Arc::new(History::in_memory().await.unwrap()),
            ws.context(),
            Arc::clone(&snapshot),
            Arc::new(Windowed(Harness::spec(None))),
            mode,
        )
        .await;
        harness.turn(steps()).await;
        let identified = flatten_identified(
            harness
                .history
                .load_identified_entries("nested-session")
                .await
                .unwrap(),
        );
        runs.push((harness.requests(), identified));
        seen_events = std::mem::take(&mut harness.seen_events);
        harness.shutdown().await;
    }
    let (trimmed, _) = runs.pop().unwrap();
    let (whole, identified) = runs.pop().unwrap();

    let snapshots: Vec<_> = seen_events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ContextSnapshot(snapshot) => Some(snapshot),
            _ => None,
        })
        .collect();
    let size = |bytes: Option<u64>| usize::try_from(bytes.unwrap()).unwrap();
    let sizing = ResolvedHistoryBudget::automatic_sizing(
        WINDOW_TOKENS,
        None,
        size(snapshots[0].system_prompt_bytes),
        size(snapshots[0].tool_schema_bytes),
        0,
    )
    .unwrap();
    // `/context` keeps reporting the room beside the actual plan.
    let last = snapshots.last().unwrap();
    assert!(size(last.plan_bytes) > 500);
    assert!(size(last.history_budget_bytes) > sizing.trim_budget_bytes);

    assert_eq!(trimmed.len(), whole.len());
    let mut engaged = 0;
    for (index, (request, whole)) in trimmed.iter().zip(&whole).enumerate() {
        let (request, _) = split_plan(request);
        let (whole, _) = split_plan(whole);
        let identified_request = identified[..whole.len() - 1].to_vec();
        assert_eq!(
            identified_request
                .iter()
                .map(|entry| entry.message.clone())
                .collect::<Vec<_>>(),
            whole[1..],
            "untrimmed request {index} against its durable rows"
        );
        let expected = ContextAssembler {
            system_message: &whole[0].content,
            budget: Some(sizing.trim_budget_bytes),
            plan: None,
        }
        .assemble_identified(identified_request, 0, true);
        assert_eq!(request, expected.messages, "request {index}");
        engaged += usize::from(expected.touched() > 0);
    }
    assert!(engaged > 10, "{engaged}");
}

#[tokio::test]
async fn a_session_reloaded_mid_trim_sends_what_an_uninterrupted_one_sends() {
    const BUDGET: usize = 32 * 1024;
    let ws = Workspace::new();
    for i in 0..30 {
        ws.write(&format!("f{i:02}.txt"), "filler line\n".repeat(150));
    }
    let snapshot = ws.snapshot(&InstructionsConfig::default());
    let mut sent = Vec::new();
    for reload in [false, true] {
        let store = tempfile::tempdir().unwrap();
        let database = store.path().join("history.db");
        let open = async || {
            Harness::with_history(
                Arc::new(History::connect(&database).await.unwrap()),
                ws.context(),
                Arc::clone(&snapshot),
                Some(BUDGET),
                CompactionMode::Trim,
            )
            .await
        };
        let mut harness = open().await;
        let steps = (0..30)
            .map(|i| Step::Calls(vec![ws.read(&format!("f{i:02}.txt"))]))
            .chain([Step::Text])
            .collect();
        harness.turn(steps).await;
        if reload {
            harness.shutdown().await;
            harness = open().await;
        }
        harness.turn(vec![Step::Text]).await;
        sent.push(harness.requests().pop().unwrap());
        harness.shutdown().await;
    }

    assert!(stubs(&sent[0]) > 0, "the session must be trimmed");
    assert_eq!(msg_bytes(&sent[0]), msg_bytes(&sent[1]));
}

#[tokio::test]
async fn a_reloaded_session_repeats_its_history_byte_for_byte() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/b/AGENTS.md", "B_RULES")
        .write("a/b/file.txt", "x")
        .write("c/AGENTS.md", "C_RULES")
        .write("c/file.txt", "y");
    let store = tempfile::tempdir().unwrap();
    let database = store.path().join("history.db");
    let open = async || {
        Harness::with_history(
            Arc::new(History::connect(&database).await.unwrap()),
            ws.context(),
            ws.snapshot(&InstructionsConfig::default()),
            None,
            CompactionMode::Trim,
        )
        .await
    };

    let mut first = open().await;
    first
        .call(vec![ws.read("a/b/file.txt"), ws.read("c/file.txt")])
        .await;
    first.call(vec![ws.read("a/b/file.txt")]).await;
    let before = first.requests().pop().unwrap();
    first.shutdown().await;

    let mut second = open().await;
    second.call(vec![ws.read("c/file.txt")]).await;
    let after = second.requests().remove(0);
    second.shutdown().await;

    let sent = String::from_utf8(msg_bytes(&before)).unwrap();
    assert!(sent.contains("A_RULES") && sent.contains("C_RULES"));
    assert_extends(&before, &after, "first request after reload");
    // The reply to that request, and the new prompt.
    assert_eq!(after.len(), before.len() + 2);
}

/// One scripted provider response per request, in order.
#[derive(Debug, Clone, Copy)]
enum Attempt {
    Rejected,
    EndsWithoutDone,
    CachedMiss,
    CacheNotReported,
    FailsAfterText,
    Hangs,
}

#[derive(Debug)]
struct Attempts(std::sync::Mutex<std::collections::VecDeque<Attempt>>);

impl crate::registry::Named for Attempts {
    fn name(&self) -> &'static str {
        "attempts"
    }
}

#[async_trait::async_trait]
impl crate::providers::LlmProvider for Attempts {
    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> crate::providers::Result<crate::providers::TokenStream> {
        let attempt = self.0.lock().unwrap().pop_front().expect("unscripted");
        let rejected = || crate::providers::ProviderError::Rejected {
            provider: "attempts".to_string(),
            status: 503,
            message: "busy".to_string(),
            hint: String::new(),
        };
        if matches!(attempt, Attempt::Rejected) {
            return Err(rejected());
        }
        Ok(Box::pin(async_stream::stream! {
            yield Ok(StreamEvent::TextChunk("text".to_string()));
            match attempt {
                Attempt::Rejected | Attempt::EndsWithoutDone => {}
                Attempt::CachedMiss | Attempt::CacheNotReported => yield Ok(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Some(TokenUsage {
                        input_tokens: 10,
                        cached_input_tokens: matches!(attempt, Attempt::CachedMiss).then_some(0),
                        ..TokenUsage::default()
                    }),
                }),
                Attempt::FailsAfterText => yield Err(rejected()),
                Attempt::Hangs => std::future::pending().await,
            }
        }))
    }
}

#[tokio::test]
async fn only_a_finished_request_reports_usage_and_reports_it_once() {
    let provider = Arc::new(Attempts(std::sync::Mutex::new(
        [
            Attempt::Rejected,
            Attempt::EndsWithoutDone,
            Attempt::CachedMiss,
            Attempt::CacheNotReported,
            Attempt::FailsAfterText,
            Attempt::Hangs,
        ]
        .into(),
    )));
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register("attempts", provider);
    let (event_tx, mut events) = tokio::sync::mpsc::channel(256);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(16);
    let workspace = Workspace::new();
    let runner = Arc::new(
        AgentRunner::new(
            Arc::new(History::in_memory().await.unwrap()),
            providers,
            crate::registry::Registry::new(),
            workspace.context(),
            event_tx,
            input_tx,
            Arc::new(AgentSpec {
                name: "test".to_string(),
                provider: "attempts".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        )
        .with_retry_policy(RetryConfig::new(2, 1, 2).unwrap()),
    );
    let looping = Arc::clone(&runner);
    let running = tokio::spawn(async move { looping.run_loop("reports", input_rx).await });

    let mut reports = Vec::new();
    for turn in [
        "retried",
        "reported",
        "no cache count",
        "failed",
        "cancelled",
    ] {
        runner.prompt(turn.to_string()).await.unwrap();
        let mut seen = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match events.recv().await.expect("the runner is alive") {
                    AgentEvent::StreamUsage {
                        cached_input_tokens,
                        ..
                    } => seen.push(Some(cached_input_tokens)),
                    AgentEvent::RequestUsageUnreported => seen.push(None),
                    AgentEvent::TextChunk(_) if turn == "cancelled" => {
                        runner.cancel().await.unwrap();
                    }
                    AgentEvent::PromptTurnComplete { .. }
                    | AgentEvent::PromptTurnCancelled
                    | AgentEvent::Error(_) => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("the turn ends");
        reports.push((turn, seen));
    }
    running.abort();

    assert_eq!(
        reports,
        [
            ("retried", vec![None]),
            ("reported", vec![Some(Some(0))]),
            ("no cache count", vec![Some(None)]),
            ("failed", vec![]),
            ("cancelled", vec![]),
        ]
    );
}
