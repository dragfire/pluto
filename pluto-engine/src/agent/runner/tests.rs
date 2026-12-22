use std::collections::VecDeque;
use std::time::SystemTime;

use super::compaction::{
    CompactionContinuation, CompactionHistorySnapshot, await_compaction_continuation,
    selected_user_prompts_are_pinned,
};
use super::grants::resolve_grant;
use super::turn::{drain_prompt_turn_inputs, preempts_budget};
use super::{AgentEvent, AgentInput, AgentRunner, CompactionFailure};
use crate::agent::compaction::{SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_SYSTEM_PROMPT};
use crate::agent::protocol::{CompactionBudgetDecision, ContextSnapshot};
use crate::providers::ProviderError;
use crate::providers::ToolCallId;
use crate::store::HistoryStore;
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
            max_history_bytes: None,
        }),
    ));
    let running = runner.clone();
    let loop_task = tokio::spawn(async move { running.run_loop(session_id, input_rx).await });
    input_tx
        .send(AgentInput::Prompt("new turn".to_string()))
        .await
        .unwrap();
    let mut snapshots = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match event_rx.recv().await {
                Some(AgentEvent::ContextSnapshot(snapshot)) => snapshots.push(snapshot),
                Some(AgentEvent::PromptTurnComplete { .. }) => break,
                Some(_) => {}
                None => break,
            }
        }
    })
    .await
    .expect("the probe turn should complete");
    runner.shutdown().await.unwrap();
    loop_task.await.unwrap().unwrap();
    (provider.requests.lock().unwrap().clone(), snapshots)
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

fn checkpointed_history() -> crate::store::CompactedHistory {
    crate::store::CompactedHistory {
        checkpoint: Some(crate::store::Checkpoint {
            id: crate::history::MessageId::from(10),
            covers_through_id: crate::history::MessageId::from(8),
            content: "checkpoint".to_string(),
        }),
        pinned: vec![selected_user(1, "same text").entry.into_message()],
        ..crate::store::CompactedHistory::default()
    }
}

#[test]
fn pinned_prompt_deferral_tracks_which_rows_reconstruction_will_keep() {
    let no_checkpoint = crate::store::CompactedHistory::default();
    let one = [selected_user(1, "opening")];
    let two = [selected_user(1, "opening"), selected_user(2, "followup")];
    let three = [
        selected_user(1, "opening"),
        selected_user(2, "followup"),
        selected_user(3, "latest"),
    ];

    assert!(selected_user_prompts_are_pinned(
        &no_checkpoint,
        &one,
        false
    ));
    assert!(selected_user_prompts_are_pinned(
        &no_checkpoint,
        &two,
        false
    ));
    assert!(!selected_user_prompts_are_pinned(
        &no_checkpoint,
        &three,
        false
    ));
    assert!(selected_user_prompts_are_pinned(&no_checkpoint, &one, true));

    let checkpointed = checkpointed_history();
    assert!(selected_user_prompts_are_pinned(&checkpointed, &one, false));
    let duplicate_prompt_after_coverage = [selected_user(9, "same text")];
    assert!(
        !selected_user_prompts_are_pinned(&checkpointed, &duplicate_prompt_after_coverage, true),
        "a selected row after the old coverage boundary is not the pinned opening row"
    );
    assert!(!selected_user_prompts_are_pinned(
        &checkpointed,
        &two,
        false
    ));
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
    let (requests, snapshots) =
        run_probe_turn("duplicate-after-checkpoint", store.clone(), provider).await;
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
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let session_id = "compaction-log";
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
                        max_history_bytes: None,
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
    // The capture is global, so a test running beside this one that fails a
    // summary logs the same sentence into the same buffer. Its warning
    // carries a different session id, and counting it made this assertion a
    // race: seen as 4 lines where the one this test emits is 1.
    let ours = |line: &&str| {
        line.contains("context summarization did not produce an effective request")
            && line.contains("session_id=\"compaction-log\"")
    };
    let default_warnings: Vec<&str> = default_log.lines().filter(ours).collect();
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
    let payload_warnings: Vec<&str> = payload_log.lines().filter(ours).collect();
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
            probe_message(crate::history::Role::Assistant, "selected work"),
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
            max_history_bytes: None,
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
        (crate::history::Role::Assistant, "selected work".to_string()),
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
            max_history_bytes: None,
        }),
    ));
    let cancel = tokio_util::sync::CancellationToken::new();
    let worker = runner.spawn_llm_task(
        "finish-ack-cancel",
        input_tx,
        cancel.clone(),
        Duration::from_secs(5),
        Arc::new(std::sync::atomic::AtomicU32::new(0)),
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

/// R02. Adding a provider mid-session republishes the registry; the
/// credential policy was computed once at launch and never moved, so the
/// new provider authenticated with a variable `bash` could still read.
///
/// Driven through `reload_providers` and a real child process, because
/// that is the crossing: asserting on the policy's own accessor would
/// pass even if the exclusion never reached a spawned command.
#[tokio::test]
async fn reloading_providers_hides_the_new_credential_from_the_next_command() {
    use crate::tools::{ExecutionContext, ExecutionGrant, Tool, bash::BashTool};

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
                ExecutionGrant::host_approved(),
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

/// The fault that left no trace: `emit` logs `Error` at debug and the
/// default filter is `pluto=info`, so a session that faulted repeatedly
/// had nothing in its logs. Driven through the real runner and read from
/// what a subscriber actually received.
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
    let warning = off
        .full_log
        .lines()
        .find(|line| line.contains("could not be classified for approval"))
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
        .find(|line| line.contains("could not be classified for approval"))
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
        ToolError::ExecutionWithArtifact {
            message: ARGUMENT_SENTINEL.to_string(),
            artifact_path: "/workspace/a.txt".to_string(),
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
    for input in [
        AgentInput::ToolCompleted {
            id: ToolCallId::from("settled"),
            result: "output".to_string(),
        },
        AgentInput::AgentSwitchRequested {
            agent: "plan".to_string(),
        },
        AgentInput::StreamingStarted,
        AgentInput::ShutdownRequested,
        AgentInput::LlmCancelled,
    ] {
        tx.send(input).await.expect("queue input");
    }

    let mut deferred = VecDeque::new();
    drain_prompt_turn_inputs(&mut rx, &mut deferred, "test");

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

/// The defect this rewrite exists to fix: approving one `bash` call used to
/// authorize every later `bash` call, whatever it ran.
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
