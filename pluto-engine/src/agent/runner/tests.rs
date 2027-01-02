use std::collections::VecDeque;
use std::time::SystemTime;

use super::actor::ControlDisposition;
use super::compaction::{
    CompactionContinuation, CompactionHistorySnapshot, await_compaction_continuation,
    most_reclaimable_bytes, request_messages,
};
use super::grants::resolve_grant;
use super::turn::survives_cleanup;
use super::turn::{drain_prompt_turn_inputs, preempts_budget};
use super::{AgentEvent, AgentInput, AgentRunner, CompactionFailure};
use crate::agent::compaction::{SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_SYSTEM_PROMPT};
use crate::agent::protocol::AgentState;
use crate::agent::protocol::LlmPhase;
use crate::agent::protocol::SteerRejection;
use crate::agent::protocol::SteerRequest;
use crate::agent::protocol::SubagentSteerAck;
use crate::agent::protocol::{CompactionBudgetDecision, ContextSnapshot};
use crate::identity::OperationId;
use crate::providers::ProviderError;
use crate::providers::ToolCallId;
use crate::store::HistoryStore as _;
use crate::tools::{
    ApprovalPolicy, ApprovalReason, ExecutionPolicy, GrantKey, GrantResolution, GrantScope,
    PermissionRule,
};
use async_stream::stream;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
#[derive(Debug, Clone)]
struct ProbeRequest {
    history: Vec<crate::history::Message>,
    options: crate::providers::LlmRequestOptions,
}

#[derive(Debug, Default)]
struct CompactionProbe {
    requests: std::sync::Mutex<Vec<ProbeRequest>>,
    summary_failure: Option<&'static str>,
}

const COMPACTION_PROVIDER_SENTINEL: &str = "COMPACTION_PROVIDER_DETAIL_SENTINEL";

impl crate::registry::Named for CompactionProbe {
    fn name(&self) -> &'static str {
        "compaction-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for CompactionProbe {
    async fn stream(
        &self,
        history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let is_summary = history
            .first()
            .is_some_and(|message| message.content == SUMMARY_SYSTEM_PROMPT);
        self.requests.lock().unwrap().push(ProbeRequest {
            history: history.to_vec(),
            options,
        });
        if is_summary && let Some(message) = self.summary_failure {
            return Err(crate::providers::ProviderError::Protocol {
                provider: "compaction-probe".to_string(),
                message: message.to_string(),
            });
        }
        let response = if is_summary {
            format!(
                "## Task and constraints\n{}",
                "The repeated prompt is active work; preserve decisions and next steps. ".repeat(8)
            )
        } else {
            "Continued from the current context.".to_string()
        };
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk(response));
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: None,
            });
        }))
    }
}
#[derive(Debug, Default)]
struct BlockingSummaryProbe {
    calls: std::sync::atomic::AtomicUsize,
    summary_started: tokio::sync::Notify,
}

#[derive(Debug)]
struct RunnerDropProbe(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for RunnerDropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
struct TimeoutCompactionProbe {
    requests: std::sync::Mutex<Vec<ProbeRequest>>,
    dropped_streams: Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::registry::Named for TimeoutCompactionProbe {
    fn name(&self) -> &'static str {
        "timeout-compaction-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for TimeoutCompactionProbe {
    async fn stream(
        &self,
        history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let is_summary = history
            .first()
            .is_some_and(|message| message.content == SUMMARY_SYSTEM_PROMPT);
        self.requests.lock().unwrap().push(ProbeRequest {
            history: history.to_vec(),
            options,
        });
        if is_summary {
            let dropped_streams = self.dropped_streams.clone();
            return Ok(Box::pin(stream! {
                let _drop_probe = RunnerDropProbe(dropped_streams);
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    yield Ok(crate::providers::StreamEvent::TextChunk("partial summary".to_string()));
                }
            }));
        }
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk(
                "continued after summary timeout".to_string(),
            ));
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: None,
            });
        }))
    }
}

impl crate::registry::Named for BlockingSummaryProbe {
    fn name(&self) -> &'static str {
        "blocking-summary-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for BlockingSummaryProbe {
    async fn stream(
        &self,
        history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let is_summary = history
            .first()
            .is_some_and(|message| message.content == SUMMARY_SYSTEM_PROMPT);
        if is_summary {
            self.summary_started.notify_one();
        }
        Ok(Box::pin(stream! {
            if is_summary {
                std::future::pending::<()>().await;
            } else {
                yield Ok(crate::providers::StreamEvent::TextChunk(
                    "unexpected ordinary request".to_string(),
                ));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            }
        }))
    }
}
fn probe_message(
    role: crate::history::Role,
    content: impl Into<String>,
) -> crate::history::Message {
    crate::history::Message {
        role,
        content: content.into(),
        tool_call_id: None,
        tool_calls: Vec::new(),
        reasoning: None,
        tool_status: None,
    }
}

async fn run_probe_turn(
    session_id: &'static str,
    store: Arc<crate::history::History>,
    provider: Arc<CompactionProbe>,
) -> (Vec<ProbeRequest>, Vec<ContextSnapshot>) {
    let run = run_probe_turns(session_id, store, provider, 1, None).await;
    (run.requests, run.snapshots)
}

#[derive(Debug, Default)]
struct ProbeRun {
    requests: Vec<ProbeRequest>,
    snapshots: Vec<ContextSnapshot>,
    compacting: usize,
    compacted: usize,
    failures: usize,
}

async fn run_probe_turns(
    session_id: &'static str,
    store: Arc<crate::history::History>,
    provider: Arc<CompactionProbe>,
    turn_count: usize,
    max_history_bytes: Option<usize>,
) -> ProbeRun {
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register("compaction-probe", provider.clone());
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(AgentRunner::new(
        store,
        providers,
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "compaction-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes,
        }),
    ));
    let running = runner.clone();
    let loop_task = tokio::spawn(async move { running.run_loop(session_id, input_rx).await });
    let mut run = ProbeRun::default();
    for turn in 0..turn_count {
        input_tx
            .send(AgentInput::Prompt(format!("new turn {turn}")))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event_rx.recv().await {
                    Some(AgentEvent::ContextSnapshot(snapshot)) => run.snapshots.push(snapshot),
                    Some(AgentEvent::ContextCompacting) => run.compacting += 1,
                    Some(AgentEvent::ContextCompacted { .. }) => run.compacted += 1,
                    Some(AgentEvent::ContextCompactionFailed { .. }) => run.failures += 1,
                    Some(AgentEvent::PromptTurnComplete { .. }) => break,
                    Some(_) => {}
                    None => break,
                }
            }
        })
        .await
        .expect("the probe turn should complete");
    }
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
    run.requests = provider.requests.lock().unwrap().clone();
    run
}

async fn run_worker_turn(
    runner: Arc<AgentRunner>,
    session_id: &'static str,
    input_tx: mpsc::Sender<AgentInput>,
    mut input_rx: mpsc::Receiver<AgentInput>,
    model_silence_timeout: Duration,
) -> (usize, mpsc::Receiver<AgentInput>) {
    let worker = runner.spawn_llm_task(
        session_id,
        input_tx,
        tokio_util::sync::CancellationToken::new(),
        super::LlmTaskControls {
            model_silence_timeout,
            attempts: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            requirements: Default::default(),
            token_ceiling: None,
            source_usage: Arc::new(std::sync::Mutex::new(crate::agent::BudgetUsage::default())),
        },
    );
    let mut compaction_starts = 0;
    loop {
        match tokio::time::timeout(Duration::from_secs(30), input_rx.recv())
            .await
            .expect("the worker should finish")
            .expect("the worker input channel should remain open")
        {
            AgentInput::CompactionStarted { decision, .. } => {
                compaction_starts += 1;
                if let Some(decision) = decision {
                    decision
                        .send(CompactionBudgetDecision::Proceed)
                        .expect("the worker waits for the budget decision");
                }
            }
            AgentInput::CompactionFinished {
                continue_turn: Some(continue_turn),
                ..
            } => {
                continue_turn
                    .send(true)
                    .expect("the worker waits for the finish decision");
            }
            AgentInput::CompactionFinished { .. } => {}
            AgentInput::LlmCompleted { .. } => break,
            AgentInput::LlmFailed(error) => panic!("the worker failed: {error}"),
            AgentInput::LlmCancelled => panic!("the worker was cancelled"),
            _ => {}
        }
    }
    worker.await.unwrap().unwrap();
    (compaction_starts, input_rx)
}

#[test]
fn a_summary_span_never_parts_a_result_from_its_attachment() {
    use super::compaction::summarizable_len;
    let entry = |id: i64, entry| crate::store::IdentifiedHistoryEntry {
        id: crate::history::MessageId::from(id),
        entry,
    };
    let mut result = probe_message(crate::history::Role::Tool, "body");
    result.tool_call_id = Some("c".to_string());
    let span = [
        selected_user(1, "go"),
        entry(2, crate::history::HistoryEntry::Message(result)),
        entry(
            3,
            crate::history::HistoryEntry::Attachment {
                tool_call_id: "c".into(),
                content: "rules ".repeat(100),
            },
        ),
    ];

    assert_eq!(summarizable_len(&span, 0, usize::MAX), 3);
    assert_eq!(summarizable_len(&span, 0, 200), 1);
}

fn selected_user(id: i64, text: &str) -> crate::store::IdentifiedHistoryEntry {
    crate::store::IdentifiedHistoryEntry {
        id: crate::history::MessageId::from(id),
        entry: crate::history::HistoryEntry::Message(crate::history::Message {
            role: crate::history::Role::User,
            content: text.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }),
    }
}

#[tokio::test]
async fn the_most_reclaimable_is_what_the_shortest_summary_reclaims() {
    use crate::agent::compaction::SUMMARY_MIN_BYTES;
    use crate::history::{History, Role};

    let prompts: [&[usize]; 4] = [&[0], &[0, 4], &[0, 4, 9], &[2, 3]];
    let store = History::in_memory().await.unwrap();
    for (case, prompts) in prompts.iter().enumerate() {
        for covered_before in [None, Some(1), Some(5)] {
            for covered in 1..=9 {
                let name = format!("{case} {covered_before:?} {covered}");
                for index in 0..12 {
                    let role = if prompts.contains(&index) {
                        Role::User
                    } else {
                        Role::Assistant
                    };
                    let message = probe_message(role, "x".repeat(100 << (index % 5)));
                    store.save_message(&name, message).await.unwrap();
                }
                let ids: Vec<_> = store
                    .load_identified_entries(&name)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|entry| entry.id)
                    .collect();
                if let Some(before) = covered_before {
                    if before >= covered {
                        continue;
                    }
                    let summary = "y".repeat(3_000);
                    store
                        .save_checkpoint(&name, ids[before], &summary)
                        .await
                        .unwrap();
                }
                let history = store.load_compacted(&name).await.unwrap();
                let selected = covered - covered_before.map_or(0, |before| before + 1) + 1;
                let selected = history.tail[..selected].to_vec();
                assert_eq!(selected.last().unwrap().id, ids[covered]);
                let (active, history) = request_messages(history, false);

                let most = most_reclaimable_bytes(&active, &history, &selected);

                let summary = "z".repeat(SUMMARY_MIN_BYTES);
                store
                    .save_checkpoint(&name, ids[covered], &summary)
                    .await
                    .unwrap();
                let (after, _) =
                    request_messages(store.load_compacted(&name).await.unwrap(), false);
                let bytes = |messages: &[crate::store::IdentifiedMessage]| {
                    let messages = messages.iter().map(|entry| &entry.message);
                    messages.map(crate::context::message_bytes).sum::<usize>()
                };
                let reclaimed = bytes(&active).saturating_sub(bytes(&after));
                assert_eq!(most, reclaimed, "{name}");
            }
        }
    }
}

#[tokio::test]
async fn a_summary_is_requested_only_if_it_can_reclaim_the_minimum() {
    use crate::agent::compaction::{SUMMARY_MIN_BYTES, min_reclaim_bytes};
    use crate::history::{History, Role};

    let budget = 48 * 1024;
    for (missing, summaries) in [(1, 0), (0, 1)] {
        let store = Arc::new(History::in_memory().await.unwrap());
        let coverable = "x".repeat(min_reclaim_bytes(budget) + SUMMARY_MIN_BYTES - missing);
        let old = [
            (Role::User, "task".to_string()),
            (Role::Assistant, coverable),
        ];
        let recent = (0..11).map(|_| (Role::Assistant, "tail ".repeat(450)));
        for (role, content) in old.into_iter().chain(recent) {
            let message = probe_message(role, content);
            store.save_message("limit", message).await.unwrap();
        }
        let provider = Arc::new(CompactionProbe::default());
        let run = run_probe_turns("limit", store, provider, 1, Some(budget)).await;
        let pressure = run.snapshots[0].active_pressure_bytes;
        assert!(pressure > (budget / 100 * 70 / 2) as u64, "{pressure}");
        assert_eq!(run.compacting, summaries, "{missing} bytes missing");
        assert_eq!(run.requests.len(), 1 + summaries);
    }
}

#[tokio::test]
async fn prompt_only_deferral_uses_store_boundaries_and_allows_new_covered_rows() {
    let pinned_only = Arc::new(crate::history::History::in_memory().await.unwrap());
    pinned_only
        .save_message(
            "pinned-only",
            probe_message(crate::history::Role::User, "opening task"),
        )
        .await
        .unwrap();
    pinned_only
        .save_message(
            "pinned-only",
            probe_message(crate::history::Role::User, "newer tail task"),
        )
        .await
        .unwrap();
    for _ in 0..10 {
        pinned_only
            .save_message(
                "pinned-only",
                probe_message(
                    crate::history::Role::Assistant,
                    "recent work ".repeat(4_500),
                ),
            )
            .await
            .unwrap();
    }
    let pinned_only_provider = Arc::new(CompactionProbe::default());
    let (requests, snapshots) =
        run_probe_turn("pinned-only", pinned_only, pinned_only_provider).await;
    assert_eq!(requests.len(), 1);
    assert_ne!(requests[0].history[0].content, SUMMARY_SYSTEM_PROMPT);
    assert!(snapshots[0].active_pressure_bytes > snapshots[0].compaction_threshold_bytes.unwrap());

    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    store
        .save_message(
            "duplicate-after-checkpoint",
            probe_message(crate::history::Role::User, "same opening task"),
        )
        .await
        .unwrap();
    store
        .save_message(
            "duplicate-after-checkpoint",
            probe_message(
                crate::history::Role::Assistant,
                "covered work ".repeat(4_500),
            ),
        )
        .await
        .unwrap();
    let previous_boundary = store
        .checkpoint_boundary("duplicate-after-checkpoint", 0)
        .await
        .unwrap()
        .unwrap();
    store
        .save_checkpoint(
            "duplicate-after-checkpoint",
            previous_boundary,
            "Earlier decisions remain active.",
        )
        .await
        .unwrap();
    store
        .save_message(
            "duplicate-after-checkpoint",
            probe_message(
                crate::history::Role::Assistant,
                "new coverable work ".repeat(10_000),
            ),
        )
        .await
        .unwrap();
    store
        .save_message(
            "duplicate-after-checkpoint",
            probe_message(crate::history::Role::User, "same opening task"),
        )
        .await
        .unwrap();
    store
        .save_message(
            "duplicate-after-checkpoint",
            probe_message(crate::history::Role::User, "newer tail task"),
        )
        .await
        .unwrap();
    for _ in 0..10 {
        store
            .save_message(
                "duplicate-after-checkpoint",
                probe_message(
                    crate::history::Role::Assistant,
                    "recent work ".repeat(4_500),
                ),
            )
            .await
            .unwrap();
    }

    let provider = Arc::new(CompactionProbe::default());
    let run = run_probe_turns(
        "duplicate-after-checkpoint",
        store.clone(),
        provider,
        1,
        Some(256 * 1024),
    )
    .await;
    let requests = run.requests;
    let snapshots = run.snapshots;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].history[0].content, SUMMARY_SYSTEM_PROMPT);
    assert!(snapshots[0].active_pressure_bytes > snapshots[0].compaction_threshold_bytes.unwrap());
    assert_eq!(
        requests[0].options.max_output_tokens,
        Some(SUMMARY_MAX_OUTPUT_TOKENS)
    );
    assert_eq!(
        requests[0]
            .history
            .iter()
            .filter(|message| {
                message.role == crate::history::Role::User && message.content == "same opening task"
            })
            .count(),
        2
    );
    assert!(
        store
            .load_compacted("duplicate-after-checkpoint")
            .await
            .unwrap()
            .checkpoint
            .is_some()
    );
}

