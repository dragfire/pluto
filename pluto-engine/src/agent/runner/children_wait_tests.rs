use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_stream::stream;
use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot, watch};

use super::AgentRunner;
use crate::agent::child::{
    ChildRunnerError, OperationActivityHandle, OperationChildrenSnapshot,
    OperationChildrenSubscription, SubagentRuntimeBridge,
};
use crate::agent::subagent::ActivityAuthority;
use crate::agent::{AgentEvent, AgentInput, AgentSpec, BudgetKind, PromptTurnBudget, ToolFilter};
use crate::history::{
    CompletionNoticeKind, History, HistoryEntry, Message, MessageId, NoticeId, NoticeState, Role,
    SubagentMode, SubagentRecord, SubagentRecordStatus, SubagentRegistration,
    SubagentTerminalStatus, SubagentTerminalUpdate, ToolCallOccurrence,
};
use crate::identity::{OperationId, RuntimeKey, SubagentId};
use crate::providers::{
    LlmProvider, LlmProviderRegistry, LlmRequestOptions, ProviderError, StopReason, StreamEvent,
    TokenStream, ToolCall, ToolCallId,
};
use crate::store::{SubagentTerminalWrite, WorkspaceKey};
use crate::tools::subagent::{CleanupReport, SubagentCleanup};

const PROVIDER: &str = "children-wait-probe";
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

type SubscribeHook = Box<dyn FnOnce(&ChildWaitRuntime) + Send>;

#[derive(Debug, Default)]
struct ChildWaitLive {
    waiting: Vec<SubagentId>,
    persistence_failures: Vec<(SubagentId, String)>,
}

/// A scriptable bridge. The snapshot is captured under the same lock as the
/// subscription, mirroring the supervisor's admission-lock contract.
struct ChildWaitRuntime {
    authority: ActivityAuthority,
    runtime_key: RuntimeKey,
    live: Mutex<ChildWaitLive>,
    changed: watch::Sender<u64>,
    operation: watch::Sender<Option<OperationId>>,
    cleanup: Arc<CountingCleanup>,
    on_first_subscribe: Mutex<Option<SubscribeHook>>,
    discarded_activity_wakes: Mutex<Option<mpsc::Receiver<AgentInput>>>,
}

impl fmt::Debug for ChildWaitRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChildWaitRuntime")
            .field("runtime_key", &self.runtime_key)
            .finish_non_exhaustive()
    }
}