#[tokio::test]
async fn an_unreclaimable_tail_skips_summary_spend_and_a_coverable_prefix_uses_one_summary() {
    let budget = 48 * 1024;
    let unreclaimable = Arc::new(crate::history::History::in_memory().await.unwrap());
    for (role, content) in [
        (crate::history::Role::User, "opening task".to_string()),
        (crate::history::Role::Assistant, "setup".to_string()),
        (crate::history::Role::User, "covered followup".to_string()),
    ] {
        unreclaimable
            .save_message("unreclaimable-tail", probe_message(role, content))
            .await
            .unwrap();
    }
    for _ in 0..12 {
        unreclaimable
            .save_message(
                "unreclaimable-tail",
                probe_message(crate::history::Role::Assistant, "tail ".repeat(700)),
            )
            .await
            .unwrap();
    }
    let provider = Arc::new(CompactionProbe::default());
    let run = run_probe_turns(
        "unreclaimable-tail",
        unreclaimable,
        provider,
        2,
        Some(budget),
    )
    .await;
    assert_eq!(run.requests.len(), 2);
    assert!(run.requests.iter().all(|request| {
        request
            .history
            .first()
            .is_none_or(|message| message.content != SUMMARY_SYSTEM_PROMPT)
    }));
    assert_eq!(run.compacting, 0);
    assert_eq!(run.compacted, 0);
    assert_eq!(run.failures, 0);
    assert!(run.snapshots[0].active_pressure_bytes > (budget * 70 / 100) as u64);

    let coverable = Arc::new(crate::history::History::in_memory().await.unwrap());
    coverable
        .save_message(
            "coverable-prefix",
            probe_message(crate::history::Role::User, "opening task"),
        )
        .await
        .unwrap();
    coverable
        .save_message(
            "coverable-prefix",
            probe_message(
                crate::history::Role::Assistant,
                "coverable work ".repeat(2_000),
            ),
        )
        .await
        .unwrap();
    coverable
        .save_message(
            "coverable-prefix",
            probe_message(crate::history::Role::User, "covered followup"),
        )
        .await
        .unwrap();
    for _ in 0..12 {
        coverable
            .save_message(
                "coverable-prefix",
                probe_message(crate::history::Role::Assistant, "tail ".repeat(100)),
            )
            .await
            .unwrap();
    }
    let provider = Arc::new(CompactionProbe::default());
    let run = run_probe_turns("coverable-prefix", coverable, provider, 1, Some(budget)).await;
    assert_eq!(run.requests.len(), 2);
    assert_eq!(run.requests[0].history[0].content, SUMMARY_SYSTEM_PROMPT);
    assert_eq!(run.compacting, 1);
    assert_eq!(run.compacted, 1);
    assert_eq!(run.failures, 0);
}

#[tokio::test]
async fn an_unreclaimable_tail_sends_no_reservation_on_two_small_growth_requests() {
    let budget: usize = 48 * 1024;
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    for (role, content) in [
        (crate::history::Role::User, "opening task".to_string()),
        (
            crate::history::Role::Assistant,
            "small covered work".to_string(),
        ),
        (crate::history::Role::User, "covered followup".to_string()),
    ] {
        store
            .save_message("no-reservation", probe_message(role, content))
            .await
            .unwrap();
    }
    for _ in 0..12 {
        store
            .save_message(
                "no-reservation",
                probe_message(crate::history::Role::Assistant, "tail ".repeat(700)),
            )
            .await
            .unwrap();
    }
    let provider = Arc::new(CompactionProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register("compaction-probe", provider.clone());
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(AgentRunner::new(
        store.clone(),
        providers,
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "compaction-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: Some(budget),
        }),
    ));

    store
        .save_message(
            "no-reservation",
            probe_message(crate::history::Role::User, "first current turn"),
        )
        .await
        .unwrap();
    let (first_starts, input_rx) = run_worker_turn(
        runner.clone(),
        "no-reservation",
        input_tx.clone(),
        input_rx,
        Duration::from_secs(5),
    )
    .await;
    store
        .save_message(
            "no-reservation",
            probe_message(crate::history::Role::User, "second current turn"),
        )
        .await
        .unwrap();
    let (second_starts, _) = run_worker_turn(
        runner.clone(),
        "no-reservation",
        input_tx,
        input_rx,
        Duration::from_secs(5),
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();

    assert_eq!((first_starts, second_starts), (0, 0));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        request
            .history
            .first()
            .is_none_or(|message| message.content != SUMMARY_SYSTEM_PROMPT)
    }));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ContextCompacting))
            .count(),
        0
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ContextCompactionFailed { .. }))
            .count(),
        0
    );
}

#[tokio::test]
async fn a_huge_opening_prompt_is_retained_in_the_reclaim_projection() {
    let budget = 48 * 1024;
    let opening = "opening ".repeat(2_500);

    let without_checkpoint = Arc::new(crate::history::History::in_memory().await.unwrap());
    without_checkpoint
        .save_message(
            "huge-opening-no-checkpoint",
            probe_message(crate::history::Role::User, opening.clone()),
        )
        .await
        .unwrap();
    for _ in 0..12 {
        without_checkpoint
            .save_message(
                "huge-opening-no-checkpoint",
                probe_message(crate::history::Role::Assistant, "tail ".repeat(240)),
            )
            .await
            .unwrap();
    }
    let provider = Arc::new(CompactionProbe::default());
    let run = run_probe_turns(
        "huge-opening-no-checkpoint",
        without_checkpoint,
        provider,
        1,
        Some(budget),
    )
    .await;
    assert_eq!(run.requests.len(), 1);
    assert!(
        run.requests[0]
            .history
            .iter()
            .any(|message| message.content == opening)
    );
    assert_eq!(run.compacting, 0);

    let with_checkpoint = Arc::new(crate::history::History::in_memory().await.unwrap());
    with_checkpoint
        .save_message(
            "huge-opening-with-checkpoint",
            probe_message(crate::history::Role::User, opening.clone()),
        )
        .await
        .unwrap();
    with_checkpoint
        .save_message(
            "huge-opening-with-checkpoint",
            probe_message(crate::history::Role::Assistant, "earlier covered work"),
        )
        .await
        .unwrap();
    let initial_boundary = with_checkpoint
        .checkpoint_boundary("huge-opening-with-checkpoint", 0)
        .await
        .unwrap()
        .unwrap();
    with_checkpoint
        .save_checkpoint(
            "huge-opening-with-checkpoint",
            initial_boundary,
            "Short earlier checkpoint.",
        )
        .await
        .unwrap();
    for _ in 0..13 {
        with_checkpoint
            .save_message(
                "huge-opening-with-checkpoint",
                probe_message(crate::history::Role::Assistant, "tail ".repeat(240)),
            )
            .await
            .unwrap();
    }
    let provider = Arc::new(CompactionProbe::default());
    let run = run_probe_turns(
        "huge-opening-with-checkpoint",
        with_checkpoint.clone(),
        provider,
        1,
        Some(budget),
    )
    .await;
    assert_eq!(run.requests.len(), 1);
    assert!(
        run.requests[0]
            .history
            .iter()
            .any(|message| message.content == opening)
    );
    assert_eq!(run.compacting, 0);
    let compacted = with_checkpoint
        .load_compacted("huge-opening-with-checkpoint")
        .await
        .unwrap();
    assert_eq!(compacted.pinned[0].message.content, opening);
    assert_eq!(
        compacted.checkpoint.unwrap().content,
        "Short earlier checkpoint."
    );
}

#[tokio::test]
async fn an_overall_summary_timeout_trims_and_sends_the_main_request_once() {
    let budget = 48 * 1024;
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    store
        .save_message(
            "overall-timeout",
            probe_message(crate::history::Role::User, "opening task"),
        )
        .await
        .unwrap();
    store
        .save_message(
            "overall-timeout",
            probe_message(
                crate::history::Role::Assistant,
                "coverable work ".repeat(2_500),
            ),
        )
        .await
        .unwrap();
    store
        .save_message(
            "overall-timeout",
            probe_message(crate::history::Role::User, "covered followup"),
        )
        .await
        .unwrap();
    for _ in 0..12 {
        store
            .save_message(
                "overall-timeout",
                probe_message(crate::history::Role::Assistant, "tail ".repeat(240)),
            )
            .await
            .unwrap();
    }
    store
        .save_message(
            "overall-timeout",
            probe_message(crate::history::Role::User, "current turn"),
        )
        .await
        .unwrap();

    let provider = Arc::new(TimeoutCompactionProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register("timeout-compaction-probe", provider.clone());
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(AgentRunner::new(
        store,
        providers,
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "timeout-compaction-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: Some(budget),
        }),
    ));

    // Real time: a paused clock runs ahead while SQLite works on its own thread.
    let (compaction_starts, _) = run_worker_turn(
        runner.clone(),
        "overall-timeout",
        input_tx,
        input_rx,
        Duration::from_secs(1),
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
    let failures: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ContextCompactionFailed {
                reason,
                elided,
                dropped,
            } => Some((reason, *elided, *dropped)),
            _ => None,
        })
        .collect();
    let requests = provider.requests.lock().unwrap();

    assert_eq!(compaction_starts, 1);
    assert_eq!(
        provider
            .dropped_streams
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].history[0].content, SUMMARY_SYSTEM_PROMPT);
    assert_ne!(requests[1].history[0].content, SUMMARY_SYSTEM_PROMPT);
    assert_eq!(failures.len(), 1);
    let CompactionFailure::Provider(detail) = failures[0].0 else {
        panic!("expected one provider timeout, got {:?}", failures[0].0);
    };
    assert!(detail.contains("finish the whole response"), "{detail}");
    assert!(detail.contains("within 3 seconds"), "{detail}");
    assert!(
        failures[0].1 + failures[0].2 > 0,
        "the fallback must trim history"
    );
}

#[tokio::test]
async fn ineffective_checkpoints_do_not_spend_the_runner_failure_budget() {
    let (event_tx, _event_rx) = mpsc::channel(8);
    let (input_tx, _input_rx) = mpsc::channel(8);
    let runner = AgentRunner::new(
        Arc::new(crate::history::History::in_memory().await.unwrap()),
        crate::registry::Registry::new(),
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "unused".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    let budget = 800_000;

    for history_bytes in [100_000, 200_000, 400_000] {
        assert!(
            runner
                .compaction_retry
                .lock()
                .unwrap()
                .may_attempt(history_bytes)
        );
        let history_snapshot = CompactionHistorySnapshot {
            durable_history_bytes: history_bytes,
            protected_prefix_len: 0,
            active_checkpoint_id: None,
            checkpoint_covers_through_id: None,
            active_summary_covered_entries: None,
        };
        let _attempt = runner.compaction_failed(
            "retry-policy",
            Vec::new(),
            history_snapshot,
            budget,
            CompactionFailure::Ineffective {
                reclaimed_bytes: budget / 5,
                required_bytes: budget / 4,
            },
        );
        let mut retry = runner
            .compaction_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!retry.abandoned());
        assert!(!retry.take_abandoned_notice());
    }
    assert!(runner.compaction_retry.lock().unwrap().may_attempt(500_000));
}

fn capture_runner_compaction_failure(payload_logging: bool) -> (String, String) {
    let mut failure_detail = None;
    let captured = crate::log_capture::capture(|| {
        let _setting = crate::providers::forced_payload_logging::force(payload_logging);
        tracing::warn!(
            session_id = NEIGHBORING_COMPACTION_LOG_SESSION,
            failure_kind = "ineffective",
            "context summarization did not produce an effective request; trimming instead"
        );
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let session_id = COMPACTION_LOG_SESSION;
                let store = Arc::new(crate::history::History::in_memory().await.unwrap());
                store
                    .save_message(
                        session_id,
                        probe_message(crate::history::Role::User, "opening task"),
                    )
                    .await
                    .unwrap();
                store
                    .save_message(
                        session_id,
                        probe_message(
                            crate::history::Role::Assistant,
                            "covered work ".repeat(4_500),
                        ),
                    )
                    .await
                    .unwrap();
                let covered_through = store
                    .checkpoint_boundary(session_id, 0)
                    .await
                    .unwrap()
                    .unwrap();
                store
                    .save_checkpoint(
                        session_id,
                        covered_through,
                        "Earlier decisions remain active.",
                    )
                    .await
                    .unwrap();
                store
                    .save_message(
                        session_id,
                        probe_message(crate::history::Role::User, "opening task"),
                    )
                    .await
                    .unwrap();
                store
                    .save_message(
                        session_id,
                        probe_message(
                            crate::history::Role::Assistant,
                            "coverable work ".repeat(9_500),
                        ),
                    )
                    .await
                    .unwrap();
                store
                    .save_message(
                        session_id,
                        probe_message(crate::history::Role::User, "newer tail task"),
                    )
                    .await
                    .unwrap();
                for _ in 0..10 {
                    store
                        .save_message(
                            session_id,
                            probe_message(
                                crate::history::Role::Assistant,
                                "recent work ".repeat(4_500),
                            ),
                        )
                        .await
                        .unwrap();
                }

                let provider = Arc::new(CompactionProbe {
                    summary_failure: Some(COMPACTION_PROVIDER_SENTINEL),
                    ..Default::default()
                });
                let mut providers: crate::providers::LlmProviderRegistry =
                    crate::registry::Registry::new();
                providers.register("compaction-probe", provider);
                let (event_tx, mut event_rx) = mpsc::channel(256);
                let (input_tx, input_rx) = mpsc::channel(256);
                let runner = Arc::new(AgentRunner::new(
                    store,
                    providers,
                    crate::registry::Registry::new(),
                    crate::tools::ExecutionContext::with_test_policy(
                        std::env::current_dir().unwrap(),
                    ),
                    event_tx,
                    input_tx.clone(),
                    Arc::new(crate::agent::AgentSpec {
                        name: "test".to_string(),
                        provider: "compaction-probe".to_string(),
                        system_prompt: "You are a test agent.".to_string(),
                        tools: crate::agent::ToolFilter::All,
                        budget: crate::agent::PromptTurnBudget::default(),
                        max_history_bytes: Some(256 * 1024),
                    }),
                ));
                let running = Arc::clone(&runner);
                let loop_task =
                    tokio::spawn(async move { running.run_loop(session_id, input_rx).await });
                input_tx
                    .send(AgentInput::Prompt("continue".to_string()))
                    .await
                    .unwrap();
                failure_detail = Some(
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            match event_rx.recv().await {
                                Some(AgentEvent::ContextCompactionFailed { reason, .. }) => {
                                    break reason.message();
                                }
                                Some(AgentEvent::PromptTurnComplete { .. }) => {
                                    panic!("prompt completed without a compaction failure")
                                }
                                Some(AgentEvent::Error(error)) => {
                                    panic!("runner errored before reporting compaction: {error}")
                                }
                                Some(_) => {}
                                None => panic!("runner event channel closed before completion"),
                            }
                        }
                    })
                    .await
                    .expect("the runner should fail summary generation"),
                );
                runner.shutdown().await.unwrap();
                loop_task.await.unwrap().unwrap();
            });
    });
    (
        captured,
        failure_detail.expect("the runner emitted compaction detail"),
    )
}

#[test]
fn compaction_provider_fault_details_stay_out_of_default_logs() {
    let (default_log, failure_detail) = capture_runner_compaction_failure(false);
    let default_warnings = compaction_warnings_for_session(&default_log, COMPACTION_LOG_SESSION);
    assert_eq!(default_warnings.len(), 1, "{default_log}");
    assert!(
        default_warnings[0].contains("failure_kind=\"provider\""),
        "{}",
        default_warnings[0]
    );
    assert!(
        !default_warnings[0].contains(COMPACTION_PROVIDER_SENTINEL),
        "provider detail leaked into the default warning: {}",
        default_warnings[0]
    );
    assert!(
        failure_detail.contains(COMPACTION_PROVIDER_SENTINEL),
        "the emitted ContextCompactionFailed detail lost the provider message: {failure_detail}"
    );

    let (payload_log, payload_failure_detail) = capture_runner_compaction_failure(true);
    let payload_warnings = compaction_warnings_for_session(&payload_log, COMPACTION_LOG_SESSION);
    assert_eq!(payload_warnings.len(), 1, "{payload_log}");
    assert!(
        payload_warnings[0].contains(COMPACTION_PROVIDER_SENTINEL),
        "explicit payload logging omitted provider detail: {}",
        payload_warnings[0]
    );
    assert_eq!(payload_failure_detail, failure_detail);
}

#[tokio::test]
async fn cancelling_a_summary_request_sends_no_followup_provider_request() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    store
        .save_message(
            "cancel-summary",
            probe_message(crate::history::Role::User, "opening"),
        )
        .await
        .unwrap();
    store
        .save_message(
            "cancel-summary",
            probe_message(
                crate::history::Role::Assistant,
                "selected work ".repeat(10_000),
            ),
        )
        .await
        .unwrap();
    store
        .save_message(
            "cancel-summary",
            probe_message(crate::history::Role::User, "newer tail task"),
        )
        .await
        .unwrap();
    for _ in 0..10 {
        store
            .save_message(
                "cancel-summary",
                probe_message(
                    crate::history::Role::Assistant,
                    "recent work ".repeat(4_500),
                ),
            )
            .await
            .unwrap();
    }

    let provider = Arc::new(BlockingSummaryProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register("blocking-summary-probe", provider.clone());
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(AgentRunner::new(
        store.clone(),
        providers,
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "blocking-summary-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: Some(256 * 1024),
        }),
    ));
    let running = runner.clone();
    let loop_task = tokio::spawn(async move { running.run_loop("cancel-summary", input_rx).await });
    let summary_started = provider.summary_started.notified();
    input_tx
        .send(AgentInput::Prompt("new turn".to_string()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), summary_started)
        .await
        .expect("the summary provider call should start");
    runner.cancel().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(event_rx.recv().await, Some(AgentEvent::PromptTurnCancelled)) {
                break;
            }
        }
    })
    .await
    .expect("cancellation should close the prompt turn");
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(
        store
            .load_compacted("cancel-summary")
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancellation_while_waiting_for_compaction_ack_stops_before_primary_request() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    for (role, content) in [
        (crate::history::Role::User, "opening".to_string()),
        (
            crate::history::Role::Assistant,
            "selected work ".repeat(10_000),
        ),
        (crate::history::Role::User, "newer tail task".to_string()),
    ] {
        store
            .save_message("finish-ack-cancel", probe_message(role, content))
            .await
            .unwrap();
    }
    for _ in 0..10 {
        store
            .save_message(
                "finish-ack-cancel",
                probe_message(
                    crate::history::Role::Assistant,
                    "recent work ".repeat(4_500),
                ),
            )
            .await
            .unwrap();
    }
    store
        .save_message(
            "finish-ack-cancel",
            probe_message(crate::history::Role::User, "current turn"),
        )
        .await
        .unwrap();

    let provider = Arc::new(CompactionProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register("compaction-probe", provider.clone());
    let (event_tx, _event_rx) = mpsc::channel(16);
    let (input_tx, mut input_rx) = mpsc::channel(16);
    let runner = Arc::new(AgentRunner::new(
        store,
        providers,
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "compaction-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: Some(256 * 1024),
        }),
    ));
    let cancel = tokio_util::sync::CancellationToken::new();
    let worker = runner.spawn_llm_task(
        "finish-ack-cancel",
        input_tx,
        cancel.clone(),
        super::LlmTaskControls {
            model_silence_timeout: Duration::from_secs(5),
            attempts: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            requirements: Default::default(),
            token_ceiling: None,
            source_usage: Arc::new(std::sync::Mutex::new(crate::agent::BudgetUsage::default())),
        },
    );

    match tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
        .await
        .expect("the worker requests its auxiliary budget reservation")
        .expect("the worker stays connected")
    {
        AgentInput::CompactionStarted { decision, .. } => decision
            .expect("the worker awaits an actor decision")
            .send(CompactionBudgetDecision::Proceed)
            .expect("the worker is waiting for the decision"),
        unexpected => panic!("expected CompactionStarted, got {unexpected:?}"),
    }

    let continuation_ack = match tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
        .await
        .expect("the summary must finish streaming")
        .expect("the worker stays connected")
    {
        AgentInput::CompactionFinished { continue_turn, .. } => {
            cancel.cancel();
            continue_turn
        }
        unexpected => panic!("unexpected worker input before finish ack: {unexpected:?}"),
    };
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
            .await
            .expect("cancellation is reported to the actor")
            .expect("the worker stays connected"),
        AgentInput::LlmCancelled
    ));
    drop(continuation_ack);
    worker.await.unwrap().unwrap();
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].history[0].content, SUMMARY_SYSTEM_PROMPT);
}

#[tokio::test]
async fn compaction_acknowledgement_distinguishes_stop_from_user_cancellation() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
    continue_tx.send(false).unwrap();
    assert!(matches!(
        await_compaction_continuation(continue_rx, &cancel).await,
        Ok(CompactionContinuation::StopTurn)
    ));

    let cancel = tokio_util::sync::CancellationToken::new();
    let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
    continue_tx.send(true).unwrap();
    assert!(matches!(
        await_compaction_continuation(continue_rx, &cancel).await,
        Ok(CompactionContinuation::Continue)
    ));

    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let (_continue_tx, continue_rx) = tokio::sync::oneshot::channel();
    assert!(matches!(
        await_compaction_continuation(continue_rx, &cancel).await,
        Ok(CompactionContinuation::Cancelled)
    ));
}

/// Adding a provider mid-session must also refresh the credential-hiding
/// list, or `bash` can read the new provider's key variable.
///
/// Driven through `reload_providers` and a real child process, because
/// that is the crossing: asserting on the policy's own accessor would
/// pass even if the exclusion never reached a spawned command.
#[tokio::test]
async fn reloading_providers_hides_the_new_credential_from_the_next_command() {
    use crate::tools::{
        ExecutionContext, ExecutionGrant, HostApprovalReason, Tool, bash::BashTool,
    };

    let workspace = tempfile::tempdir().unwrap();
    let control = "PLUTO_RELOAD_CONTROL_TEST";
    let added = "PLUTO_RELOAD_SECRET_TEST";
    let prior = "PLUTO_RELOAD_PRIOR_TEST";
    // SAFETY: unique test-only names avoid interference with other tests.
    unsafe {
        std::env::set_var(control, "control-visible");
        std::env::set_var(added, "added-secret");
        std::env::set_var(prior, "prior-secret");
    }
    let (event_tx, _event_rx) = mpsc::channel(16);
    let (input_tx, _input_rx) = mpsc::channel(16);
    let context = ExecutionContext::with_policy(
        workspace.path().to_path_buf(),
        ExecutionPolicy::new(Duration::from_secs(10), 4_096, vec![prior.to_string()]).unwrap(),
    );
    let runner = AgentRunner::new(
        std::sync::Arc::new(crate::history::History::in_memory().await.unwrap()),
        crate::registry::Registry::new(),
        crate::registry::Registry::new(),
        context,
        event_tx,
        input_tx,
        std::sync::Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "mock".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    let command =
        format!("printf '%s:%s:%s' \"${control}\" \"${{{added}-unset}}\" \"${{{prior}-unset}}\"");
    let run = async || {
        BashTool
            .execute(
                &serde_json::json!({"command": &command, "execution": "host"}).to_string(),
                runner.execution_context(),
                ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
            )
            .await
            .unwrap()
            .content
    };

    let before = run().await;
    runner.reload_providers(
        crate::registry::Registry::new(),
        std::sync::Arc::new(|_: &crate::agent::AgentSelection| unreachable!("not resolved")),
        vec![added.to_string()],
    );
    let after = run().await;

    unsafe {
        std::env::remove_var(control);
        std::env::remove_var(added);
        std::env::remove_var(prior);
    }
    assert!(
        before.contains("added-secret"),
        "the variable was not readable to begin with, so the reload proves nothing: {before}"
    );
    assert!(
        after.contains("control-visible:"),
        "the command did not run after the reload: {after}"
    );
    assert!(!after.contains("added-secret"), "{after}");
    // The union half: a reload publishes the names the *new* registry
    // reads, and a credential from before it must not become readable
    // because a provider was retired while its request was still live.
    assert!(!before.contains("prior-secret"), "{before}");
    assert!(!after.contains("prior-secret"), "{after}");
}

/// A provider that fails the same transient way on every request.
#[derive(Debug)]
struct AlwaysUpstream500;

impl crate::registry::Named for AlwaysUpstream500 {
    fn name(&self) -> &'static str {
        "openrouter"
    }
}

#[async_trait::async_trait]
#[async_trait]
impl crate::providers::LlmProvider for AlwaysUpstream500 {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> crate::providers::Result<crate::providers::TokenStream> {
        Err(ProviderError::Protocol {
            provider: "openrouter".to_string(),
            message: "the provider reported an error mid-stream: Upstream error from \
                      OpenInference: Internal server error"
                .to_string(),
        })
    }
}
/// `emit` logs `Error` at debug, below the default `pluto=info` filter.
/// Driven through the real runner and read from what a subscriber receives.
#[test]
fn a_model_request_fault_and_its_retries_reach_the_default_log_without_the_conversation() {
    const PROMPT: &str = "PROMPT_SENTINEL_f81c0e";
    const SESSION: &str = "log-session-7";

    let captured = crate::log_capture::capture(|| {
        // Hermetic: the answer must not depend on the test environment.
        let _off = crate::providers::forced_payload_logging::force(false);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut providers: crate::providers::LlmProviderRegistry =
                    crate::registry::Registry::new();
                providers.register("or/model", std::sync::Arc::new(AlwaysUpstream500));
                let (event_tx, mut event_rx) = mpsc::channel(64);
                let (input_tx, input_rx) = mpsc::channel(64);
                let runner = std::sync::Arc::new(
                    AgentRunner::new(
                        std::sync::Arc::new(crate::history::History::in_memory().await.unwrap()),
                        providers,
                        crate::registry::Registry::new(),
                        crate::tools::ExecutionContext::with_test_policy(
                            std::env::current_dir().unwrap(),
                        ),
                        event_tx,
                        input_tx.clone(),
                        std::sync::Arc::new(crate::agent::AgentSpec {
                            name: "test".to_string(),
                            provider: "or/model".to_string(),
                            system_prompt: "test".to_string(),
                            tools: crate::agent::ToolFilter::All,
                            budget: crate::agent::PromptTurnBudget::default(),
                            max_history_bytes: None,
                        }),
                    )
                    .with_retry_policy(crate::config::RetryConfig::new(3, 1, 2).unwrap()),
                );
                let looping = std::sync::Arc::clone(&runner);
                let handle = tokio::spawn(async move { looping.run_loop(SESSION, input_rx).await });
                input_tx
                    .send(AgentInput::Prompt(PROMPT.to_string()))
                    .await
                    .unwrap();
                loop {
                    if matches!(event_rx.recv().await, Some(AgentEvent::Error(_)) | None) {
                        break;
                    }
                }
                handle.abort();
            });
    });

    // After the message, so the span's own `session_id` cannot satisfy it.
    let fields_after = |message: &str| -> Vec<&str> {
        captured
            .lines()
            .filter_map(|line| line.split_once(message))
            .map(|(before, after)| {
                assert!(
                    before.contains("pluto_engine::agent::runner"),
                    "unexpected target: {before}"
                );
                after
            })
            .collect()
    };

    let final_fault = fields_after("model request failed session_id");
    assert_eq!(final_fault.len(), 1, "{captured}");
    for expected in [
        "=log-session-7",
        "provider=openrouter",
        "model=or/model",
        "attempts=3",
        "kind=protocol",
        "safe_detail=provider=openrouter message_bytes=",
    ] {
        assert!(final_fault[0].contains(expected), "{expected}: {captured}");
    }
    let level = captured
        .lines()
        .find(|line| line.contains("model request failed session_id"))
        .unwrap();
    assert!(level.contains("ERROR"), "{level}");

    let retries = fields_after("model request failed; retrying session_id");
    assert_eq!(retries.len(), 2, "{captured}");
    for (index, line) in retries.iter().enumerate() {
        for expected in [
            "provider=openrouter".to_string(),
            "model=or/model".to_string(),
            format!("attempt={}", index + 1),
            "max_attempts=3".to_string(),
            "delay_ms=".to_string(),
            "kind=protocol".to_string(),
        ] {
            assert!(line.contains(&expected), "{expected}: {captured}");
        }
    }
    assert!(
        captured
            .lines()
            .filter(|line| line.contains("model request failed; retrying"))
            .all(|line| line.contains("WARN")),
        "{captured}"
    );

    // Metadata only: neither the conversation nor the provider's text.
    assert!(
        !captured.contains(PROMPT),
        "the conversation reached the log: {captured}"
    );
    assert!(
        !default_filter_lines(&captured).contains("Upstream error from OpenInference"),
        "provider text reached the default log: {captured}"
    );
}

/// What `pluto=info` would write: WARN and ERROR lines. The capture records
/// every level, and `emit` logs event text at debug, which the default
/// filter drops — so assertions about the default log read only these.
fn default_filter_lines(captured: &str) -> String {
    captured
        .lines()
        .filter(|line| line.contains(" WARN ") || line.contains(" ERROR "))
        .collect::<Vec<_>>()
        .join("\n")
}

const BODY_SENTINEL: &str = "BODY_SENTINEL_5d2a91";

const URL_SENTINEL: &str = "URL_SENTINEL_77c0be";

#[derive(Debug, Clone, Copy)]
enum Fault {
    /// A rejection whose message was read from the response body.
    RejectedBody,
    /// A transport failure whose `reqwest` text ends with the request URL.
    TransportUrl,
}

#[derive(Debug)]
struct FaultingProvider(Fault);

impl crate::registry::Named for FaultingProvider {
    fn name(&self) -> &'static str {
        "openrouter"
    }
}

#[async_trait::async_trait]
#[async_trait]
impl crate::providers::LlmProvider for FaultingProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> crate::providers::Result<crate::providers::TokenStream> {
        Err(match self.0 {
            Fault::RejectedBody => ProviderError::Rejected {
                provider: "openrouter".to_string(),
                status: 503,
                message: format!("upstream said: {BODY_SENTINEL}"),
                hint: String::new(),
            },
            Fault::TransportUrl => ProviderError::Transport {
                provider: "openrouter".to_string(),
                // A real connection failure, so the text is reqwest's own.
                source: reqwest::Client::new()
                    .get(format!("http://127.0.0.1:1/v1?api_key={URL_SENTINEL}"))
                    .send()
                    .await
                    .expect_err("nothing listens on port 1"),
            },
        })
    }
}
struct Observed {
    /// WARN and ERROR lines: what the default filter writes.
    default_log: String,
    /// Every level, TRACE included: what `log_level = "pluto=trace"`
    /// would write. The sentinel checks use this one, because a leak that
    /// only appears at debug is still a leak into a retained file.
    full_log: String,
    error_event: String,
    faulted_state: String,
}

/// Run a turn that fails on every attempt, so there are two retry `warn!`s
/// and one final `error!`, and report what each channel received.
fn observe(fault: Fault, payload_logging: bool, compaction_off: bool) -> Observed {
    let mut observed = None;
    let captured = crate::log_capture::capture(|| {
        let _forced = crate::providers::forced_payload_logging::force(payload_logging);
        observed = Some(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut providers: crate::providers::LlmProviderRegistry =
                        crate::registry::Registry::new();
                    providers.register("or/model", std::sync::Arc::new(FaultingProvider(fault)));
                    let (event_tx, mut event_rx) = mpsc::channel(64);
                    let (input_tx, input_rx) = mpsc::channel(64);
                    let runner = std::sync::Arc::new(
                        AgentRunner::new(
                            std::sync::Arc::new(
                                crate::history::History::in_memory().await.unwrap(),
                            ),
                            providers,
                            crate::registry::Registry::new(),
                            crate::tools::ExecutionContext::with_test_policy(
                                std::env::current_dir().unwrap(),
                            ),
                            event_tx,
                            input_tx.clone(),
                            std::sync::Arc::new(crate::agent::AgentSpec {
                                name: "test".to_string(),
                                provider: "or/model".to_string(),
                                system_prompt: "test".to_string(),
                                tools: crate::agent::ToolFilter::All,
                                budget: crate::agent::PromptTurnBudget::default(),
                                max_history_bytes: None,
                            }),
                        )
                        .with_retry_policy(crate::config::RetryConfig::new(3, 1, 2).unwrap()),
                    );
                    if compaction_off {
                        runner.set_compaction_mode(crate::config::CompactionMode::Off);
                    }
                    let looping = std::sync::Arc::clone(&runner);
                    let handle = tokio::spawn(async move {
                        looping.run_loop("redaction-session", input_rx).await
                    });
                    input_tx
                        .send(AgentInput::Prompt("go".to_string()))
                        .await
                        .unwrap();
                    let error_event = loop {
                        match event_rx.recv().await {
                            Some(AgentEvent::Error(text)) => break text,
                            Some(_) => {}
                            None => panic!("the turn ended without an error event"),
                        }
                    };
                    let faulted_state = match runner.state("redaction-session").await.unwrap() {
                        crate::agent::AgentState::Faulted(text) => text,
                        other => panic!("expected a faulted session, got {other:?}"),
                    };
                    handle.abort();
                    (error_event, faulted_state)
                }),
        );
    });
    let (error_event, faulted_state) = observed.expect("the turn ran");
    Observed {
        default_log: default_filter_lines(&captured),
        full_log: captured,
        error_event,
        faulted_state,
    }
}

fn model_failure_lines(default_log: &str) -> Vec<&str> {
    default_log
        .lines()
        .filter(|line| line.contains("model request failed"))
        .collect()
}

fn sentinel(fault: Fault) -> &'static str {
    match fault {
        Fault::RejectedBody => BODY_SENTINEL,
        Fault::TransportUrl => URL_SENTINEL,
    }
}

/// Provider-controlled text and the request URL stay out of the default
/// log at both sites — each retry `warn!` and the final `error!` — while
/// the user's own message and the persisted fault keep the full text.
#[test]
fn default_logs_carry_metadata_but_not_provider_text_or_the_request_url() {
    for fault in [Fault::RejectedBody, Fault::TransportUrl] {
        let observed = observe(fault, false, false);
        let lines = model_failure_lines(&observed.default_log);

        // Two retries and the final failure, so both sites are covered.
        assert_eq!(lines.len(), 3, "{fault:?}: {}", observed.default_log);
        for line in &lines {
            assert!(
                !line.contains(sentinel(fault)),
                "{fault:?} leaked into the default log: {line}"
            );
            assert!(line.contains("kind="), "{fault:?}: {line}");
            assert!(line.contains("safe_detail=provider=openrouter"), "{line}");
        }
        assert!(
            !observed.default_log.contains("api_key"),
            "{fault:?}: the URL's query reached the log: {}",
            observed.default_log
        );
        // Every level, not only the default filter: `emit` records event
        // text at debug, and the request start is logged there too.
        assert!(
            !observed.full_log.contains(sentinel(fault)),
            "{fault:?} leaked at debug or trace: {:?}",
            debug_lines_mentioning(&observed.full_log, sentinel(fault))
        );
        assert!(!observed.full_log.contains("api_key"), "{fault:?}");
        // Still countable: the event kinds are logged, with a length.
        for kind in ["error", "progress"] {
            assert!(
                observed.full_log.lines().any(|line| {
                    line.contains("emitting agent event")
                        && line.contains(&format!("event_kind=\"{kind}\""))
                        && line.contains("detail_bytes=")
                        && !line.contains("detail=")
                }),
                "{fault:?}: no length-only {kind} event line"
            );
        }
        match fault {
            Fault::RejectedBody => assert!(
                lines.iter().all(|line| line.contains("kind=rejected")
                    && line.contains("status=503")
                    && line.contains("message_bytes=")),
                "{lines:?}"
            ),
            Fault::TransportUrl => {
                assert!(
                    lines
                        .iter()
                        .all(|line| line.contains("kind=transport")
                            && line.contains("class=connect")),
                    "{lines:?}"
                )
            }
        }

        // The user is not degraded: the same text still reaches the
        // transcript event and the persisted fault.
        assert!(observed.error_event.contains(sentinel(fault)), "{fault:?}");
        assert!(
            observed.faulted_state.contains(sentinel(fault)),
            "{fault:?}"
        );
    }
}