impl ChildWaitRuntime {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            authority: ActivityAuthority::default(),
            runtime_key: RuntimeKey::generate().expect("runtime key generates"),
            live: Mutex::new(ChildWaitLive::default()),
            changed: watch::channel(0).0,
            operation: watch::channel(None).0,
            cleanup: Arc::new(CountingCleanup::default()),
            on_first_subscribe: Mutex::new(None),
            discarded_activity_wakes: Mutex::new(None),
        })
    }

    fn set_live(&self, waiting: Vec<SubagentId>, persistence_failures: Vec<(SubagentId, String)>) {
        let mut live = self.live.lock().unwrap();
        live.waiting = waiting;
        live.persistence_failures = persistence_failures;
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    fn snapshot_locked(&self, live: &ChildWaitLive) -> OperationChildrenSnapshot {
        OperationChildrenSnapshot {
            runtime_key: self.runtime_key.clone(),
            waiting: live.waiting.clone(),
            persistence_failures: live.persistence_failures.clone(),
        }
    }

    fn retained_failures(&self) -> Vec<SubagentId> {
        self.live
            .lock()
            .unwrap()
            .persistence_failures
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn opened_operation(&self) -> OperationId {
        let mut operation = self.operation.subscribe();
        let opened = tokio::time::timeout(EVENT_TIMEOUT, operation.wait_for(Option::is_some))
            .await
            .expect("the root opened an operation")
            .expect("operation watch stays open");
        opened.expect("wait_for returned an opened operation")
    }
}

#[async_trait]
impl SubagentRuntimeBridge for ChildWaitRuntime {
    fn cleanup(&self) -> Arc<dyn SubagentCleanup> {
        self.cleanup.clone()
    }

    fn bind_root_session(&self, session_id: &str) -> Result<(), ChildRunnerError> {
        self.authority.bind_root_session(session_id);
        Ok(())
    }

    fn finish_operation(&self, _operation: OperationId) {}

    fn subscribe_operation_children(
        &self,
        _operation: OperationId,
    ) -> Result<OperationChildrenSubscription, ChildRunnerError> {
        let subscription = {
            let live = self.live.lock().unwrap();
            OperationChildrenSubscription {
                changed: self.changed.subscribe(),
                snapshot: self.snapshot_locked(&live),
            }
        };
        let hook = self.on_first_subscribe.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(self);
        }
        Ok(subscription)
    }

    fn operation_children(
        &self,
        _operation: OperationId,
    ) -> Result<OperationChildrenSnapshot, ChildRunnerError> {
        Ok(self.snapshot_locked(&self.live.lock().unwrap()))
    }

    fn open_operation(
        &self,
        operation: OperationId,
        ceiling: Option<crate::agent::budget::SharedTokenCeiling>,
        _wake_tx: mpsc::Sender<AgentInput>,
        _event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<OperationActivityHandle, ChildRunnerError> {
        // Activity wakes also re-run the wait guard, and the root's own entry
        // into the wait emits one. Sinking them leaves the lifecycle
        // subscription and the retry timer as the only wake sources.
        let (activity_wake_tx, activity_wakes) = mpsc::channel(64);
        *self.discarded_activity_wakes.lock().unwrap() = Some(activity_wakes);
        let activity = self
            .authority
            .open_operation(operation, ceiling, activity_wake_tx);
        self.operation.send_replace(Some(operation));
        Ok(activity)
    }
}

#[derive(Debug, Default)]
struct CountingCleanup {
    closes: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl SubagentCleanup for CountingCleanup {
    async fn close_and_cancel(&self, _operation: OperationId) -> CleanupReport {
        self.closes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        CleanupReport::default()
    }
}

/// Answers each request with the next scripted text. The first response waits
/// for a gate so a test can register rows under the live operation first.
struct ChildWaitProvider {
    requests: Mutex<Vec<Vec<Message>>>,
    replies: Mutex<VecDeque<&'static str>>,
    first_response_gate: Mutex<Option<oneshot::Receiver<()>>>,
    request_count: watch::Sender<usize>,
}

impl fmt::Debug for ChildWaitProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChildWaitProvider")
            .finish_non_exhaustive()
    }
}

impl crate::registry::Named for ChildWaitProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }
}

#[async_trait]
impl LlmProvider for ChildWaitProvider {
    async fn stream(
        &self,
        history: &[Message],
        _tools: &[serde_json::Value],
        _options: LlmRequestOptions,
    ) -> Result<TokenStream, ProviderError> {
        self.requests.lock().unwrap().push(history.to_vec());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("the test scripted a reply for every request");
        let gate = self.first_response_gate.lock().unwrap().take();
        self.request_count.send_modify(|count| *count += 1);
        Ok(Box::pin(stream! {
            if let Some(gate) = gate {
                gate.await.expect("the test releases the first response");
            }
            yield Ok(StreamEvent::TextChunk(reply.to_string()));
            yield Ok(StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: None,
            });
        }))
    }
}

impl ChildWaitProvider {
    fn requests(&self) -> Vec<Vec<Message>> {
        self.requests.lock().unwrap().clone()
    }
}

struct Harness {
    _directory: tempfile::TempDir,
    database_path: PathBuf,
    root: &'static str,
    store: Arc<History>,
    runtime: Arc<ChildWaitRuntime>,
    provider: Arc<ChildWaitProvider>,
    runner: Arc<AgentRunner>,
    events: mpsc::Receiver<AgentEvent>,
    seen: Vec<AgentEvent>,
    loop_task: tokio::task::JoinHandle<super::Result<()>>,
    release_first_response: Option<oneshot::Sender<()>>,
    delegation: MessageId,
}