#[test]
fn with_payload_logging_on_the_text_is_added_at_both_sites() {
    for fault in [Fault::RejectedBody, Fault::TransportUrl] {
        let observed = observe(fault, true, false);
        let lines = model_failure_lines(&observed.default_log);

        assert_eq!(lines.len(), 3, "{fault:?}: {}", observed.default_log);
        for line in &lines {
            assert!(
                line.contains(sentinel(fault)) && line.contains("detail="),
                "{fault:?}: payload logging is on but the text is missing: {line}"
            );
            // Still carries the metadata beside the text.
            assert!(line.contains("kind="), "{line}");
        }
        // Debug event lines carry the text too, once the flag is on.
        for kind in ["error", "progress"] {
            assert!(
                observed.full_log.lines().any(|line| {
                    line.contains("emitting agent event")
                        && line.contains(&format!("event_kind=\"{kind}\""))
                        && line.contains(sentinel(fault))
                }),
                "{fault:?}: the {kind} event text is missing from the debug log"
            );
        }
        assert!(observed.error_event.contains(sentinel(fault)), "{fault:?}");
        assert!(
            observed.faulted_state.contains(sentinel(fault)),
            "{fault:?}"
        );
    }
}

fn debug_lines_mentioning<'a>(log: &'a str, needle: &str) -> Vec<&'a str> {
    log.lines().filter(|line| line.contains(needle)).collect()
}

const ARGUMENT_SENTINEL: &str = "ARGUMENT_SENTINEL_9b04d7";

/// First request: a `bash` call whose `execution` is the sentinel, which
/// serde rejects by quoting it. Second request: a plain answer.
#[derive(Debug, Default)]
struct BadBashCallThenAnswer(std::sync::atomic::AtomicUsize);

impl crate::registry::Named for BadBashCallThenAnswer {
    fn name(&self) -> &'static str {
        "scripted"
    }
}

#[async_trait::async_trait]
#[async_trait]
impl crate::providers::LlmProvider for BadBashCallThenAnswer {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> crate::providers::Result<crate::providers::TokenStream> {
        use crate::providers::{StopReason, StreamEvent, ToolCall};
        let first = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        let events = if first {
            vec![
                Ok(StreamEvent::ToolCalls(vec![ToolCall {
                    id: "bad-bash".into(),
                    name: "bash".to_string(),
                    args: serde_json::json!({
                        "command": "echo hi",
                        "execution": ARGUMENT_SENTINEL
                    })
                    .to_string()
                    .into(),
                }])),
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::ToolCalls,
                    usage: None,
                }),
            ]
        } else {
            vec![
                Ok(StreamEvent::TextChunk("understood".to_string())),
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }),
            ]
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}
struct BadCall {
    full_log: String,
    tool_result: String,
    persisted_tool_message: String,
}

fn observe_bad_tool_call(payload_logging: bool) -> BadCall {
    let mut observed = None;
    let captured = crate::log_capture::capture(|| {
        let _forced = crate::providers::forced_payload_logging::force(payload_logging);
        observed = Some(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut providers: crate::providers::LlmProviderRegistry =
                        crate::registry::Registry::new();
                    providers.register(
                        "scripted",
                        std::sync::Arc::new(BadBashCallThenAnswer::default()),
                    );
                    let (event_tx, mut event_rx) = mpsc::channel(64);
                    let (input_tx, input_rx) = mpsc::channel(64);
                    let runner = std::sync::Arc::new(AgentRunner::new(
                        std::sync::Arc::new(crate::history::History::in_memory().await.unwrap()),
                        providers,
                        crate::tools::build_registry(),
                        crate::tools::ExecutionContext::with_test_policy(
                            std::env::current_dir().unwrap(),
                        ),
                        event_tx,
                        input_tx.clone(),
                        std::sync::Arc::new(crate::agent::AgentSpec {
                            name: "test".to_string(),
                            provider: "scripted".to_string(),
                            system_prompt: "test".to_string(),
                            tools: crate::agent::ToolFilter::All,
                            budget: crate::agent::PromptTurnBudget::default(),
                            max_history_bytes: None,
                        }),
                    ));
                    let looping = std::sync::Arc::clone(&runner);
                    let handle = tokio::spawn(async move {
                        looping.run_loop("bad-call-session", input_rx).await
                    });
                    input_tx
                        .send(AgentInput::Prompt("go".to_string()))
                        .await
                        .unwrap();
                    let mut tool_result = String::new();
                    loop {
                        match event_rx.recv().await {
                            Some(AgentEvent::ToolResult { output, .. }) => tool_result = output,
                            Some(AgentEvent::PromptTurnComplete { .. }) => break,
                            Some(AgentEvent::Error(text)) => {
                                panic!("the turn faulted instead of recovering: {text}")
                            }
                            Some(_) => {}
                            None => panic!("the turn ended without completing"),
                        }
                    }
                    let history = runner.history("bad-call-session").await.unwrap();
                    let persisted_tool_message = history
                        .iter()
                        .filter(|message| message.role == crate::history::Role::Tool)
                        .map(|message| message.content.clone())
                        .collect::<Vec<_>>()
                        .join("\n");
                    handle.abort();
                    (tool_result, persisted_tool_message)
                }),
        );
    });
    let (tool_result, persisted_tool_message) = observed.expect("the turn ran");
    BadCall {
        full_log: captured,
        tool_result,
        persisted_tool_message,
    }
}

/// A tool call whose arguments cannot be classified is a warning, and the
/// error quotes the model's rejected value. At every log level it stays out
/// of the log unless payload logging is on; the model still reads the full
/// message, live and from history.
#[test]
fn an_unclassifiable_tool_call_logs_without_its_rejected_argument() {
    let off = observe_bad_tool_call(false);
    let on = observe_bad_tool_call(true);

    assert!(
        !off.full_log.contains(ARGUMENT_SENTINEL),
        "the rejected argument reached the log: {:?}",
        debug_lines_mentioning(&off.full_log, ARGUMENT_SENTINEL)
    );
    // Tests running in parallel log this warning for their own sessions.
    let is_warning = |line: &&str| {
        line.contains("session_id=bad-call-session")
            && line.contains("could not be classified for approval")
    };
    let warning = off
        .full_log
        .lines()
        .find(is_warning)
        .unwrap_or_else(|| panic!("no classification warning: {}", off.full_log));
    assert!(warning.contains(" WARN "), "{warning}");
    assert!(
        warning.contains("tool=bash")
            && warning.contains("kind=invalid_arguments")
            && warning.contains("safe_detail=message_bytes="),
        "{warning}"
    );

    let warning_on = on
        .full_log
        .lines()
        .find(is_warning)
        .unwrap_or_else(|| panic!("no classification warning: {}", on.full_log));
    assert!(
        warning_on.contains(ARGUMENT_SENTINEL),
        "payload logging is on but the text is missing: {warning_on}"
    );

    // Log-only: what the model reads is unchanged in both configurations.
    for observed in [&off, &on] {
        assert!(
            observed.tool_result.contains(ARGUMENT_SENTINEL),
            "{}",
            observed.tool_result
        );
        assert!(
            observed.persisted_tool_message.contains(ARGUMENT_SENTINEL),
            "{}",
            observed.persisted_tool_message
        );
    }
}

#[test]
fn tool_error_slugs_and_metadata_never_quote_their_text() {
    use crate::tools::ToolError;
    let quoted = [
        ToolError::InvalidArguments(ARGUMENT_SENTINEL.to_string()),
        ToolError::Execution {
            message: ARGUMENT_SENTINEL.to_string(),
        },
    ];
    for error in &quoted {
        for logged in [error.kind().to_string(), error.safe_detail()] {
            assert!(
                !logged.contains(ARGUMENT_SENTINEL),
                "{}: {logged}",
                error.kind()
            );
        }
        // The text itself is intact for the model and the payload log.
        assert!(error.to_string().contains(ARGUMENT_SENTINEL));
    }
    assert_eq!(
        ToolError::InvalidArguments("abcd".into()).safe_detail(),
        "message_bytes=4"
    );
    // Deliberately readable, unlike the measured variants above: the
    // warning that logs this also logs `tool` unconditionally, so
    // measuring the name here would hide nothing while costing the only
    // detail that makes an unknown-tool line actionable.
    assert_eq!(
        ToolError::UnknownTool("xyz".into()).safe_detail(),
        "name=xyz"
    );
    assert_eq!(
        ToolError::HostApprovalRequired.safe_detail(),
        "host execution was not approved"
    );
    assert_eq!(ToolError::HostApprovalDenied.kind(), "host_approval_denied");
}

/// With compaction off the provider error is wrapped for the user. The
/// wrapper stays typed, so the log still gets a safe kind, and the message
/// the user and the persisted state see is unchanged.
#[test]
fn a_compaction_off_fault_is_redacted_in_the_log_and_whole_for_the_user() {
    let observed = observe(Fault::RejectedBody, false, true);
    let lines = model_failure_lines(&observed.default_log);

    assert_eq!(lines.len(), 3, "{}", observed.default_log);
    assert!(
        lines.iter().all(|line| !line.contains(BODY_SENTINEL)),
        "{lines:?}"
    );
    assert!(
        lines.iter().all(|line| line.contains("kind=rejected")),
        "{lines:?}"
    );
    assert!(
        !observed.full_log.contains(BODY_SENTINEL),
        "leaked at debug or trace: {:?}",
        debug_lines_mentioning(&observed.full_log, BODY_SENTINEL)
    );
    for text in [&observed.error_event, &observed.faulted_state] {
        assert!(text.contains(BODY_SENTINEL), "{text}");
        assert!(
            text.ends_with(
                "Automatic context bounds are disabled; use `/compact summarize` to enable summarization and a history budget"
            ),
            "{text}"
        );
    }
}

#[test]
fn diagnostic_kinds_are_stable_snake_case_and_ignore_payloads() {
    let event = AgentEvent::PromptTurnComplete {
        response: "secret response".to_string(),
    };
    let input = AgentInput::AgentSwitchRequested {
        agent: "secret agent".to_string(),
    };

    let event_kind: &'static str = (&event).into();
    let input_kind: &'static str = (&input).into();

    assert_eq!(event_kind, "prompt_turn_complete");
    assert_eq!(input_kind, "agent_switch_requested");
}

/// Ending a prompt turn invalidates its background traffic but says nothing
/// about what the frontend asked for. A `ShutdownRequested` swallowed here
/// leaves the actor running with nobody left to stop it, and its owner
/// waiting on a join that never completes.
#[tokio::test]
async fn cleanup_drops_prompt_turn_traffic_and_keeps_control_inputs() {
    let (tx, mut rx) = mpsc::channel(16);
    let operation = OperationId::generate().expect("operation identity is available");
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    for input in [
        AgentInput::ToolCompleted {
            id: ToolCallId::from("settled"),
            result: "output".to_string(),
        },
        AgentInput::Steer(SteerRequest::new("root-message", "later")),
        AgentInput::AgentSwitchRequested {
            agent: "plan".to_string(),
        },
        AgentInput::SubagentSteer {
            operation,
            request: SteerRequest::new("child-message", "later"),
            ack: ack_tx,
        },
        AgentInput::StreamingStarted,
        AgentInput::ShutdownRequested,
        AgentInput::LlmCancelled,
    ] {
        tx.send(input).await.expect("queue input");
    }

    let mut deferred = VecDeque::new();
    let rejected = drain_prompt_turn_inputs(&mut rx, &mut deferred, "test");
    assert_eq!(rejected.len(), 2);
    let (event_tx, mut event_rx) = mpsc::channel(8);
    let (input_tx, _input_rx) = mpsc::channel(8);
    let runner = super::AgentRunner::new(
        Arc::new(crate::history::History::in_memory().await.unwrap()),
        crate::registry::Registry::new(),
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "unused".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    runner
        .reject_drained_prompt_inputs(rejected, SteerRejection::PromptTurnCancelled)
        .await
        .unwrap();
    assert!(matches!(
        event_rx.recv().await,
        Some(AgentEvent::SteerRejected { id, reason: SteerRejection::PromptTurnCancelled })
            if id.as_str() == "root-message"
    ));
    assert_eq!(
        ack_rx.await.unwrap(),
        SubagentSteerAck::Rejected(SteerRejection::PromptTurnCancelled)
    );

    // Order is preserved: a switch queued before a shutdown is still
    // applied before the actor stops.
    assert!(matches!(
        deferred.pop_front(),
        Some(AgentInput::AgentSwitchRequested { agent }) if agent == "plan"
    ));
    assert!(matches!(
        deferred.pop_front(),
        Some(AgentInput::ShutdownRequested)
    ));
    assert!(
        deferred.is_empty(),
        "only control inputs may survive a prompt turn's cleanup"
    );
}

/// The tie-break list is deliberately short, and each omission is a
/// decision: an input that merely reports on finished work must never be
/// able to outrank an expired budget, or a busy queue could postpone
/// enforcement indefinitely.
#[test]
fn only_control_inputs_outrank_an_expired_budget() {
    assert!(preempts_budget(&AgentInput::CancelRequested));
    assert!(preempts_budget(&AgentInput::ShutdownRequested));
    assert!(preempts_budget(&AgentInput::AgentSwitchRequested {
        agent: "plan".to_string()
    }));

    assert!(!preempts_budget(&AgentInput::StreamingStarted));
    assert!(!preempts_budget(&AgentInput::LlmCancelled));
    assert!(!preempts_budget(&AgentInput::ToolCompleted {
        id: ToolCallId::from("call"),
        result: String::new(),
    }));
    assert!(!preempts_budget(&AgentInput::Prompt("later".to_string())));
    let (ack, _ack_rx) = tokio::sync::oneshot::channel();
    assert!(preempts_budget(&AgentInput::SubagentSteer {
        operation: OperationId::generate().expect("operation identity is available"),
        request: SteerRequest::new("child-message", "later"),
        ack,
    }));
}

fn session_rule(reason: ApprovalReason, command: &str) -> PermissionRule {
    PermissionRule::from_call(
        "bash",
        reason,
        GrantKey::for_shell_command(command),
        GrantScope::Session,
    )
    .expect("a plain command is describable")
}

#[test]
fn ask_without_a_session_grant_requires_approval() {
    let policy = ExecutionPolicy::default();

    assert_eq!(
        resolve_grant(
            &policy,
            &[],
            SystemTime::now(),
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command("cargo test"),
        ),
        GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
    );
}

#[test]
fn auto_approve_resolves_without_a_session_grant() {
    let policy = ExecutionPolicy::default().with_approval(ApprovalPolicy::AutoApprove);

    assert_eq!(
        resolve_grant(
            &policy,
            &[],
            SystemTime::now(),
            "bash",
            ApprovalReason::ExplicitHostRequest,
            &GrantKey::for_shell_command("cargo test"),
        ),
        GrantResolution::AutoApproved(ApprovalReason::ExplicitHostRequest)
    );
}

#[test]
fn a_session_grant_matches_the_tool_reason_and_command() {
    let policy = ExecutionPolicy::default();
    let rules = [session_rule(
        ApprovalReason::SandboxUnavailable,
        "cargo test",
    )];

    assert_eq!(
        resolve_grant(
            &policy,
            &rules,
            SystemTime::now(),
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command("cargo test --lib"),
        ),
        GrantResolution::AutoApproved(ApprovalReason::SandboxUnavailable)
    );
}

#[test]
fn a_session_grant_does_not_cross_approval_reasons() {
    let policy = ExecutionPolicy::default();
    let rules = [session_rule(
        ApprovalReason::SandboxUnavailable,
        "cargo test",
    )];

    assert_eq!(
        resolve_grant(
            &policy,
            &rules,
            SystemTime::now(),
            "bash",
            ApprovalReason::ExplicitHostRequest,
            &GrantKey::for_shell_command("cargo test"),
        ),
        GrantResolution::NeedsAsk(ApprovalReason::ExplicitHostRequest)
    );
}

#[test]
fn a_session_grant_does_not_cover_an_unrelated_command() {
    let policy = ExecutionPolicy::default();
    let rules = [session_rule(
        ApprovalReason::SandboxUnavailable,
        "cargo test",
    )];
    let resolve = |command: &str| {
        resolve_grant(
            &policy,
            &rules,
            SystemTime::now(),
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command(command),
        )
    };

    assert_eq!(
        resolve("rm -rf /"),
        GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
    );
    // Chained, so the grant's prefix is intact and the payload is not.
    assert_eq!(
        resolve("cargo test && rm -rf /"),
        GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
    );
}

#[test]
fn an_expired_rule_does_not_resolve() {
    let policy = ExecutionPolicy::default();
    let now = SystemTime::now();
    let rules = [PermissionRule::from_call(
        "bash",
        ApprovalReason::SandboxUnavailable,
        GrantKey::for_shell_command("cargo test"),
        GrantScope::Workspace {
            expires_at: now - Duration::from_secs(1),
        },
    )
    .expect("a plain command is describable")];

    assert_eq!(
        resolve_grant(
            &policy,
            &rules,
            now,
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command("cargo test"),
        ),
        GrantResolution::NeedsAsk(ApprovalReason::SandboxUnavailable)
    );
}

/// An expired rule must not shadow a live one that also covers the call.
#[test]
fn a_live_rule_resolves_alongside_an_expired_one() {
    let policy = ExecutionPolicy::default();
    let now = SystemTime::now();
    let expired = PermissionRule::from_call(
        "bash",
        ApprovalReason::SandboxUnavailable,
        GrantKey::for_shell_command("cargo test"),
        GrantScope::Workspace {
            expires_at: now - Duration::from_secs(1),
        },
    )
    .expect("a plain command is describable");
    let rules = [
        expired,
        session_rule(ApprovalReason::SandboxUnavailable, "cargo test"),
    ];

    assert_eq!(
        resolve_grant(
            &policy,
            &rules,
            now,
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command("cargo test"),
        ),
        GrantResolution::AutoApproved(ApprovalReason::SandboxUnavailable)
    );
}

const COMPACTION_LOG_SESSION: &str = "compaction-log";

const NEIGHBORING_COMPACTION_LOG_SESSION: &str = "duplicate-after-checkpoint";

#[derive(Debug, Default)]
struct CompletionNoticeProbe {
    requests: std::sync::Mutex<Vec<Vec<crate::history::Message>>>,
}

#[derive(Debug, Default)]
struct CompletionNoticeToolProbe {
    requests: std::sync::Mutex<Vec<Vec<crate::history::Message>>>,
}

#[derive(Debug)]
struct InvocationProbeTool {
    observed: mpsc::UnboundedSender<(
        Option<OperationId>,
        Option<crate::history::ToolCallOccurrence>,
    )>,
}

#[derive(Debug, Default)]
struct OccurrenceProbeProvider {
    requests: std::sync::atomic::AtomicUsize,
}

#[derive(Debug, Default)]
struct ReusedApprovalCallProvider {
    requests: std::sync::atomic::AtomicUsize,
}

#[derive(Debug, Default)]
struct TokenWakeProvider {
    requests: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
struct BudgetSnapshotProvider {
    done_waiting: Arc<tokio::sync::Notify>,
    release_done: Arc<tokio::sync::Notify>,
}

#[derive(Debug)]
struct TokenWakeRuntime {
    authority: crate::agent::subagent::ActivityAuthority,
    runtime_key: crate::identity::RuntimeKey,
    child_id: crate::identity::SubagentId,
    child_activity: std::sync::Mutex<Option<crate::agent::child::ChildActivitySink>>,
    observed_ceiling: std::sync::Mutex<Option<crate::agent::budget::SharedTokenCeiling>>,
    cleanup: Arc<TokenWakeCleanup>,
}

#[derive(Debug, Default)]
struct TokenWakeCleanup {
    closes: std::sync::atomic::AtomicUsize,
    report: std::sync::Mutex<crate::tools::subagent::CleanupReport>,
}

#[derive(Debug)]
struct BlockingTool {
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<tokio::sync::Notify>,
}

#[derive(Debug, Default)]
struct BlockingSteerProvider {
    requests: std::sync::atomic::AtomicUsize,
    second_request_started: tokio::sync::Notify,
}

#[derive(Debug)]
struct BlockingUsageProvider {
    release_done: Arc<tokio::sync::Notify>,
}

#[derive(Debug, Default)]
struct ChildFinalResponseProvider {
    requests: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
struct NeverRespondProvider {
    started: Arc<tokio::sync::Notify>,
    calls: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
struct ContinuationProviderProbe {
    calls: std::sync::atomic::AtomicUsize,
    tool_finished: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug)]
struct ContinuationToolProbe {
    observed: mpsc::UnboundedSender<(
        String,
        Option<OperationId>,
        Option<crate::history::ToolCallOccurrence>,
    )>,
    tool_finished: Arc<std::sync::atomic::AtomicBool>,
}

async fn create_pending_detached_children(
    history: &crate::history::History,
    root: &str,
    count: u8,
) -> Vec<crate::identity::SubagentId> {
    use crate::history::{
        SubagentMode, SubagentTerminalStatus, SubagentTerminalUpdate, ToolCallOccurrence,
    };
    use crate::store::{SubagentTerminalWrite, WorkspaceKey};

    history
        .register_session(root, &WorkspaceKey::new(&std::env::temp_dir()))
        .await
        .unwrap();
    let calls = (1..=count)
        .map(|number| crate::providers::ToolCall {
            id: ToolCallId::from(format!("notice-call-{number}")),
            name: "delegate".to_string(),
            args: "{}".to_string().into(),
        })
        .collect();
    let mut delegation_message = probe_message(crate::history::Role::Assistant, "delegating");
    delegation_message.tool_calls = calls;
    let issuing_message_id = history
        .append_message_identified(root, delegation_message)
        .await
        .unwrap();

    let mut ids = Vec::new();
    for number in 1..=count {
        let id = crate::identity::SubagentId::try_from(format!("sa_{number:032x}"))
            .expect("fixture subagent id is canonical");
        let child_session_id = format!("{root}-child-{number}");
        let started_at = SystemTime::now();
        let registered = history
            .register_subagent(crate::history::SubagentRegistration {
                id: id.clone(),
                child_session_id,
                occurrence: ToolCallOccurrence {
                    parent_session_id: root.to_string(),
                    issuing_message_id,
                    call_id: ToolCallId::from(format!("notice-call-{number}")),
                },
                operation_id: None,
                runtime_key: crate::identity::RuntimeKey::generate()
                    .expect("runtime key generates"),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode: SubagentMode::Detached,
                prompt: "inspect the fixture".to_string(),
                title: format!("safe title {number}"),
                started_at,
                continuation_of: None,
            })
            .await
            .unwrap();
        let ended_at = started_at + std::time::Duration::from_millis(1);
        assert_eq!(
            history
                .finish_subagent(
                    root,
                    &id,
                    SubagentTerminalUpdate {
                        status: SubagentTerminalStatus::Completed,
                        outcome: serde_json::json!({
                            "status": "completed",
                            "summary": "PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED",
                            "changed_files": { "tracked": [], "shared": [] }
                        }),
                        input_tokens: Some(3),
                        output_tokens: Some(5),
                        ended_at,
                        retired_at: ended_at,
                    },
                )
                .await
                .unwrap(),
            SubagentTerminalWrite::Applied
        );
        assert_eq!(registered.record.id, id);
        ids.push(id);
    }
    ids
}

async fn run_completion_notice_prompt(
    store: Arc<crate::history::History>,
    root: &'static str,
    provider: Arc<CompletionNoticeProbe>,
) -> Vec<AgentEvent> {
    let pending_before = store
        .list_pending_completion_notices_page(
            root,
            None,
            None,
            crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
        )
        .await
        .unwrap();
    assert!(!pending_before.entries.is_empty());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    let provider_trait: Arc<dyn crate::providers::LlmProvider> = provider.clone();
    providers.add(provider_trait);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let (input_tx, input_rx) = mpsc::channel(128);
    let runner = Arc::new(super::AgentRunner::new(
        Arc::clone(&store),
        providers,
        crate::tools::ToolRegistry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "notice-test".to_string(),
            provider: "completion-notice-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::None,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = Arc::clone(&runner);
    let loop_task = tokio::spawn(async move { running.run_loop(root, input_rx).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(provider.requests.lock().unwrap().is_empty());
    let still_pending = store
        .list_pending_completion_notices_page(
            root,
            None,
            None,
            crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
        )
        .await
        .unwrap();
    assert_eq!(still_pending.entries.len(), pending_before.entries.len());
    runner.prompt("new user request".to_string()).await.unwrap();

    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            let complete = matches!(event, AgentEvent::PromptTurnComplete { .. });
            events.push(event);
            if complete {
                break;
            }
        }
    })
    .await
    .expect("notice probe turn should complete");
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
    events
}

async fn run_unregistered_notice_probe(
    root: &'static str,
    runtime: Option<Arc<dyn crate::agent::child::SubagentRuntimeBridge>>,
) -> (Vec<AgentEvent>, bool) {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    store
        .append_message_identified(
            root,
            probe_message(crate::history::Role::User, "existing standalone history"),
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .list_pending_completion_notices_page(
                root,
                None,
                None,
                crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
            )
            .await,
        Err(crate::history::HistoryError::UnknownSession { session_id }) if session_id == root
    ));
    let provider = Arc::new(CompletionNoticeProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    let provider_trait: Arc<dyn crate::providers::LlmProvider> = provider;
    providers.add(provider_trait);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let (input_tx, input_rx) = mpsc::channel(128);
    let runner = Arc::new(super::AgentRunner::new(
        Arc::clone(&store),
        providers,
        crate::tools::ToolRegistry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "notice-test".to_string(),
            provider: "completion-notice-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::None,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    if let Some(runtime) = runtime {
        runner.install_subagent_runtime(runtime).unwrap();
    }
    let running = Arc::clone(&runner);
    let loop_task = tokio::spawn(async move { running.run_loop(root, input_rx).await });
    runner.prompt("new user request".to_string()).await.unwrap();

    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = event_rx
                .recv()
                .await
                .expect("event channel should remain open");
            let complete = matches!(event, AgentEvent::PromptTurnComplete { .. });
            events.push(event);
            if complete {
                break;
            }
        }
    })
    .await
    .expect("notice probe turn should complete");
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
    let remains_unregistered = matches!(
        store
            .list_pending_completion_notices_page(
                root,
                None,
                None,
                crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
            )
            .await,
        Err(crate::history::HistoryError::UnknownSession { session_id }) if session_id == root
    );
    (events, remains_unregistered)
}

#[tokio::test]
async fn standalone_runner_without_registered_session_skips_notice_delivery_error() {
    let (events, remains_unregistered) =
        run_unregistered_notice_probe("unregistered-standalone-root", None).await;

    assert!(remains_unregistered);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::PromptTurnComplete { .. }))
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::Progress(detail)
            if detail.contains("Could not confirm delivery for 1 detached completion notice slot")
    )));
}

#[tokio::test]
async fn configured_subagent_runtime_reports_unregistered_root_notice_error() {
    let runtime: Arc<dyn crate::agent::child::SubagentRuntimeBridge> = Arc::new(TokenWakeRuntime {
        authority: crate::agent::subagent::ActivityAuthority::default(),
        runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
        child_id: crate::identity::SubagentId::generate().unwrap(),
        child_activity: std::sync::Mutex::new(None),
        observed_ceiling: std::sync::Mutex::new(None),
        cleanup: Arc::new(TokenWakeCleanup::default()),
    });
    let (events, remains_unregistered) =
        run_unregistered_notice_probe("unregistered-runtime-root", Some(runtime)).await;

    assert!(remains_unregistered);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Progress(detail)
            if detail.contains("Could not confirm delivery for 1 detached completion notice slot")
    )));
}

#[tokio::test]
async fn accepted_prompt_delivers_valid_detached_notice_before_user_message_and_skips_bad_slot() {
    use sqlx::Connection as _;

    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("completion-notices.db");
    let store = Arc::new(
        crate::history::History::connect(&database_path)
            .await
            .unwrap(),
    );
    let ids = create_pending_detached_children(&store, "notice-boundary-root", 2).await;

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&database_path)
        .create_if_missing(false);
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::query("UPDATE subagents SET id = ? WHERE id = ?")
        .bind("not-a-canonical-subagent-id")
        .bind(ids[0].as_str())
        .execute(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();

    let provider = Arc::new(CompletionNoticeProbe::default());
    let events = run_completion_notice_prompt(
        Arc::clone(&store),
        "notice-boundary-root",
        Arc::clone(&provider),
    )
    .await;

    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let model_history = &requests[0];
        let valid_notice = format!("Detached subagent {}", ids[1]);
        let notice_index = model_history
            .iter()
            .position(|message| message.content.starts_with(&valid_notice))
            .expect("the valid detached notice should be in model history");
        let prompt_index = model_history
            .iter()
            .position(|message| message.content == "new user request")
            .expect("the accepted user prompt should be in model history");
        assert!(notice_index < prompt_index);
        assert!(model_history[notice_index].content.contains("safe title 2"));
        assert_eq!(
            model_history[notice_index].role,
            crate::history::Role::System
        );
        assert!(
            model_history[notice_index]
                .content
                .contains("Use subagent_result to read its report.")
        );
        assert!(!model_history.iter().any(|message| {
            message
                .content
                .contains("PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED")
        }));
    }

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Progress(detail)
            if detail.contains("Added 1 detached completion notice")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Progress(detail)
            if detail.contains("Could not confirm delivery for 1 detached completion notice slot")
    )));
    let pending = store
        .list_pending_completion_notices_page(
            "notice-boundary-root",
            None,
            None,
            crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
        )
        .await
        .unwrap();
    assert_eq!(pending.entries.len(), 1);
    assert!(pending.entries[0].notice.is_err());
}

#[tokio::test]
async fn completion_notice_page_cap_reports_deferred_slots_at_the_real_model_boundary() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    create_pending_detached_children(&store, "notice-cap-root", 33).await;
    let provider = Arc::new(CompletionNoticeProbe::default());
    let events =
        run_completion_notice_prompt(Arc::clone(&store), "notice-cap-root", Arc::clone(&provider))
            .await;

    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let notice_count = requests[0]
            .iter()
            .filter(|message| message.content.starts_with("Detached subagent sa_"))
            .count();
        assert_eq!(notice_count, 32);
    }
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Progress(detail)
            if detail.contains("More pending detached completion notices remain")
    )));
    let pending = store
        .list_pending_completion_notices_page(
            "notice-cap-root",
            None,
            None,
            crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
        )
        .await
        .unwrap();
    assert_eq!(pending.entries.len(), 1);
}

#[tokio::test]
async fn notice_cursor_reaches_valid_rows_after_malformed_prefix_across_model_requests() {
    use sqlx::Connection as _;

    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("notice-cursor.db");
    let store = Arc::new(
        crate::history::History::connect(&database_path)
            .await
            .unwrap(),
    );
    let ids = create_pending_detached_children(&store, "notice-cursor-root", 33).await;

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&database_path)
        .create_if_missing(false);
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    for (index, id) in ids.iter().take(32).enumerate() {
        sqlx::query("UPDATE subagents SET id = ? WHERE id = ?")
            .bind(format!("malformed-{index}"))
            .bind(id.as_str())
            .execute(&mut connection)
            .await
            .unwrap();
    }
    connection.close().await.unwrap();

    let provider = Arc::new(CompletionNoticeToolProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let (invocation_tx, _invocation_rx) = mpsc::unbounded_channel();
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(InvocationProbeTool {
        observed: invocation_tx,
    }));
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(64);
    let runner = Arc::new(super::AgentRunner::new(
        Arc::clone(&store),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "notice-cursor".to_string(),
            provider: "completion-notice-tool-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = Arc::clone(&runner);
    let loop_task =
        tokio::spawn(async move { running.run_loop("notice-cursor-root", input_rx).await });
    runner.prompt("new user request".to_string()).await.unwrap();

    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            let complete = matches!(event, AgentEvent::PromptTurnComplete { .. });
            events.push(event);
            if complete {
                break;
            }
        }
    })
    .await
    .expect("two provider requests should complete");
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();

    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let notice_prefix = format!("Detached subagent {}", ids[32]);
        let first_request_notices = requests[0]
            .iter()
            .filter(|message| message.content.starts_with("Detached subagent sa_"))
            .count();
        assert_eq!(first_request_notices, 0);
        let valid_notice_index = requests[1]
            .iter()
            .position(|message| message.content.starts_with(&notice_prefix))
            .expect("the scan should continue past the malformed page prefix");
        let user_prompt_index = requests[1]
            .iter()
            .position(|message| message.content == "new user request")
            .expect("the user prompt should remain in history");
        assert!(valid_notice_index > user_prompt_index);
        assert!(!requests[1].iter().any(|message| {
            message
                .content
                .contains("PRIVATE_FULL_REPORT_MUST_NOT_BE_INCLUDED")
        }));
    }

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Progress(detail)
            if detail.contains("Could not confirm delivery for 32 detached completion notice slot")
                && detail.contains("More pending detached completion notices remain")
    )));
    let pending = store
        .list_pending_completion_notices_page(
            "notice-cursor-root",
            None,
            None,
            crate::history::MAX_COMPLETION_NOTICE_PAGE_SIZE,
        )
        .await
        .unwrap();
    assert_eq!(pending.entries.len(), 32);
    assert!(pending.entries.iter().all(|entry| entry.notice.is_err()));
}