impl Harness {
    async fn start(
        root: &'static str,
        replies: &[&'static str],
        budget: PromptTurnBudget,
        runtime: Arc<ChildWaitRuntime>,
    ) -> Self {
        let directory = tempfile::tempdir().expect("database directory");
        let database_path = directory.path().join("children-wait.db");
        let store = Arc::new(History::connect(&database_path).await.unwrap());
        store
            .register_session(root, &WorkspaceKey::new(&std::env::temp_dir()))
            .await
            .unwrap();
        let delegation = Message {
            role: Role::Assistant,
            content: "delegating".to_string(),
            tool_call_id: None,
            tool_calls: (1..=4)
                .map(|number| ToolCall {
                    id: ToolCallId::from(format!("child-call-{number}")),
                    name: "delegate".to_string(),
                    args: "{}".to_string().into(),
                })
                .collect(),
            reasoning: None,
            tool_status: None,
        };
        let delegation = store
            .append_message_identified(root, delegation)
            .await
            .unwrap();

        let (release_first_response, gate) = oneshot::channel();
        let provider = Arc::new(ChildWaitProvider {
            requests: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.iter().copied().collect()),
            first_response_gate: Mutex::new(Some(gate)),
            request_count: watch::channel(0).0,
        });
        let mut providers: LlmProviderRegistry = crate::registry::Registry::new();
        let provider_trait: Arc<dyn LlmProvider> = provider.clone();
        providers.add(provider_trait);
        let (event_tx, events) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(128);
        let runner = Arc::new(AgentRunner::new(
            Arc::clone(&store),
            providers,
            crate::tools::ToolRegistry::new(),
            crate::tools::ExecutionContext::with_test_policy(std::env::temp_dir()),
            event_tx,
            input_tx,
            Arc::new(AgentSpec {
                name: "children-wait-test".to_string(),
                provider: PROVIDER.to_string(),
                system_prompt: "You are a test agent.".to_string(),
                tools: ToolFilter::None,
                budget,
                max_history_bytes: None,
            }),
        ));
        let bridge: Arc<dyn SubagentRuntimeBridge> = runtime.clone();
        runner.install_subagent_runtime(bridge).unwrap();
        let running = Arc::clone(&runner);
        let loop_task = tokio::spawn(async move { running.run_loop(root, input_rx).await });
        Self {
            _directory: directory,
            database_path,
            root,
            store,
            runtime,
            provider,
            runner,
            events,
            seen: Vec::new(),
            loop_task,
            release_first_response: Some(release_first_response),
            delegation,
        }
    }

    /// Submits a prompt and returns its operation once the first model request
    /// is in flight, so rows registered next cannot reach the prompt boundary.
    async fn prompt_and_hold_first_response(&mut self, text: &str) -> OperationId {
        let mut requests = self.provider.request_count.subscribe();
        self.runner.prompt(text.to_string()).await.unwrap();
        let operation = self.runtime.opened_operation().await;
        tokio::time::timeout(EVENT_TIMEOUT, requests.wait_for(|count| *count >= 1))
            .await
            .expect("the first model request started")
            .expect("request counter stays open");
        operation
    }

    fn release_first_response(&mut self) {
        self.release_first_response
            .take()
            .expect("the first response is released once")
            .send(())
            .expect("the provider still holds the first response");
    }

    async fn register_child(
        &self,
        number: u8,
        mode: SubagentMode,
        operation: Option<OperationId>,
        runtime_key: &RuntimeKey,
    ) -> SubagentId {
        let id = SubagentId::try_from(format!("sa_{number:032x}")).expect("canonical fixture id");
        self.store
            .register_subagent(SubagentRegistration {
                id: id.clone(),
                child_session_id: format!("{}-child-{number}", self.root),
                occurrence: ToolCallOccurrence {
                    parent_session_id: self.root.to_string(),
                    issuing_message_id: self.delegation,
                    call_id: ToolCallId::from(format!("child-call-{number}")),
                },
                operation_id: operation.map(|operation| operation.to_string()),
                runtime_key: runtime_key.clone(),
                agent: "build".to_string(),
                model: "test-model".to_string(),
                mode,
                prompt: "inspect the fixture".to_string(),
                title: format!("child {number}"),
                started_at: SystemTime::now(),
                continuation_of: None,
            })
            .await
            .unwrap();
        id
    }

    async fn finish_child(&self, id: &SubagentId, status: SubagentTerminalStatus) {
        let ended_at = SystemTime::now();
        assert_eq!(
            self.store
                .finish_subagent(
                    self.root,
                    id,
                    SubagentTerminalUpdate {
                        status,
                        outcome: serde_json::json!({
                            "status": status.to_string(),
                            "summary": "fixture report",
                            "changed_files": { "tracked": [], "shared": [] }
                        }),
                        input_tokens: Some(1),
                        output_tokens: Some(1),
                        ended_at,
                        retired_at: ended_at,
                    },
                )
                .await
                .unwrap(),
            SubagentTerminalWrite::Applied
        );
    }

    async fn record(&self, id: &SubagentId) -> SubagentRecord {
        self.store
            .get_subagent(self.root, id)
            .await
            .unwrap()
            .expect("fixture child exists")
    }

    async fn system_messages(&self) -> Vec<String> {
        self.store
            .load_entries(self.root)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry {
                HistoryEntry::Message(message) if message.role == Role::System => {
                    Some(message.content)
                }
                _ => None,
            })
            .collect()
    }

    async fn wait_for(&mut self, mut done: impl FnMut(&AgentEvent) -> bool) {
        let events = &mut self.events;
        let seen = &mut self.seen;
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = events.recv().await.expect("event channel stays open");
                let matched = done(&event);
                seen.push(event);
                if matched {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected event did not arrive; saw {:#?}", seen));
    }

    async fn wait_for_turn_complete(&mut self) {
        self.wait_for(|event| matches!(event, AgentEvent::PromptTurnComplete { .. }))
            .await;
    }

    fn count(&self, matches: impl Fn(&AgentEvent) -> bool) -> usize {
        self.seen.iter().filter(|event| matches(event)).count()
    }

    async fn shutdown(self) {
        self.runner.shutdown().await.unwrap();
        self.loop_task.await.unwrap().unwrap();
    }
}

fn spawn_notice_prefix(id: &SubagentId) -> String {
    format!("Spawned subagent {} (#", id.as_str())
}

fn persistence_report_prefix(id: &SubagentId) -> String {
    format!(
        "Spawned subagent {} could not persist its terminal result",
        id.as_str()
    )
}

fn request_has_system(request: &[Message], prefix: &str) -> bool {
    request
        .iter()
        .any(|message| message.role == Role::System && message.content.starts_with(prefix))
}

fn is_wait_started(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::ChildrenWaitStarted)
}