#[tokio::test]
async fn dispatched_tool_invocations_carry_the_persisted_assistant_occurrence() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(OccurrenceProbeProvider::default());
    let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(InvocationProbeTool {
        observed: observed_tx,
    }));
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let (input_tx, input_rx) = mpsc::channel(32);
    let runner = Arc::new(super::AgentRunner::new(
        store.clone(),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "occurrence-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = runner.clone();
    let loop_task =
        tokio::spawn(async move { running.run_loop("occurrence-probe-session", input_rx).await });
    runner.prompt("start".to_string()).await.unwrap();

    let mut invocations = Vec::new();
    for _ in 0..2 {
        invocations.push(
            tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
                .await
                .expect("tool invocation should be observed")
                .expect("tool invocation channel should remain open"),
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            if matches!(event, AgentEvent::PromptTurnComplete { .. }) {
                break;
            }
        }
    })
    .await
    .expect("the probe turn should complete");

    let observed_operations: Vec<_> = invocations
        .iter()
        .map(|(operation_id, occurrence)| {
            let operation_id = operation_id.expect("accepted prompt has an operation id");
            let occurrence = occurrence
                .as_ref()
                .expect("dispatched tool has a persisted occurrence");
            assert_eq!(occurrence.parent_session_id, "occurrence-probe-session");
            (operation_id, occurrence)
        })
        .collect();
    assert_eq!(observed_operations[0].0, observed_operations[1].0);
    let issuing_message_id = observed_operations[0].1.issuing_message_id;
    assert_eq!(
        observed_operations[1].1.issuing_message_id,
        issuing_message_id
    );
    let mut call_ids = observed_operations
        .iter()
        .map(|(_, occurrence)| occurrence.call_id.as_str())
        .collect::<Vec<_>>();
    call_ids.sort_unstable();
    assert_eq!(call_ids, ["first-call", "second-call"]);

    let history = store
        .load_identified_entries("occurrence-probe-session")
        .await
        .unwrap();
    assert!(history.iter().any(|entry| {
        entry.id == issuing_message_id
            && matches!(
                &entry.entry,
                crate::history::HistoryEntry::Message(message)
                    if message.role == crate::history::Role::Assistant
                        && message.tool_calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>()
                            == ["first-call", "second-call"]
            )
    }));

    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn child_approval_ids_bind_to_each_persisted_assistant_batch() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(ReusedApprovalCallProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let tools = crate::tools::build_registry();
    let (event_tx, event_rx) = mpsc::channel(64);
    let (input_tx, input_rx) = mpsc::channel(64);
    let id = crate::identity::SubagentId::generate().unwrap();
    let actor_operation = OperationId::generate().unwrap();
    let proposal = Arc::new(std::sync::Mutex::new(None));
    let mut runner = super::AgentRunner::new(
        store.clone(),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "child".to_string(),
            provider: "reused-approval-call-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::subset(["bash"]).unwrap(),
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    runner
        .configure_one_run(
            actor_operation,
            "child task".to_string(),
            crate::agent::ChildActivitySink::new(|_| {}),
            None,
            Arc::clone(&proposal),
        )
        .unwrap();
    let mut actor = crate::agent::OneRunActor::start(
        id,
        actor_operation,
        Arc::new(runner),
        event_rx,
        input_rx,
        proposal,
        "child-approval-session".to_string(),
    );
    let control = actor.control();
    let mut events = actor.take_events().unwrap();

    let (first_message, first_request, first_call) =
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id,
                    calls,
                }) = events.recv().await
                {
                    break (
                        issuing_message_id,
                        request_id,
                        calls.into_iter().next().expect("one call needs approval"),
                    );
                }
            }
        })
        .await
        .expect("first batch should request approval");
    assert_eq!(first_call.id, "reused-provider-call-id");
    assert!(first_call.args.contains("echo first"));
    assert_eq!(
        first_request,
        format!("approval-message-{}", first_message.as_i64())
    );
    assert_eq!(
        control
            .resolve_approval(
                ToolCallId::from(first_request.as_str()),
                vec![(
                    ToolCallId::from(first_call.id.as_str()),
                    crate::agent::ApprovalDecision::Deny,
                )],
            )
            .await
            .unwrap(),
        crate::tools::subagent::ApprovalRouteOutcome::Applied
    );

    let (second_message, second_request, second_call) =
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id,
                    calls,
                }) = events.recv().await
                {
                    break (
                        issuing_message_id,
                        request_id,
                        calls.into_iter().next().expect("one call needs approval"),
                    );
                }
            }
        })
        .await
        .expect("second batch should request approval");
    assert_ne!(first_message, second_message);
    assert_ne!(first_request, second_request);
    assert_eq!(
        second_request,
        format!("approval-message-{}", second_message.as_i64())
    );
    assert_eq!(second_call.id, first_call.id);
    assert!(second_call.args.contains("echo second"));

    assert_eq!(
        control
            .resolve_approval(
                ToolCallId::from(first_request.as_str()),
                vec![(
                    ToolCallId::from(second_call.id.as_str()),
                    crate::agent::ApprovalDecision::AllowOnce,
                )],
            )
            .await
            .unwrap(),
        crate::tools::subagent::ApprovalRouteOutcome::AlreadyResolved
    );
    assert!(matches!(
        store.get_state("child-approval-session").await.unwrap(),
        AgentState::AwaitingApproval { request_id, .. }
            if request_id.as_str() == second_request
    ));

    assert_eq!(
        control
            .resolve_approval(
                ToolCallId::from(second_request.as_str()),
                vec![(
                    ToolCallId::from(second_call.id.as_str()),
                    crate::agent::ApprovalDecision::Deny,
                )],
            )
            .await
            .unwrap(),
        crate::tools::subagent::ApprovalRouteOutcome::Applied
    );
    let terminal = tokio::time::timeout(Duration::from_secs(5), actor.join())
        .await
        .expect("child finishes after the exact second response")
        .unwrap();
    control.wait_producers().await;
    assert_eq!(
        terminal.cause,
        crate::agent::child::ChildTerminalCause::Completed
    );
    assert_eq!(
        provider.requests.load(std::sync::atomic::Ordering::Relaxed),
        3
    );

    let history = store
        .load_identified_entries("child-approval-session")
        .await
        .unwrap();
    for (message_id, command) in [
        (first_message, "echo first"),
        (second_message, "echo second"),
    ] {
        assert!(history.iter().any(|entry| {
            entry.id == message_id
                && matches!(
                    &entry.entry,
                    crate::history::HistoryEntry::Message(message)
                        if message.role == crate::history::Role::Assistant
                            && message.tool_calls.len() == 1
                            && message.tool_calls[0].id.as_str() == "reused-provider-call-id"
                            && message.tool_calls[0].args.raw().contains(command)
                )
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_source_usage_exhausts_shared_cap_while_root_tool_is_active() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(TokenWakeProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(tokio::sync::Notify::new());
    let blocking_tool = Arc::new(BlockingTool {
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    });
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(blocking_tool);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (input_tx, input_rx) = mpsc::channel(64);
    let control_tx = input_tx.clone();
    let runtime = Arc::new(TokenWakeRuntime {
        authority: crate::agent::subagent::ActivityAuthority::default(),
        runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
        child_id: crate::identity::SubagentId::generate().unwrap(),
        child_activity: std::sync::Mutex::new(None),
        observed_ceiling: std::sync::Mutex::new(None),
        cleanup: Arc::new(TokenWakeCleanup::default()),
    });
    let runner = Arc::new(super::AgentRunner::new(
        store.clone(),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "token-wake-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::subset(["blocking-tool"]).unwrap(),
            budget: crate::agent::PromptTurnBudget {
                max_total_tokens: std::num::NonZeroU64::new(10),
                ..crate::agent::PromptTurnBudget::default()
            },
            max_history_bytes: None,
        }),
    ));
    runner.install_subagent_runtime(runtime.clone()).unwrap();
    let running = Arc::clone(&runner);
    let loop_task =
        tokio::spawn(async move { running.run_loop("token-wake-root", input_rx).await });
    runner.prompt("start".to_string()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("root tool should enter its active execution");

    runtime.report_child_usage(crate::agent::BudgetUsage {
        reported_input_tokens: 9,
        ..crate::agent::BudgetUsage::default()
    });
    control_tx
        .send(AgentInput::Steer(SteerRequest::new(
            "while-child-budget-crosses",
            "continue with the current task",
        )))
        .await
        .expect("root runner remains active");

    let usage = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(AgentEvent::BudgetExhausted { kind, usage, .. }) = event_rx.recv().await {
                assert_eq!(kind, crate::agent::BudgetKind::TotalTokens);
                break usage;
            }
        }
    })
    .await
    .expect("a child source wake should stop the active root operation");
    assert_eq!(usage.reported_input_tokens, 11);
    assert_eq!(
        provider.requests.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        runtime
            .cleanup
            .closes
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "budget cleanup must close the operation before halting active work"
    );
    tokio::time::timeout(Duration::from_secs(5), dropped.notified())
        .await
        .expect("the active root tool must be stopped");
    assert_eq!(
        store.get_state("token-wake-root").await.unwrap(),
        AgentState::Idle
    );

    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn budget_report_includes_root_usage_completed_during_cleanup_publication() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let done_waiting = Arc::new(tokio::sync::Notify::new());
    let release_done = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(BudgetSnapshotProvider {
        done_waiting: Arc::clone(&done_waiting),
        release_done: Arc::clone(&release_done),
    });
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let (event_tx, mut event_rx) = mpsc::channel(1);
    let (input_tx, input_rx) = mpsc::channel(32);
    let cleanup = Arc::new(TokenWakeCleanup::default());
    // Three notices: one is taken below, one refills the channel, one blocks.
    *cleanup.report.lock().unwrap() = crate::tools::subagent::CleanupReport {
        children: std::iter::repeat_with(|| crate::tools::subagent::ChildCleanup {
            id: crate::identity::SubagentId::generate().unwrap(),
            outcome: crate::tools::subagent::ChildCleanupOutcome::Aborted,
        })
        .take(3)
        .collect(),
    };
    let runtime = Arc::new(TokenWakeRuntime {
        authority: crate::agent::subagent::ActivityAuthority::default(),
        runtime_key: crate::identity::RuntimeKey::generate().unwrap(),
        child_id: crate::identity::SubagentId::generate().unwrap(),
        child_activity: std::sync::Mutex::new(None),
        observed_ceiling: std::sync::Mutex::new(None),
        cleanup: Arc::clone(&cleanup),
    });
    let runner = Arc::new(super::AgentRunner::new(
        store,
        providers,
        crate::tools::ToolRegistry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "budget-snapshot-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::None,
            budget: crate::agent::PromptTurnBudget {
                max_active_secs: std::num::NonZeroU64::new(20).unwrap(),
                max_total_tokens: std::num::NonZeroU64::new(7),
                ..crate::agent::PromptTurnBudget::default()
            },
            max_history_bytes: None,
        }),
    ));
    runner.install_subagent_runtime(runtime.clone()).unwrap();
    let running = Arc::clone(&runner);
    let loop_task =
        tokio::spawn(async move { running.run_loop("budget-snapshot-root", input_rx).await });
    runner.prompt("start".to_string()).await.unwrap();

    let text_seen = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(event_rx.recv().await, Some(AgentEvent::TextChunk(_))) {
                break;
            }
        }
    })
    .await;
    assert!(
        text_seen.is_ok(),
        "the root response should start streaming"
    );
    tokio::time::timeout(Duration::from_secs(5), done_waiting.notified())
        .await
        .expect("provider should wait after its initial text chunk");
    assert!(event_rx.is_empty(), "cleanup has not started yet");

    runtime.report_child_usage(crate::agent::BudgetUsage {
        model_requests: 2,
        tool_calls: 3,
        reported_input_tokens: 2,
        ..crate::agent::BudgetUsage::default()
    });
    // A paused clock auto-advances while SQLite works on its own thread, which
    // expires sqlx's 30 s acquire timeout. Jump less than that and resume.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(21)).await;
    tokio::time::resume();

    // Taking one notice proves publication started and leaves it blocked.
    let notice = tokio::time::timeout(Duration::from_secs(10), event_rx.recv())
        .await
        .expect("cleanup publication should start after the deadline");
    assert!(
        matches!(&notice, Some(AgentEvent::Progress(text)) if text.contains("cleanup is incomplete")),
        "{notice:?}"
    );
    assert_eq!(cleanup.closes.load(std::sync::atomic::Ordering::Relaxed), 1);

    release_done.notify_one();
    let ceiling = runtime
        .observed_ceiling
        .lock()
        .unwrap()
        .clone()
        .expect("the operation should expose its shared token ceiling");
    tokio::time::timeout(Duration::from_secs(10), ceiling.exhausted())
        .await
        .expect("the root response should be charged while cleanup is publishing");

    let usage = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = event_rx.recv().await.expect("event channel stays open");
            if let AgentEvent::BudgetExhausted { kind, usage, .. } = event {
                assert_eq!(kind, crate::agent::BudgetKind::ActiveTime);
                break usage;
            }
        }
    })
    .await
    .expect("the active-time budget should be reported");
    assert_eq!(usage.reported_input_tokens, 5);
    assert_eq!(usage.reported_output_tokens, 2);
    assert_eq!(usage.tool_calls, 3);
    assert_eq!(usage.model_requests, 1);
    assert_eq!(cleanup.closes.load(std::sync::atomic::Ordering::Relaxed), 1);

    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn child_usage_is_published_before_blocked_render_and_survives_cancel() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(BlockingUsageProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let (event_tx, event_rx) = mpsc::channel(1);
    let blocker_tx = event_tx.clone();
    let (input_tx, input_rx) = mpsc::channel(32);
    let late_prompt_tx = input_tx.clone();
    let (usage_tx, mut usage_rx) = mpsc::unbounded_channel();
    let activity = crate::agent::ChildActivitySink::new(|_| {}).with_usage_reporter(move |usage| {
        assert!(usage_tx.send(usage).is_ok());
    });
    let ceiling = crate::agent::budget::SharedTokenCeiling::new(
        std::num::NonZeroU64::new(10).expect("ten tokens is nonzero"),
    );
    let id = crate::identity::SubagentId::generate().unwrap();
    let actor_operation = OperationId::generate().unwrap();
    let proposal = Arc::new(std::sync::Mutex::new(None));
    let mut runner = super::AgentRunner::new(
        store.clone(),
        providers,
        crate::tools::ToolRegistry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "child".to_string(),
            provider: "blocking-usage-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::None,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    runner
        .configure_one_run(
            actor_operation,
            "child task".to_string(),
            activity,
            Some(ceiling.clone()),
            Arc::clone(&proposal),
        )
        .unwrap();
    let mut actor = crate::agent::OneRunActor::start(
        id,
        actor_operation,
        Arc::new(runner),
        event_rx,
        input_rx,
        proposal,
        "child-usage-session".to_string(),
    );
    let control = actor.control();
    let mut events = actor.take_events().unwrap();
    let text = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(AgentEvent::TextChunk(text)) = events.recv().await {
                break text;
            }
        }
    })
    .await
    .expect("child should render its partial response");
    assert_eq!(text, "partial child answer");

    blocker_tx
        .try_send(AgentEvent::Progress("hold rendering".to_string()))
        .expect("the event receiver should have room after the text chunk was consumed");
    provider.release_done.notify_one();
    let reported = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(usage) = usage_rx.recv().await
                && usage.reported_input_tokens == 8
            {
                break usage;
            }
        }
    })
    .await
    .expect("source usage is committed before StreamUsage waits on the renderer");
    assert_eq!(reported.reported_output_tokens, 4);
    assert_eq!(reported.cached_input_tokens, 3);
    assert_eq!(reported.cache_write_tokens, 1);
    assert!(ceiling.is_exhausted());
    assert_eq!(events.capacity(), 0);
    late_prompt_tx
        .try_send(AgentInput::Prompt("forged restart".to_string()))
        .expect("child input queue should accept the ignored prompt for the race check");

    control.cancel().await.unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(5), actor.join())
        .await
        .expect("cancellation should join the actor")
        .unwrap();
    control.wait_producers().await;
    assert_eq!(
        terminal.cause,
        crate::agent::child::ChildTerminalCause::Cancelled
    );
    assert_eq!(terminal.assistant_text, "partial child answer");
    assert_eq!(terminal.usage.model_requests, 1);
    assert_eq!(terminal.usage.reported_input_tokens, 8);
    assert_eq!(terminal.usage.reported_output_tokens, 4);

    let history = store
        .load_identified_entries("child-usage-session")
        .await
        .unwrap();
    assert!(history.iter().any(|entry| {
        matches!(
            &entry.entry,
            crate::history::HistoryEntry::Message(message)
                if message.role == crate::history::Role::Assistant
                    && message.content == "partial child answer"
        )
    }));
    assert!(!history.iter().any(|entry| {
        matches!(
            &entry.entry,
            crate::history::HistoryEntry::Message(message)
                if message.role == crate::history::Role::User
                    && message.content == "forged restart"
        )
    }));
}

#[tokio::test]
async fn child_join_can_be_cancelled_then_observe_forced_abort_and_producer_quiescence() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(NeverRespondProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let (event_tx, event_rx) = mpsc::channel(16);
    let (input_tx, input_rx) = mpsc::channel(16);
    let id = crate::identity::SubagentId::generate().unwrap();
    let actor_operation = OperationId::generate().unwrap();
    let proposal = Arc::new(std::sync::Mutex::new(None));
    let mut runner = super::AgentRunner::new(
        store,
        providers,
        crate::tools::ToolRegistry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "child".to_string(),
            provider: "never-respond-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::None,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    runner
        .configure_one_run(
            actor_operation,
            "child task".to_string(),
            crate::agent::ChildActivitySink::new(|_| {}),
            None,
            Arc::clone(&proposal),
        )
        .unwrap();
    let mut actor = crate::agent::OneRunActor::start(
        id,
        actor_operation,
        Arc::new(runner),
        event_rx,
        input_rx,
        proposal,
        "child-abort-session".to_string(),
    );
    let control = actor.control();
    let _events = actor.take_events().unwrap();
    tokio::time::timeout(Duration::from_secs(5), provider.started.notified())
        .await
        .expect("provider producer should start");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), actor.join())
            .await
            .is_err(),
        "dropping a join wait must retain the actor JoinHandle"
    );
    control.close_admission();
    control.abort();
    let error = tokio::time::timeout(Duration::from_secs(5), actor.join())
        .await
        .expect("forced abort should be observable by a later join")
        .unwrap_err();
    assert!(matches!(
        error,
        crate::agent::child::ChildActorError::Aborted
    ));
    tokio::time::timeout(Duration::from_secs(5), control.wait_producers())
        .await
        .expect("all tracked background producers should quiesce after abort");
}

#[tokio::test]
async fn admission_closed_during_factory_startup_prevents_seed_provider_request() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(NeverRespondProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let (event_tx, event_rx) = mpsc::channel(16);
    let (input_tx, input_rx) = mpsc::channel(16);
    let id = crate::identity::SubagentId::generate().unwrap();
    let actor_operation = OperationId::generate().unwrap();
    let proposal = Arc::new(std::sync::Mutex::new(None));
    let activity = crate::agent::ChildActivitySink::new(|_| {});
    activity.close_admission();
    let mut runner = super::AgentRunner::new(
        store,
        providers,
        crate::tools::ToolRegistry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "child".to_string(),
            provider: "never-respond-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::None,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    runner
        .configure_one_run(
            actor_operation,
            "cancel before startup".to_string(),
            activity,
            None,
            Arc::clone(&proposal),
        )
        .unwrap();
    let mut actor = crate::agent::OneRunActor::start(
        id,
        actor_operation,
        Arc::new(runner),
        event_rx,
        input_rx,
        proposal,
        "child-startup-cancel-session".to_string(),
    );
    let control = actor.control();
    let _events = actor.take_events().unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(5), actor.join())
        .await
        .expect("closed startup should terminate immediately")
        .unwrap();
    control.wait_producers().await;
    assert_eq!(
        terminal.cause,
        crate::agent::child::ChildTerminalCause::Cancelled
    );
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
async fn child_terminal_proposal_uses_the_final_response_not_prior_narration() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(ChildFinalResponseProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider);
    let (observed_tx, _observed_rx) = mpsc::unbounded_channel();
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(InvocationProbeTool {
        observed: observed_tx,
    }));
    let (event_tx, event_rx) = mpsc::channel(32);
    let (input_tx, input_rx) = mpsc::channel(32);
    let id = crate::identity::SubagentId::generate().unwrap();
    let actor_operation = OperationId::generate().unwrap();
    let proposal = Arc::new(std::sync::Mutex::new(None));
    let mut runner = super::AgentRunner::new(
        store.clone(),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "child".to_string(),
            provider: "child-final-response-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::subset(["invocation_probe"]).unwrap(),
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    runner
        .configure_one_run(
            actor_operation,
            "child task".to_string(),
            crate::agent::ChildActivitySink::new(|_| {}),
            None,
            Arc::clone(&proposal),
        )
        .unwrap();
    let mut actor = crate::agent::OneRunActor::start(
        id,
        actor_operation,
        Arc::new(runner),
        event_rx,
        input_rx,
        proposal,
        "child-final-response-session".to_string(),
    );
    let control = actor.control();
    let _events = actor.take_events().unwrap();
    let proposal = tokio::time::timeout(Duration::from_secs(5), actor.join())
        .await
        .expect("child should complete")
        .unwrap();
    control.wait_producers().await;
    assert_eq!(
        proposal.cause,
        crate::agent::child::ChildTerminalCause::Completed
    );
    assert_eq!(proposal.assistant_text, "final child answer");
}

#[tokio::test]
async fn run_loop_rejects_messages_racing_cancellation_without_admitting_them() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(BlockingSteerProvider::default());
    let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(InvocationProbeTool {
        observed: observed_tx,
    }));
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let (input_tx, input_rx) = mpsc::channel(32);
    let runner = Arc::new(super::AgentRunner::new(
        store.clone(),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "blocking-steer-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = runner.clone();
    let loop_task =
        tokio::spawn(async move { running.run_loop("blocking-steer-session", input_rx).await });
    runner.prompt("start".to_string()).await.unwrap();

    let (operation_id, occurrence) =
        tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
            .await
            .expect("tool invocation should be observed")
            .expect("tool invocation channel should remain open");
    let operation_id = operation_id.expect("accepted prompt has an operation id");
    assert!(occurrence.is_some());
    tokio::time::timeout(
        Duration::from_secs(5),
        provider.second_request_started.notified(),
    )
    .await
    .expect("the provider should be blocked on its second request");

    assert_eq!(
        runner
            .route_subagent_steer(
                operation_id,
                SteerRequest::new("accepted-before-cancel", "queued message"),
            )
            .await
            .unwrap(),
        SubagentSteerAck::Queued
    );
    let (racing_ack, racing_ack_rx) = tokio::sync::oneshot::channel();
    input_tx
        .try_send(AgentInput::CancelRequested)
        .expect("cancel should be queued");
    input_tx
        .try_send(AgentInput::SubagentSteer {
            operation: operation_id,
            request: SteerRequest::new("racing-cancel", "must not enter history"),
            ack: racing_ack,
        })
        .expect("racing message should be queued behind cancellation");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), racing_ack_rx)
            .await
            .expect("cleanup should resolve the racing message")
            .expect("actor should send a typed rejection"),
        SubagentSteerAck::Rejected(SteerRejection::PromptTurnCancelled)
    );

    let mut rejected_pending_message = false;
    let mut cancelled = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            match event {
                AgentEvent::SteerRejected {
                    id,
                    reason: SteerRejection::PromptTurnCancelled,
                } if id.as_str() == "accepted-before-cancel" => {
                    rejected_pending_message = true;
                }
                AgentEvent::PromptTurnCancelled => {
                    cancelled = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("cancellation should finish");
    assert!(rejected_pending_message);
    assert!(cancelled);
    assert_eq!(
        provider.requests.load(std::sync::atomic::Ordering::Relaxed),
        2
    );

    let history = store
        .load_identified_entries("blocking-steer-session")
        .await
        .unwrap();
    assert!(!history.iter().any(|entry| {
        matches!(
            &entry.entry,
            crate::history::HistoryEntry::Message(message)
                if message.role == crate::history::Role::User
                    && (message.content == "queued message"
                        || message.content == "must not enter history")
        )
    }));

    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn run_loop_routes_steer_before_expired_deadline_then_rejects_it() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(BlockingSteerProvider::default());
    let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(InvocationProbeTool {
        observed: observed_tx,
    }));
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let (input_tx, input_rx) = mpsc::channel(32);
    let budget = crate::agent::PromptTurnBudget {
        max_active_secs: std::num::NonZeroU64::new(30).expect("thirty seconds is nonzero"),
        ..crate::agent::PromptTurnBudget::default()
    };
    let runner = Arc::new(super::AgentRunner::new(
        store.clone(),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx.clone(),
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "blocking-steer-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget,
            max_history_bytes: None,
        }),
    ));
    let running = runner.clone();
    let loop_task =
        tokio::spawn(async move { running.run_loop("expired-steer-session", input_rx).await });
    runner.prompt("start".to_string()).await.unwrap();

    let (operation_id, occurrence) =
        tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
            .await
            .expect("tool invocation should be observed")
            .expect("tool invocation channel should remain open");
    let operation_id = operation_id.expect("accepted prompt has an operation id");
    assert!(occurrence.is_some());
    tokio::time::timeout(
        Duration::from_secs(5),
        provider.second_request_started.notified(),
    )
    .await
    .expect("the provider should be blocked on its second request");

    tokio::time::pause();
    let (steer_ack, steer_ack_rx) = tokio::sync::oneshot::channel();
    input_tx
        .try_send(AgentInput::SubagentSteer {
            operation: operation_id,
            request: SteerRequest::new("deadline-race", "must not enter history"),
            ack: steer_ack,
        })
        .unwrap();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), steer_ack_rx)
            .await
            .expect("the actor should acknowledge the queued steer")
            .expect("the actor should send a typed acknowledgement"),
        SubagentSteerAck::Queued
    );

    let mut rejected = false;
    let mut exhausted = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            match event {
                AgentEvent::SteerRejected {
                    id,
                    reason: SteerRejection::PromptTurnTerminated,
                } if id.as_str() == "deadline-race" => rejected = true,
                AgentEvent::BudgetExhausted {
                    kind: crate::agent::BudgetKind::ActiveTime,
                    ..
                } => {
                    exhausted = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the expired prompt should terminate");
    assert!(rejected);
    assert!(exhausted);
    assert_eq!(
        provider.requests.load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let history = store
        .load_identified_entries("expired-steer-session")
        .await
        .unwrap();
    assert!(!history.iter().any(|entry| {
        matches!(
            &entry.entry,
            crate::history::HistoryEntry::Message(message)
                if message.role == crate::history::Role::User
                    && message.content == "must not enter history"
        )
    }));

    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

fn compaction_warnings_for_session<'a>(log: &'a str, session_id: &str) -> Vec<&'a str> {
    let session_field = format!("session_id=\"{session_id}\"");
    log.lines()
        .filter(|line| {
            line.contains("context summarization did not produce an effective request")
                && line.contains(&session_field)
        })
        .collect()
}

#[test]
fn cleanup_keeps_only_inputs_that_outlive_the_current_operation() {
    assert!(survives_cleanup(&AgentInput::CancelRequested));
    assert!(survives_cleanup(&AgentInput::ShutdownRequested));
    assert!(survives_cleanup(&AgentInput::AgentSwitchRequested {
        agent: "plan".to_string(),
    }));
    assert!(!survives_cleanup(&AgentInput::Steer(SteerRequest::new(
        "root-message",
        "later",
    ))));
    let (ack, _ack_rx) = tokio::sync::oneshot::channel();
    assert!(!survives_cleanup(&AgentInput::SubagentSteer {
        operation: OperationId::generate().expect("operation identity is available"),
        request: SteerRequest::new("child-message", "later"),
        ack,
    }));
    assert!(!survives_cleanup(&AgentInput::ToolCompleted {
        id: ToolCallId::from("call"),
        result: "output".to_string(),
    }));
}

#[tokio::test(start_paused = true)]
async fn completion_input_survives_a_deadline_paused_by_the_source_clock() {
    let operation = OperationId::generate().expect("operation identity is available");
    let authority = crate::agent::subagent::ActivityAuthority::default();
    authority.bind_root_session("deadline-root");
    let (input_tx, mut input_rx) = mpsc::channel(8);
    let activity = authority.open_operation(operation, None, input_tx.clone());
    activity.set_root_activity(crate::agent::subagent::RootActivityState::Working);
    assert!(matches!(
        input_rx.try_recv(),
        Ok(AgentInput::SubagentActivityChanged { .. })
    ));

    let state = AgentState::ExecutingTools {
        pending: std::collections::HashSet::from([ToolCallId::from("held-tool")]),
    };
    let mut turn = super::TurnState::new(state);
    turn.tracker = Some(super::PromptTurnBudgetTracker::new(
        crate::agent::PromptTurnBudget {
            max_active_secs: std::num::NonZeroU64::new(1).expect("positive active limit"),
            ..crate::agent::PromptTurnBudget::default()
        },
    ));
    turn.tracker
        .as_mut()
        .expect("tracker initialized")
        .set_active(true, tokio::time::Instant::now());
    turn.activity = Some(activity.clone());

    let waiting = tokio::spawn(async move {
        let wake = turn.next_wake(&mut input_rx).await;
        (turn, wake)
    });
    tokio::task::yield_now().await;

    tokio::time::advance(Duration::from_millis(500)).await;
    input_tx
        .send(AgentInput::ToolCompleted {
            id: ToolCallId::from("held-tool"),
            result: "completed while source work was paused".to_string(),
        })
        .await
        .expect("runner receiver remains open");
    activity.set_root_activity(crate::agent::subagent::RootActivityState::Inactive);
    tokio::time::advance(Duration::from_millis(500)).await;

    let (turn, wake) = waiting.await.expect("next_wake task completes");
    assert!(!turn.active_time_exhausted());
    assert!(matches!(
        wake,
        super::Wake::Input(input) if matches!(*input, AgentInput::ToolCompleted { .. })
    ));
}

#[tokio::test]
async fn actor_queues_only_messages_for_its_current_operation() {
    let (event_tx, _event_rx) = mpsc::channel(8);
    let (input_tx, mut input_rx) = mpsc::channel(8);
    let runner = super::AgentRunner::new(
        Arc::new(crate::history::History::in_memory().await.unwrap()),
        crate::registry::Registry::new(),
        crate::registry::Registry::new(),
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "unused".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    );
    let state = AgentState::AwaitingLlm {
        phase: LlmPhase::Connecting,
    };
    let mut turn = super::TurnState::new(state.clone());
    let operation = OperationId::generate().expect("operation identity is available");
    turn.operation_id = Some(operation);
    turn.tracker = Some(super::PromptTurnBudgetTracker::new(
        crate::agent::PromptTurnBudget::default(),
    ));

    let other_operation = OperationId::generate().expect("operation identity is available");
    let (wrong_ack, wrong_ack_rx) = tokio::sync::oneshot::channel();
    let disposition = runner
        .handle_control(
            "actor-routing",
            &mut turn,
            &state,
            AgentInput::SubagentSteer {
                operation: other_operation,
                request: SteerRequest::new("wrong-operation", "ignored"),
                ack: wrong_ack,
            },
            &mut input_rx,
        )
        .await
        .unwrap();
    assert!(matches!(disposition, ControlDisposition::Handled));
    assert_eq!(
        wrong_ack_rx.await.unwrap(),
        SubagentSteerAck::Rejected(SteerRejection::OperationMismatch)
    );
    assert!(!turn.has_pending_steers());

    for index in 0..super::MAX_PENDING_STEERS {
        let (ack, ack_rx) = tokio::sync::oneshot::channel();
        let disposition = runner
            .handle_control(
                "actor-routing",
                &mut turn,
                &state,
                AgentInput::SubagentSteer {
                    operation,
                    request: SteerRequest::new(format!("message-{index}"), "x"),
                    ack,
                },
                &mut input_rx,
            )
            .await
            .unwrap();
        assert!(matches!(disposition, ControlDisposition::Handled));
        assert_eq!(ack_rx.await.unwrap(), SubagentSteerAck::Queued);
    }

    let (overflow_ack, overflow_ack_rx) = tokio::sync::oneshot::channel();
    let disposition = runner
        .handle_control(
            "actor-routing",
            &mut turn,
            &state,
            AgentInput::SubagentSteer {
                operation,
                request: SteerRequest::new("overflow", "x"),
                ack: overflow_ack,
            },
            &mut input_rx,
        )
        .await
        .unwrap();
    assert!(matches!(disposition, ControlDisposition::Handled));
    assert_eq!(
        overflow_ack_rx.await.unwrap(),
        SubagentSteerAck::Rejected(SteerRejection::QueueLimit)
    );
    assert_eq!(turn.pending_steers().count(), super::MAX_PENDING_STEERS);
}

impl crate::registry::Named for CompletionNoticeProbe {
    fn name(&self) -> &'static str {
        "completion-notice-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for CompletionNoticeProbe {
    async fn stream(
        &self,
        history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        self.requests.lock().unwrap().push(history.to_vec());
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk("handled notices".to_string()));
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: None,
            });
        }))
    }
}

impl crate::registry::Named for CompletionNoticeToolProbe {
    fn name(&self) -> &'static str {
        "completion-notice-tool-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for CompletionNoticeToolProbe {
    async fn stream(
        &self,
        history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let request = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(history.to_vec());
            requests.len() - 1
        };
        if request == 0 {
            let call = crate::providers::ToolCall {
                id: ToolCallId::from("notice-trigger-call"),
                name: "invocation_probe".to_string(),
                args: "{}".to_string().into(),
            };
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::ToolCalls(vec![call]));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::ToolCalls,
                    usage: None,
                });
            }))
        } else {
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::TextChunk("continued".to_string()));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            }))
        }
    }
}

impl crate::registry::Named for InvocationProbeTool {
    fn name(&self) -> &'static str {
        "invocation_probe"
    }
}

#[async_trait]
impl crate::tools::Tool for InvocationProbeTool {
    fn description(&self) -> &'static str {
        "Returns the immutable metadata supplied for this invocation."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        })
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &crate::tools::ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<crate::tools::ToolOutput> {
        Ok("captured".to_string().into())
    }

    async fn execute_invocation(
        &self,
        _raw_args: &str,
        _ctx: &crate::tools::ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
        invocation: &crate::tools::ToolInvocation,
    ) -> crate::tools::Result<crate::tools::ToolOutput> {
        self.observed
            .send((invocation.operation_id, invocation.occurrence.clone()))
            .map_err(|_| crate::tools::ToolError::Execution {
                message: "invocation observer ended".to_string(),
            })?;
        Ok("captured".to_string().into())
    }
}

impl crate::registry::Named for OccurrenceProbeProvider {
    fn name(&self) -> &'static str {
        "occurrence-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for OccurrenceProbeProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let request = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if request == 0 {
            let first = crate::providers::ToolCall {
                id: ToolCallId::from("first-call"),
                name: "invocation_probe".to_string(),
                args: "{}".to_string().into(),
            };
            let second = crate::providers::ToolCall {
                id: ToolCallId::from("second-call"),
                name: "invocation_probe".to_string(),
                args: "{}".to_string().into(),
            };
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::ToolCalls(vec![first, second]));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::ToolCalls,
                    usage: None,
                });
            }))
        } else {
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::TextChunk("finished".to_string()));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            }))
        }
    }
}

impl crate::registry::Named for ReusedApprovalCallProvider {
    fn name(&self) -> &'static str {
        "reused-approval-call-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for ReusedApprovalCallProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let request = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match request {
            0 | 1 => {
                let command = if request == 0 {
                    "echo first"
                } else {
                    "echo second"
                };
                let call = crate::providers::ToolCall {
                    id: ToolCallId::from("reused-provider-call-id"),
                    name: "bash".to_string(),
                    args: serde_json::json!({ "command": command }).to_string().into(),
                };
                Ok(Box::pin(stream! {
                    yield Ok(crate::providers::StreamEvent::ToolCalls(vec![call]));
                    yield Ok(crate::providers::StreamEvent::Done {
                        stop_reason: crate::providers::StopReason::ToolCalls,
                        usage: None,
                    });
                }))
            }
            _ => Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::TextChunk("finished".to_string()));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            })),
        }
    }
}

impl crate::registry::Named for TokenWakeProvider {
    fn name(&self) -> &'static str {
        "token-wake-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for TokenWakeProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        self.requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let call = crate::providers::ToolCall {
            id: ToolCallId::from("held-root-tool"),
            name: "blocking-tool".to_string(),
            args: "{}".to_string().into(),
        };
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::ToolCalls(vec![call]));
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::ToolCalls,
                usage: Some(crate::providers::TokenUsage {
                    input_tokens: 2,
                    ..crate::providers::TokenUsage::default()
                }),
            });
        }))
    }
}

impl crate::registry::Named for BudgetSnapshotProvider {
    fn name(&self) -> &'static str {
        "budget-snapshot-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for BudgetSnapshotProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let done_waiting = Arc::clone(&self.done_waiting);
        let release_done = Arc::clone(&self.release_done);
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk("partial root response".into()));
            done_waiting.notify_one();
            release_done.notified().await;
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: Some(crate::providers::TokenUsage {
                    input_tokens: 3,
                    output_tokens: 2,
                    ..crate::providers::TokenUsage::default()
                }),
            });
        }))
    }
}