async fn block_notice_delivery(database_path: &std::path::Path) {
    use sqlx::Connection as _;

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(database_path)
        .create_if_missing(false);
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    // Only the notice transaction updates `notified_at`, so every other root
    // history write keeps succeeding.
    sqlx::query(
        "CREATE TRIGGER block_notice_delivery BEFORE UPDATE OF notified_at ON subagents
         BEGIN SELECT RAISE(ABORT, 'notice delivery blocked'); END",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    connection.close().await.unwrap();
}

#[tokio::test]
async fn continuation_without_request_budget_stops_and_leaves_the_owned_notice_pending() {
    let runtime = ChildWaitRuntime::new();
    let budget = PromptTurnBudget {
        max_model_requests: NonZeroUsize::new(1).unwrap(),
        ..PromptTurnBudget::default()
    };
    let mut harness = Harness::start(
        "wait-budget-root",
        &["root answer"],
        budget,
        runtime.clone(),
    )
    .await;
    let operation = harness
        .prompt_and_hold_first_response("start a child")
        .await;
    let child = harness
        .register_child(
            1,
            SubagentMode::Spawn,
            Some(operation),
            &runtime.runtime_key,
        )
        .await;
    harness
        .finish_child(&child, SubagentTerminalStatus::Completed)
        .await;
    harness.release_first_response();

    harness
        .wait_for(|event| matches!(event, AgentEvent::BudgetExhausted { .. }))
        .await;

    assert!(matches!(
        harness.seen.last(),
        Some(AgentEvent::BudgetExhausted {
            kind: BudgetKind::ModelRequests,
            ..
        })
    ));
    assert_eq!(harness.provider.requests().len(), 1);
    assert_eq!(
        harness.record(&child).await.notice,
        NoticeState::Pending {
            kind: CompletionNoticeKind::Spawn,
            notice_id: NoticeId::for_subagent(&child),
        }
    );
    assert!(
        !harness
            .system_messages()
            .await
            .iter()
            .any(|message| message.starts_with(&spawn_notice_prefix(&child)))
    );
    assert_eq!(
        runtime
            .cleanup
            .closes
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the budget stop closes the operation's children"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn blocked_notice_delivery_exits_the_wait_after_bounded_attempts_and_reports_once() {
    let runtime = ChildWaitRuntime::new();
    let mut harness = Harness::start(
        "wait-blocked-notice-root",
        &["root answer", "root continued"],
        PromptTurnBudget::default(),
        runtime.clone(),
    )
    .await;
    block_notice_delivery(&harness.database_path).await;
    let operation = harness
        .prompt_and_hold_first_response("start a child")
        .await;
    let child = harness
        .register_child(
            1,
            SubagentMode::Spawn,
            Some(operation),
            &runtime.runtime_key,
        )
        .await;
    harness
        .finish_child(&child, SubagentTerminalStatus::Completed)
        .await;
    harness.release_first_response();

    harness.wait_for_turn_complete().await;

    let report = format!(
        "The completion notice for spawned subagent {} could not be added to conversation history after {} attempts.",
        child.as_str(),
        super::MAX_COMPLETION_NOTICE_ATTEMPTS
    );
    let system = harness.system_messages().await;
    assert_eq!(
        system
            .iter()
            .filter(|message| message.starts_with(&report))
            .count(),
        1,
        "{system:#?}"
    );
    assert!(
        !system
            .iter()
            .any(|message| message.starts_with(&spawn_notice_prefix(&child)))
    );
    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(request_has_system(&requests[1], &report));
    assert!(
        requests[1]
            .iter()
            .any(|message| { message.role == Role::Assistant && message.content == "root answer" })
    );
    assert_eq!(
        harness.record(&child).await.notice,
        NoticeState::Pending {
            kind: CompletionNoticeKind::Spawn,
            notice_id: NoticeId::for_subagent(&child),
        }
    );
    assert_eq!(harness.count(is_wait_started), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn detached_and_prior_runtime_notices_are_delivered_without_deferring_the_turn() {
    let runtime = ChildWaitRuntime::new();
    let mut harness = Harness::start(
        "wait-unowned-notices-root",
        &["root answer"],
        PromptTurnBudget::default(),
        runtime.clone(),
    )
    .await;
    let operation = harness.prompt_and_hold_first_response("start work").await;
    let detached = harness
        .register_child(
            1,
            SubagentMode::Detached,
            None,
            &RuntimeKey::generate().unwrap(),
        )
        .await;
    // Same process-local operation number, different runtime: the alias that
    // `RuntimeKey` exists to separate.
    let prior_runtime = harness
        .register_child(
            2,
            SubagentMode::Spawn,
            Some(operation),
            &RuntimeKey::generate().unwrap(),
        )
        .await;
    harness
        .finish_child(&detached, SubagentTerminalStatus::Completed)
        .await;
    harness
        .finish_child(&prior_runtime, SubagentTerminalStatus::Completed)
        .await;
    harness.release_first_response();

    harness.wait_for_turn_complete().await;

    assert_eq!(harness.provider.requests().len(), 1);
    assert_eq!(harness.count(is_wait_started), 0);
    for id in [&detached, &prior_runtime] {
        assert!(
            matches!(
                harness.record(id).await.notice,
                NoticeState::Delivered { ref notice_id, .. }
                    if *notice_id == NoticeId::for_subagent(id)
            ),
            "{id:?} was not delivered"
        );
    }
    let system = harness.system_messages().await;
    let detached_prefix = format!("Detached subagent {}", detached.as_str());
    for prefix in [detached_prefix, spawn_notice_prefix(&prior_runtime)] {
        assert_eq!(
            system
                .iter()
                .filter(|message| message.starts_with(&prefix))
                .count(),
            1,
            "{prefix}: {system:#?}"
        );
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn child_entering_persistence_failure_wakes_the_waiting_root() {
    let runtime = ChildWaitRuntime::new();
    let mut harness = Harness::start(
        "wait-persistence-failure-root",
        &["root answer", "root continued"],
        PromptTurnBudget::default(),
        runtime.clone(),
    )
    .await;
    let operation = harness
        .prompt_and_hold_first_response("start a child")
        .await;
    let child = harness
        .register_child(
            1,
            SubagentMode::Spawn,
            Some(operation),
            &runtime.runtime_key,
        )
        .await;
    runtime.set_live(vec![child.clone()], Vec::new());
    harness.release_first_response();
    harness.wait_for(is_wait_started).await;

    harness
        .store
        .mark_subagent_finalization_failed(harness.root, &child)
        .await
        .unwrap();
    // The checkpoint never succeeds: the failure stays retained for the rest
    // of the test, so only the transition itself can release the root.
    runtime.set_live(
        Vec::new(),
        vec![(child.clone(), "checkpoint writes blocked".to_string())],
    );
    harness.wait_for_turn_complete().await;

    let report = persistence_report_prefix(&child);
    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(request_has_system(&requests[1], &report));
    assert!(
        requests[1]
            .iter()
            .any(|message| message.content.contains("checkpoint writes blocked"))
    );
    let record = harness.record(&child).await;
    assert_eq!(record.status, SubagentRecordStatus::FinalizationFailed);
    assert_eq!(
        record.notice,
        NoticeState::Pending {
            kind: CompletionNoticeKind::Spawn,
            notice_id: NoticeId::for_subagent(&child),
        }
    );
    assert_eq!(runtime.retained_failures(), vec![child]);
    harness.shutdown().await;
}

#[tokio::test]
async fn retained_persistence_failure_is_reported_once_across_successive_final_answers() {
    let runtime = ChildWaitRuntime::new();
    let mut harness = Harness::start(
        "wait-retained-failure-root",
        &["first answer", "second answer"],
        PromptTurnBudget::default(),
        runtime.clone(),
    )
    .await;
    let operation = harness
        .prompt_and_hold_first_response("start a child")
        .await;
    let child = harness
        .register_child(
            1,
            SubagentMode::Spawn,
            Some(operation),
            &runtime.runtime_key,
        )
        .await;
    harness
        .store
        .mark_subagent_finalization_failed(harness.root, &child)
        .await
        .unwrap();
    runtime.set_live(
        Vec::new(),
        vec![(child.clone(), "checkpoint writes blocked".to_string())],
    );
    harness.release_first_response();

    harness.wait_for_turn_complete().await;

    assert!(matches!(
        harness.seen.last(),
        Some(AgentEvent::PromptTurnComplete { response }) if response == "second answer"
    ));
    assert_eq!(harness.provider.requests().len(), 2);
    assert_eq!(harness.count(is_wait_started), 1);
    let report = persistence_report_prefix(&child);
    assert_eq!(
        harness
            .system_messages()
            .await
            .iter()
            .filter(|message| message.starts_with(&report))
            .count(),
        1
    );
    assert_eq!(runtime.retained_failures(), vec![child]);
    harness.shutdown().await;
}

#[tokio::test]
async fn recovered_persistence_failure_is_delivered_at_a_later_prompt_boundary() {
    let runtime = ChildWaitRuntime::new();
    let mut harness = Harness::start(
        "wait-recovered-failure-root",
        &["first answer", "second answer", "next prompt answer"],
        PromptTurnBudget::default(),
        runtime.clone(),
    )
    .await;
    let operation = harness
        .prompt_and_hold_first_response("start a child")
        .await;
    let child = harness
        .register_child(
            1,
            SubagentMode::Spawn,
            Some(operation),
            &runtime.runtime_key,
        )
        .await;
    harness
        .store
        .mark_subagent_finalization_failed(harness.root, &child)
        .await
        .unwrap();
    runtime.set_live(
        Vec::new(),
        vec![(child.clone(), "checkpoint writes blocked".to_string())],
    );
    harness.release_first_response();
    harness.wait_for_turn_complete().await;
    assert_eq!(
        harness.record(&child).await.notice,
        NoticeState::Pending {
            kind: CompletionNoticeKind::Spawn,
            notice_id: NoticeId::for_subagent(&child),
        },
        "reporting the failure must not consume the notice"
    );

    harness
        .finish_child(&child, SubagentTerminalStatus::Failed)
        .await;
    runtime.set_live(Vec::new(), Vec::new());
    harness
        .runner
        .prompt("next request".to_string())
        .await
        .unwrap();
    harness.wait_for_turn_complete().await;

    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 3);
    let notice = spawn_notice_prefix(&child);
    assert!(!request_has_system(&requests[1], &notice));
    assert!(request_has_system(&requests[2], &notice));
    assert!(requests[2].iter().any(|message| {
        message.role == Role::System
            && message.content.starts_with(&notice)
            && message.content.contains("finished with status failed")
    }));
    assert!(matches!(
        harness.record(&child).await.notice,
        NoticeState::Delivered {
            kind: CompletionNoticeKind::Spawn,
            ..
        }
    ));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_finishing_between_subscription_and_guard_check_is_not_lost() {
    let runtime = ChildWaitRuntime::new();
    let mut harness = Harness::start(
        "wait-subscription-window-root",
        &["root answer", "root continued"],
        PromptTurnBudget::default(),
        runtime.clone(),
    )
    .await;
    let operation = harness
        .prompt_and_hold_first_response("start a child")
        .await;
    let child = harness
        .register_child(
            1,
            SubagentMode::Spawn,
            Some(operation),
            &runtime.runtime_key,
        )
        .await;
    runtime.set_live(vec![child.clone()], Vec::new());
    let store = Arc::clone(&harness.store);
    let root = harness.root;
    let finished = child.clone();
    // Runs after the subscription and its snapshot are captured, so the
    // snapshot the guard evaluates still lists the child as live.
    *runtime.on_first_subscribe.lock().unwrap() = Some(Box::new(move |runtime| {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let ended_at = SystemTime::now();
                store
                    .finish_subagent(
                        root,
                        &finished,
                        SubagentTerminalUpdate {
                            status: SubagentTerminalStatus::Completed,
                            outcome: serde_json::json!({
                                "status": "completed",
                                "summary": "fixture report",
                                "changed_files": { "tracked": [], "shared": [] }
                            }),
                            input_tokens: Some(1),
                            output_tokens: Some(1),
                            ended_at,
                            retired_at: ended_at,
                        },
                    )
                    .await
                    .unwrap();
            });
        });
        runtime.set_live(Vec::new(), Vec::new());
    }));
    harness.release_first_response();

    harness.wait_for_turn_complete().await;

    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(request_has_system(
        &requests[1],
        &spawn_notice_prefix(&child)
    ));
    assert!(matches!(
        harness.record(&child).await.notice,
        NoticeState::Delivered {
            kind: CompletionNoticeKind::Spawn,
            ..
        }
    ));
    harness.shutdown().await;
}