impl TokenWakeRuntime {
    fn report_child_usage(&self, usage: crate::agent::BudgetUsage) {
        self.child_activity
            .lock()
            .unwrap()
            .as_ref()
            .expect("operation opened before child usage")
            .report_usage(usage);
    }
}

#[async_trait]
impl crate::tools::subagent::SubagentCleanup for TokenWakeCleanup {
    async fn close_and_cancel(
        &self,
        _operation: OperationId,
    ) -> crate::tools::subagent::CleanupReport {
        self.closes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.report.lock().unwrap().clone()
    }
}

impl crate::agent::child::SubagentRuntimeBridge for TokenWakeRuntime {
    fn cleanup(&self) -> Arc<dyn crate::tools::subagent::SubagentCleanup> {
        self.cleanup.clone()
    }

    fn bind_root_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<(), crate::agent::child::ChildRunnerError> {
        self.authority.bind_root_session(session_id);
        Ok(())
    }

    fn finish_operation(&self, _operation: OperationId) {}

    fn subscribe_operation_children(
        &self,
        _operation: OperationId,
    ) -> std::result::Result<
        crate::agent::child::OperationChildrenSubscription,
        crate::agent::child::ChildRunnerError,
    > {
        let (changed_tx, changed) = tokio::sync::watch::channel(0);
        drop(changed_tx);
        Ok(crate::agent::child::OperationChildrenSubscription {
            snapshot: crate::agent::child::OperationChildrenSnapshot {
                runtime_key: self.runtime_key.clone(),
                waiting: Vec::new(),
                persistence_failures: Vec::new(),
            },
            changed,
        })
    }

    fn operation_children(
        &self,
        _operation: OperationId,
    ) -> std::result::Result<
        crate::agent::child::OperationChildrenSnapshot,
        crate::agent::child::ChildRunnerError,
    > {
        Ok(crate::agent::child::OperationChildrenSnapshot {
            runtime_key: self.runtime_key.clone(),
            waiting: Vec::new(),
            persistence_failures: Vec::new(),
        })
    }

    fn open_operation(
        &self,
        operation: OperationId,
        ceiling: Option<crate::agent::budget::SharedTokenCeiling>,
        wake_tx: mpsc::Sender<AgentInput>,
        _event_tx: mpsc::Sender<AgentEvent>,
    ) -> std::result::Result<
        crate::agent::child::OperationActivityHandle,
        crate::agent::child::ChildRunnerError,
    > {
        *self.observed_ceiling.lock().unwrap() = ceiling.clone();
        let activity = self
            .authority
            .open_operation(operation, ceiling.clone(), wake_tx);
        let child_activity = self
            .authority
            .register_child(self.child_id.clone(), Some(operation))
            .with_usage_reporter({
                let activity = activity.clone();
                let child_id = self.child_id.clone();
                move |usage| {
                    if let Some(ceiling) = &ceiling {
                        ceiling.charge(Some(&crate::providers::TokenUsage {
                            input_tokens: usage.reported_input_tokens,
                            output_tokens: usage.reported_output_tokens,
                            cached_input_tokens: Some(usage.cached_input_tokens),
                            cache_write_tokens: usage.cache_write_tokens,
                        }));
                    }
                    activity.update_child_usage(&child_id, usage);
                }
            });
        *self.child_activity.lock().unwrap() = Some(child_activity);
        Ok(activity)
    }
}

impl crate::registry::Named for BlockingTool {
    fn name(&self) -> &'static str {
        "blocking-tool"
    }
}

#[async_trait]
impl crate::tools::Tool for BlockingTool {
    fn description(&self) -> &'static str {
        "waits until its root prompt turn is cancelled"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{}})
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &crate::tools::ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<crate::tools::ToolOutput> {
        struct SignalOnDrop(Arc<tokio::sync::Notify>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        self.started.notify_one();
        let _drop_signal = SignalOnDrop(Arc::clone(&self.dropped));
        std::future::pending::<crate::tools::Result<crate::tools::ToolOutput>>().await
    }
}

impl crate::registry::Named for BlockingSteerProvider {
    fn name(&self) -> &'static str {
        "blocking-steer-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for BlockingSteerProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let request = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if request == 0 {
            let call = crate::providers::ToolCall {
                id: ToolCallId::from("capture-operation"),
                name: "invocation_probe".to_string(),
                args: "{}".to_string().into(),
            };
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::ToolCalls(vec![call]));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::ToolCalls,
                    usage: None,
                });
            }))
        } else {
            self.second_request_started.notify_one();
            Ok(Box::pin(stream! {
                std::future::pending::<()>().await;
                if false {
                    yield Ok(crate::providers::StreamEvent::Done {
                        stop_reason: crate::providers::StopReason::EndTurn,
                        usage: None,
                    });
                }
            }))
        }
    }
}

impl Default for BlockingUsageProvider {
    fn default() -> Self {
        Self {
            release_done: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl crate::registry::Named for BlockingUsageProvider {
    fn name(&self) -> &'static str {
        "blocking-usage-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for BlockingUsageProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let release_done = Arc::clone(&self.release_done);
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk("partial child answer".to_string()));
            release_done.notified().await;
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: Some(crate::providers::TokenUsage {
                    input_tokens: 8,
                    output_tokens: 4,
                    cached_input_tokens: Some(3),
                    cache_write_tokens: 1,
                }),
            });
        }))
    }
}

impl crate::registry::Named for ChildFinalResponseProvider {
    fn name(&self) -> &'static str {
        "child-final-response-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for ChildFinalResponseProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let request = self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if request == 0 {
            let call = crate::providers::ToolCall {
                id: ToolCallId::from("child-narration-tool"),
                name: "invocation_probe".to_string(),
                args: "{}".to_string().into(),
            };
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::TextChunk("intermediate narration".to_string()));
                yield Ok(crate::providers::StreamEvent::ToolCalls(vec![call]));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::ToolCalls,
                    usage: None,
                });
            }))
        } else {
            Ok(Box::pin(stream! {
                yield Ok(crate::providers::StreamEvent::TextChunk("final child answer".to_string()));
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            }))
        }
    }
}

impl Default for NeverRespondProvider {
    fn default() -> Self {
        Self {
            started: Arc::new(tokio::sync::Notify::new()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl crate::registry::Named for NeverRespondProvider {
    fn name(&self) -> &'static str {
        "never-respond-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for NeverRespondProvider {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let started = Arc::clone(&self.started);
        Ok(Box::pin(stream! {
            started.notify_one();
            std::future::pending::<()>().await;
            if false {
                yield Ok(crate::providers::StreamEvent::Done {
                    stop_reason: crate::providers::StopReason::EndTurn,
                    usage: None,
                });
            }
        }))
    }
}

impl crate::registry::Named for ContinuationProviderProbe {
    fn name(&self) -> &'static str {
        "continuation-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for ContinuationProviderProbe {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        _tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        if !self
            .tool_finished
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(crate::providers::ProviderError::Protocol {
                provider: "continuation-probe".to_string(),
                message: "delegate continuation must execute before the provider request"
                    .to_string(),
            });
        }
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk(
                "continued child answer".to_string(),
            ));
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: None,
            });
        }))
    }
}

impl crate::registry::Named for ContinuationToolProbe {
    fn name(&self) -> &'static str {
        "delegate"
    }
}

#[async_trait]
impl crate::tools::Tool for ContinuationToolProbe {
    fn description(&self) -> &'static str {
        "Test-only delegate continuation probe."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "continue_from": { "type": "string" },
                "prompt": { "type": "string" }
            },
            "required": ["continue_from", "prompt"],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &crate::tools::ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<crate::tools::ToolOutput> {
        Ok("continued child".to_string().into())
    }

    async fn execute_invocation(
        &self,
        raw_args: &str,
        _ctx: &crate::tools::ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
        invocation: &crate::tools::ToolInvocation,
    ) -> crate::tools::Result<crate::tools::ToolOutput> {
        self.observed
            .send((
                raw_args.to_string(),
                invocation.operation_id,
                invocation.occurrence.clone(),
            ))
            .map_err(|_| crate::tools::ToolError::Execution {
                message: "continuation observer ended".to_string(),
            })?;
        self.tool_finished
            .store(true, std::sync::atomic::Ordering::Release);
        Ok("continued child".to_string().into())
    }
}

#[tokio::test]
async fn direct_subagent_continuation_persists_and_dispatches_delegate_before_model() {
    use crate::history::{HistoryEntry, Role};

    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let tool_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let provider = Arc::new(ContinuationProviderProbe {
        calls: std::sync::atomic::AtomicUsize::new(0),
        tool_finished: Arc::clone(&tool_finished),
    });
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(ContinuationToolProbe {
        observed: observed_tx,
        tool_finished,
    }));
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (input_tx, input_rx) = mpsc::channel(1);
    let runner = Arc::new(AgentRunner::new(
        Arc::clone(&store),
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "continuation-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = Arc::clone(&runner);
    let loop_task =
        tokio::spawn(async move { running.run_loop("continuation-root", input_rx).await });
    let id = crate::identity::SubagentId::try_from("sa_00000000000000000000000000000041")
        .expect("fixture child id is canonical");
    let prompt = "inspect the previous patch";
    runner
        .continue_subagent(id.clone(), prompt.to_string())
        .await
        .unwrap();

    let (raw_args, operation, occurrence) =
        tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
            .await
            .expect("delegate continuation should execute")
            .expect("delegate observer should remain open");
    let operation = operation.expect("accepted continuation owns a prompt operation");
    let occurrence = occurrence.expect("delegate call has a durable occurrence");
    assert_eq!(occurrence.parent_session_id, "continuation-root");
    assert!(operation.get() > 0);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw_args).unwrap(),
        serde_json::json!({ "continue_from": id.as_str(), "prompt": prompt })
    );

    let mut saw_tool_batch = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            match event {
                AgentEvent::ToolBatch { calls, .. } => {
                    saw_tool_batch = calls.iter().any(|call| call.name == "delegate");
                }
                AgentEvent::PromptTurnComplete { response } => {
                    assert_eq!(response, "continued child answer");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("continued prompt turn should complete");
    assert!(saw_tool_batch);
    assert_eq!(
        provider.calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the provider runs after the direct delegate action returns"
    );

    let entries = store
        .load_identified_entries("continuation-root")
        .await
        .unwrap();
    let messages: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            HistoryEntry::Message(message) => Some((entry.id, message)),
            _ => None,
        })
        .collect();
    assert_eq!(messages[0].1.role, Role::User);
    assert_eq!(messages[0].1.content, prompt);
    let assistant_call = messages
        .iter()
        .find(|(message_id, message)| {
            *message_id == occurrence.issuing_message_id
                && message.role == Role::Assistant
                && message.tool_calls.len() == 1
        })
        .expect("continuation is represented by one assistant tool occurrence");
    assert_eq!(assistant_call.1.tool_calls[0].name, "delegate");
    assert_eq!(assistant_call.1.tool_calls[0].id, occurrence.call_id);
    assert!(messages.iter().any(|(_, message)| {
        message.role == Role::Tool
            && message.tool_call_id.as_deref() == Some(occurrence.call_id.as_str())
    }));

    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn direct_subagent_continuation_returns_busy_error_while_parent_is_active() {
    let store = Arc::new(crate::history::History::in_memory().await.unwrap());
    let provider = Arc::new(NeverRespondProvider::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let tool_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (observed_tx, _observed_rx) = mpsc::unbounded_channel();
    let mut tools: crate::tools::ToolRegistry = crate::registry::Registry::new();
    tools.add(Arc::new(ContinuationToolProbe {
        observed: observed_tx,
        tool_finished,
    }));
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let (input_tx, input_rx) = mpsc::channel(1);
    let runner = Arc::new(AgentRunner::new(
        store,
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(std::env::current_dir().unwrap()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "test".to_string(),
            provider: "never-respond-probe".to_string(),
            system_prompt: "test".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = Arc::clone(&runner);
    let loop_task =
        tokio::spawn(async move { running.run_loop("busy-continuation-root", input_rx).await });
    runner.prompt("hold this turn".to_string()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), provider.started.notified())
        .await
        .expect("the parent model request should be active");

    let id = crate::identity::SubagentId::try_from("sa_00000000000000000000000000000042")
        .expect("fixture child id is canonical");
    let error = runner
        .continue_subagent(id, "continue it".to_string())
        .await
        .expect_err("a busy parent must reject direct continuation");
    assert!(error.to_string().contains("parent turn is active"));

    runner.cancel().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            if matches!(event, AgentEvent::PromptTurnCancelled) {
                break;
            }
        }
    })
    .await
    .expect("the active prompt turn should be cancellable");
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
}

#[test]
fn subagent_continuation_debug_omits_prompt_text() {
    let request = crate::agent::SubagentContinuationRequest::new(
        crate::identity::SubagentId::try_from("sa_00000000000000000000000000000043")
            .expect("fixture child id is canonical"),
        "sensitive continuation prompt",
    );
    let debug = format!("{request:?}");
    assert!(debug.contains("prompt_bytes"));
    assert!(!debug.contains("sensitive continuation prompt"));
}

#[tokio::test]
async fn owner_protocol_precedes_queued_cancel_even_at_active_time_deadline() {
    let (input_tx, mut input_rx) = mpsc::channel(1);
    input_tx
        .send(AgentInput::CancelRequested)
        .await
        .expect("bounded input channel has room for the cancel");
    let operation = OperationId::generate().expect("operation identity is available");
    let mut turn = super::TurnState::new(AgentState::AwaitingLlm {
        phase: LlmPhase::Connecting,
    });
    turn.operation_id = Some(operation);
    let mut budget = super::PromptTurnBudgetTracker::new(crate::agent::PromptTurnBudget {
        max_active_secs: std::num::NonZeroU64::new(1).expect("one is nonzero"),
        ..crate::agent::PromptTurnBudget::default()
    });
    budget.set_active(true, tokio::time::Instant::now() - Duration::from_secs(2));
    turn.tracker = Some(budget);
    turn.owner_protocol = Some(AgentInput::LlmCompleted {
        calls: vec![crate::providers::ToolCall {
            id: ToolCallId::from("direct-continuation-call"),
            name: "delegate".to_string(),
            args: "{\"continue_from\":\"sa_00000000000000000000000000000043\",\"prompt\":\"continue\"}"
                .into(),
        }],
        issuing_message_id: Some(crate::history::MessageId::from(9)),
        response: String::new(),
        stop_reason: Some(crate::providers::StopReason::ToolCalls),
        produced_text: false,
        usage: None,
    });

    let first = turn.next_wake(&mut input_rx).await;
    assert!(matches!(
        first,
        super::Wake::Input(input) if matches!(*input, AgentInput::LlmCompleted { .. })
    ));
    let second = turn.next_wake(&mut input_rx).await;
    assert!(matches!(
        second,
        super::Wake::Input(input) if matches!(*input, AgentInput::CancelRequested)
    ));
}

#[derive(Debug, Default)]
struct RequestToolsProbe {
    requests: std::sync::Mutex<Vec<Vec<serde_json::Value>>>,
}

impl crate::registry::Named for RequestToolsProbe {
    fn name(&self) -> &'static str {
        "request-tools-probe"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for RequestToolsProbe {
    async fn stream(
        &self,
        _history: &[crate::history::Message],
        tools: &[serde_json::Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> std::result::Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        self.requests.lock().unwrap().push(tools.to_vec());
        Ok(Box::pin(stream! {
            yield Ok(crate::providers::StreamEvent::TextChunk("done".to_string()));
            yield Ok(crate::providers::StreamEvent::Done {
                stop_reason: crate::providers::StopReason::EndTurn,
                usage: None,
            });
        }))
    }
}

#[derive(Debug, Default)]
struct ShortlistTool {
    shortlist: std::sync::Mutex<&'static str>,
}

impl crate::registry::Named for ShortlistTool {
    fn name(&self) -> &str {
        "shortlist"
    }
}

#[async_trait]
impl crate::tools::Tool for ShortlistTool {
    fn description(&self) -> &str {
        "test"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({ "title": *self.shortlist.lock().unwrap() })
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &crate::tools::ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<crate::tools::ToolOutput> {
        Ok(crate::tools::ToolOutput::from(String::new()))
    }
}

#[tokio::test]
async fn each_request_carries_the_current_tool_schema() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(
        crate::history::History::connect(&directory.path().join("history.db"))
            .await
            .unwrap(),
    );
    let provider = Arc::new(RequestToolsProbe::default());
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.add(provider.clone());
    let tool = Arc::new(ShortlistTool::default());
    *tool.shortlist.lock().unwrap() = "before";
    let mut tools = crate::tools::ToolRegistry::new();
    tools.add(tool.clone());
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(64);
    let runner = Arc::new(super::AgentRunner::new(
        store,
        providers,
        tools,
        crate::tools::ExecutionContext::with_test_policy(directory.path().to_path_buf()),
        event_tx,
        input_tx,
        Arc::new(crate::agent::AgentSpec {
            name: "shortlist".to_string(),
            provider: "request-tools-probe".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let running = Arc::clone(&runner);
    let loop_task = tokio::spawn(async move { running.run_loop("shortlist", input_rx).await });

    for shortlist in ["before", "after"] {
        *tool.shortlist.lock().unwrap() = shortlist;
        runner.prompt("go".to_string()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                event_rx.recv().await.expect("runner stays alive"),
                AgentEvent::PromptTurnComplete { .. }
            ) {}
        })
        .await
        .expect("the turn should complete");
    }
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();

    let titles: Vec<serde_json::Value> = provider
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|tools| tools[0]["function"]["parameters"]["title"].clone())
        .collect();
    assert_eq!(titles, ["before", "after"]);
}
