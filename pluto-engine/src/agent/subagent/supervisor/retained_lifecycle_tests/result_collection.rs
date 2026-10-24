//! Omitted-ID `subagent_result` collection through the registered tool, the
//! real supervisor, and a file-backed SQLite history.

use super::*;
use crate::{
    history::{SubagentMode, SubagentTerminalUpdate},
    identity::RuntimeKey,
    tools::{
        ToolError,
        subagent::{DelegationCapability, MAX_OUTCOME_BYTES, register_tools},
    },
};
use sqlx::SqlitePool;

type RowSnapshot = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

/// Bound for one page of finished outcomes: `MAX_RESULT_IDS` outcomes plus
/// their IDs, array framing, the object keys, and the cursor.
const PAGE_RESPONSE_BOUND: usize =
    MAX_RESULT_IDS * (MAX_OUTCOME_BYTES + 128) + MAX_RESULT_CURSOR_BYTES + 256;

struct Fixture {
    harness: Harness,
    registry: Arc<ToolRegistry>,
    context: Arc<ExecutionContext>,
    root: String,
    calls: usize,
}

impl Fixture {
    async fn new(root: &str, mode: ProviderMode) -> Self {
        let harness = harness(root, mode, ToolRegistry::new(), None).await;
        let mut registry = ToolRegistry::new();
        register_tools(
            &mut registry,
            harness.supervisor.host(),
            DelegationCapability::full(),
        );
        let context = ExecutionContext::with_test_policy(harness._workspace.path().to_path_buf());
        Self {
            harness,
            registry: Arc::new(registry),
            context: Arc::new(context),
            root: root.to_string(),
            calls: 0,
        }
    }

    fn operation(&self) -> OperationId {
        self.harness.operation
    }

    fn runtime_key(&self) -> RuntimeKey {
        self.harness.supervisor.inner.runtime_key.clone()
    }

    fn host(&self) -> Arc<dyn SubagentHost> {
        self.harness.supervisor.host()
    }

    async fn controls(&self) -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(self.harness._workspace.path().join("history.sqlite"))
                    .create_if_missing(false),
            )
            .await
            .expect("SQLite control connection opens")
    }

    /// A persisted assistant `delegate` call, the occurrence a child needs.
    async fn delegate_occurrence(&mut self) -> ToolCallOccurrence {
        self.calls += 1;
        let call_id = ToolCallId::from(format!("delegate-{}", self.calls));
        let message_id = self
            .harness
            .history
            .append_message_identified(
                &self.root,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id.clone(),
                        name: "delegate".to_string(),
                        args: "{}".to_string().into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("delegate call persists");
        ToolCallOccurrence {
            parent_session_id: self.root.clone(),
            issuing_message_id: message_id,
            call_id,
        }
    }

    /// Starts a child through the supervisor, retrying while retired children
    /// still hold a live slot.
    async fn spawn(&mut self, mode: DelegateMode) -> SubagentId {
        let occurrence = self.delegate_occurrence().await;
        for _ in 0..500 {
            match self
                .host()
                .spawn(spawn_request(occurrence.clone(), self.operation(), mode))
                .await
            {
                Ok(accepted) => return accepted.id,
                Err(SubagentError::ConcurrencyLimit { .. }) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("child spawn failed: {error:?}"),
            }
        }
        panic!("child slots never became available");
    }

    /// Spawns a child and waits until its terminal row is durable.
    async fn spawn_finished(&mut self, mode: DelegateMode) -> SubagentId {
        let id = self.spawn(mode).await;
        let set = self
            .host()
            .collect(ResultRequest {
                occurrence: self.harness.occurrence.clone(),
                operation_id: Some(self.operation()),
                scope: ResultScope::Ids {
                    ids: vec![id.clone()],
                },
                mode: ResultMode::All,
                timeout_secs: Some(30),
            })
            .await
            .expect("explicit collection succeeds");
        assert_eq!(set.finished.len(), 1, "child {id} finished");
        id
    }

    /// Registers a row directly, bypassing the supervisor, so a test can place
    /// it in any operation, runtime, or mode.
    async fn insert_row(
        &mut self,
        operation: Option<String>,
        runtime_key: RuntimeKey,
        mode: SubagentMode,
    ) -> SubagentId {
        let occurrence = self.delegate_occurrence().await;
        let id = SubagentId::generate().expect("subagent id generates");
        self.harness
            .history
            .register_subagent(SubagentRegistration {
                id: id.clone(),
                child_session_id: format!("subagent-{id}"),
                occurrence,
                operation_id: operation,
                runtime_key,
                agent: "worker".to_string(),
                model: "model".to_string(),
                mode,
                prompt: "direct row".to_string(),
                title: "direct row".to_string(),
                started_at: SystemTime::now(),
            })
            .await
            .expect("direct row registers");
        id
    }

    async fn finish_row(&self, id: &SubagentId, outcome: &SubagentOutcome) {
        let later = SystemTime::now() + Duration::from_secs(1);
        self.harness
            .history
            .finish_subagent(
                &self.root,
                id,
                SubagentTerminalUpdate {
                    status: TerminalStatus::Completed,
                    outcome: serde_json::to_value(outcome).expect("outcome encodes"),
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    ended_at: later,
                    retired_at: later,
                },
            )
            .await
            .expect("direct row finishes");
    }

    async fn finished_row(
        &mut self,
        operation: Option<String>,
        runtime_key: RuntimeKey,
        mode: SubagentMode,
        summary: &str,
    ) -> SubagentId {
        let id = self.insert_row(operation, runtime_key, mode).await;
        self.finish_row(&id, &outcome(summary)).await;
        id
    }

    fn result_occurrence(&self, label: &str) -> ToolCallOccurrence {
        ToolCallOccurrence {
            parent_session_id: self.root.clone(),
            issuing_message_id: self.harness.occurrence.issuing_message_id,
            call_id: ToolCallId::from(format!("result-{label}")),
        }
    }

    fn start_result(
        &self,
        label: &str,
        operation: Option<OperationId>,
        args: serde_json::Value,
    ) -> tokio::task::JoinHandle<Result<serde_json::Value, ToolError>> {
        let registry = Arc::clone(&self.registry);
        let context = Arc::clone(&self.context);
        let occurrence = self.result_occurrence(label);
        let call = ToolCall {
            id: ToolCallId::from("result-call"),
            name: "subagent_result".to_string(),
            args: args.to_string().into(),
        };
        tokio::spawn(async move {
            let output = registry
                .execute_call_at(
                    &call,
                    occurrence,
                    operation,
                    &context,
                    ExecutionGrant::sandboxed(),
                )
                .await?;
            Ok(serde_json::from_str(&output.content).expect("tool output is JSON"))
        })
    }

    async fn result_in(
        &self,
        operation: Option<OperationId>,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        tokio::time::timeout(
            Duration::from_secs(20),
            self.start_result("inline", operation, args),
        )
        .await
        .expect("an inline result call must not wait indefinitely")
        .expect("result task completes")
    }

    async fn result(&self, args: serde_json::Value) -> serde_json::Value {
        self.result_in(Some(self.operation()), args)
            .await
            .expect("result call succeeds")
    }
}

fn outcome(summary: &str) -> SubagentOutcome {
    SubagentOutcome {
        status: TerminalStatus::Completed,
        summary: summary.to_string(),
        changed_files: ChangedFiles::default(),
        verification: Vec::new(),
        unresolved: Vec::new(),
        truncation: Default::default(),
    }
}

/// An outcome that stays under the stored-size cap but fills every field.
fn heavy_outcome(label: usize) -> SubagentOutcome {
    SubagentOutcome {
        status: TerminalStatus::Completed,
        summary: format!("{label}:{}", "s".repeat(1_900)),
        changed_files: ChangedFiles {
            tracked: (0..40)
                .map(|index| format!("src/{label}/{index}/{}", "p".repeat(80)))
                .collect(),
            shared: Vec::new(),
            untracked_writes_possible: false,
            truncated: false,
        },
        verification: vec!["v".repeat(480); 8],
        unresolved: vec!["u".repeat(480); 8],
        truncation: Default::default(),
    }
}

fn ids_in(bucket: &serde_json::Value) -> Vec<String> {
    bucket
        .as_array()
        .expect("bucket is an array")
        .iter()
        .map(|entry| match entry {
            serde_json::Value::String(id) => id.clone(),
            other => other[0]
                .as_str()
                .expect("entry starts with an id")
                .to_string(),
        })
        .collect()
}

fn error_code(error: ToolError) -> String {
    match error {
        ToolError::Execution { message } => message
            .split(':')
            .next()
            .map(str::to_string)
            .unwrap_or_default(),
        other => panic!("unexpected tool error {other:?}"),
    }
}

async fn snapshot(controls: &SqlitePool) -> Vec<RowSnapshot> {
    sqlx::query_as(
        "SELECT id, status, outcome, notice_id, notified_at, ended_at, retired_at, runtime_key
           FROM subagents ORDER BY ordinal",
    )
    .fetch_all(controls)
    .await
    .expect("rows snapshot")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn more_than_one_page_of_children_is_collected_exactly_once_per_traversal() {
    let mut fixture = Fixture::new("collect-many-root", ProviderMode::Complete).await;
    let mut expected = Vec::new();
    for index in 0..(MAX_RESULT_IDS + 4) {
        let mode = if index < 6 {
            DelegateMode::Await
        } else {
            DelegateMode::Spawn
        };
        expected.push(fixture.spawn_finished(mode).await);
    }
    let controls = fixture.controls().await;
    for (index, id) in expected.iter().enumerate() {
        let heavy = serde_json::to_string(&heavy_outcome(index)).expect("outcome encodes");
        assert!(heavy.len() <= MAX_OUTCOME_BYTES, "{} bytes", heavy.len());
        sqlx::query("UPDATE subagents SET outcome = ? WHERE id = ?")
            .bind(heavy)
            .bind(id.as_str())
            .execute(&controls)
            .await
            .expect("heavy outcome stores");
    }
    let expected = expected
        .iter()
        .map(|id| id.as_str().to_string())
        .collect::<Vec<_>>();

    let mut largest_response = 0;
    // 12 divides the 36 children, so the last page must not advertise a cursor.
    for (limit, page_count) in [(None, 2), (Some(5), 8), (Some(12), 3)] {
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let mut args = serde_json::json!({"mode": "ready"});
            if let Some(limit) = limit {
                args["limit"] = limit.into();
            }
            if let Some(cursor) = &cursor {
                args["cursor"] = cursor.clone().into();
            }
            let page = fixture.result(args).await;
            largest_response = largest_response.max(page.to_string().len());
            assert!(page.to_string().len() <= PAGE_RESPONSE_BOUND);
            assert_eq!(page["pending"], serde_json::json!([]));
            assert_eq!(page["failed"], serde_json::json!([]));
            assert_eq!(page["failed_rows"], serde_json::json!([]));
            seen.extend(ids_in(&page["finished"]));
            pages += 1;
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        assert_eq!(pages, page_count, "limit {limit:?}");
        assert_eq!(seen, expected, "limit {limit:?} repeats or skips a child");
    }
    assert!(
        largest_response > 8 * MAX_OUTCOME_BYTES,
        "the fixture must exercise large pages, saw {largest_response} bytes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_never_waits_and_all_waits_only_for_its_selected_page() {
    let mut fixture = Fixture::new("page-wait-root", ProviderMode::Wait).await;
    let key = fixture.runtime_key();
    let operation = fixture.operation().to_string();
    let first = fixture
        .finished_row(
            Some(operation.clone()),
            key.clone(),
            SubagentMode::Spawn,
            "first",
        )
        .await;
    let pending_a = fixture.spawn(DelegateMode::Spawn).await;
    let pending_b = fixture.spawn(DelegateMode::Spawn).await;
    let fourth = fixture
        .finished_row(Some(operation), key, SubagentMode::Spawn, "fourth")
        .await;

    let ready = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.result(serde_json::json!({"mode": "ready", "limit": 2, "timeout_secs": 30})),
    )
    .await
    .expect("ready must not wait for the pending child");
    assert_eq!(ids_in(&ready["finished"]), vec![first.as_str()]);
    assert_eq!(ids_in(&ready["pending"]), vec![pending_a.as_str()]);
    assert_eq!(ready["timed_out"], false);
    let cursor = ready["next_cursor"]
        .as_str()
        .expect("a second page exists")
        .to_string();

    let mut all = fixture.start_result(
        "all",
        Some(fixture.operation()),
        serde_json::json!({"mode": "all", "limit": 2, "timeout_secs": 60}),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut all)
            .await
            .is_err(),
        "all must wait while its selected child is pending"
    );

    let later = fixture.spawn(DelegateMode::Spawn).await;
    fixture
        .host()
        .cancel(std::slice::from_ref(&pending_a))
        .await
        .expect("cancel is accepted");
    let all = tokio::time::timeout(Duration::from_secs(10), all)
        .await
        .expect("all completes once its page settles")
        .expect("result task completes")
        .expect("all succeeds");
    assert_eq!(
        ids_in(&all["finished"]),
        vec![first.as_str(), pending_a.as_str()]
    );
    assert_eq!(all["pending"], serde_json::json!([]));
    assert_eq!(all["timed_out"], false);
    assert_eq!(all["next_cursor"], cursor.as_str());

    let second = fixture
        .result(serde_json::json!({"mode": "ready", "limit": 2, "cursor": cursor}))
        .await;
    assert_eq!(ids_in(&second["pending"]), vec![pending_b.as_str()]);
    assert_eq!(ids_in(&second["finished"]), vec![fourth.as_str()]);
    assert!(
        second["next_cursor"].is_null(),
        "the chain must exclude the child created after the cursor was captured"
    );

    let fresh = fixture.result(serde_json::json!({"mode": "ready"})).await;
    let listed = ids_in(&fresh["finished"])
        .into_iter()
        .chain(ids_in(&fresh["pending"]))
        .collect::<HashSet<_>>();
    assert!(
        listed.contains(later.as_str()),
        "a fresh listing includes it"
    );
    assert_eq!(listed.len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_returns_once_one_selected_outcome_exists_and_forwards_zero_timeouts() {
    let mut fixture = Fixture::new("page-any-root", ProviderMode::Wait).await;
    let pending_a = fixture.spawn(DelegateMode::Spawn).await;
    let pending_b = fixture.spawn(DelegateMode::Spawn).await;

    for mode in ["any", "all"] {
        let timed_out = fixture
            .result(serde_json::json!({"mode": mode, "limit": 1, "timeout_secs": 0}))
            .await;
        assert_eq!(timed_out["timed_out"], true, "{mode}");
        assert_eq!(ids_in(&timed_out["pending"]), vec![pending_a.as_str()]);
    }

    let mut any = fixture.start_result(
        "any",
        Some(fixture.operation()),
        serde_json::json!({"mode": "any", "timeout_secs": 60}),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut any)
            .await
            .is_err(),
        "any must wait while every selected child is pending"
    );
    fixture
        .host()
        .cancel(std::slice::from_ref(&pending_b))
        .await
        .expect("cancel is accepted");
    let any = tokio::time::timeout(Duration::from_secs(10), any)
        .await
        .expect("any completes once one outcome exists")
        .expect("result task completes")
        .expect("any succeeds");
    assert_eq!(ids_in(&any["finished"]), vec![pending_b.as_str()]);
    assert_eq!(ids_in(&any["pending"]), vec![pending_a.as_str()]);
    assert_eq!(any["timed_out"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_exclude_other_scopes_while_explicit_ids_still_reach_every_valid_row() {
    let mut fixture = Fixture::new("page-scope-root", ProviderMode::Wait).await;
    let key = fixture.runtime_key();
    let operation = fixture.operation().to_string();
    let other_operation = OperationId::generate()
        .expect("operation id generates")
        .to_string();
    // Out-of-scope rows come first: a later in-scope row would raise the
    // captured high-water mark above them and hide a missing predicate.
    let detached = fixture
        .finished_row(None, key.clone(), SubagentMode::Detached, "detached")
        .await;
    let other = fixture
        .finished_row(
            Some(other_operation),
            key.clone(),
            SubagentMode::Spawn,
            "other-op",
        )
        .await;
    let prior_runtime = fixture
        .finished_row(
            Some(operation.clone()),
            RuntimeKey::generate().expect("runtime key generates"),
            SubagentMode::Spawn,
            "prior-runtime",
        )
        .await;
    let legacy = fixture
        .finished_row(
            Some(operation.clone()),
            key.clone(),
            SubagentMode::Spawn,
            "legacy",
        )
        .await;
    sqlx::query("UPDATE subagents SET runtime_key = NULL WHERE id = ?")
        .bind(legacy.as_str())
        .execute(&fixture.controls().await)
        .await
        .expect("legacy row loses its key");
    let live = fixture.spawn(DelegateMode::Spawn).await;
    let current = fixture
        .finished_row(Some(operation), key, SubagentMode::Spawn, "current")
        .await;

    let page = fixture.result(serde_json::json!({"mode": "ready"})).await;
    assert_eq!(ids_in(&page["finished"]), vec![current.as_str()]);
    assert_eq!(ids_in(&page["pending"]), vec![live.as_str()]);
    assert!(page["next_cursor"].is_null());

    let explicit_ids = [&detached, &other, &prior_runtime, &legacy, &current, &live];
    let explicit = fixture
        .result(serde_json::json!({
            "mode": "ready",
            "ids": explicit_ids.iter().map(|id| id.as_str()).collect::<Vec<_>>()
        }))
        .await;
    let mut keys = explicit
        .as_object()
        .expect("explicit response is an object")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    assert_eq!(keys, vec!["failed", "finished", "pending", "timed_out"]);
    assert_eq!(
        ids_in(&explicit["finished"]),
        vec![
            detached.as_str(),
            other.as_str(),
            prior_runtime.as_str(),
            legacy.as_str(),
            current.as_str()
        ]
    );
    assert_eq!(ids_in(&explicit["pending"]), vec![live.as_str()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_omitted_id_calls_fail_whole_and_never_reach_storage() {
    let fixture = Fixture::new("page-invalid-root", ProviderMode::Wait).await;
    let key = fixture.runtime_key();
    let closed = fixture.operation();
    let live = OperationId::generate().expect("operation id generates");
    let (wake_tx, _wake_rx) = mpsc::channel(8);
    let (event_tx, _events) = mpsc::channel(8);
    fixture
        .harness
        .supervisor
        .open_operation(live, None, wake_tx, event_tx)
        .expect("a second operation opens");
    fixture.harness.supervisor.close_and_cancel(closed).await;

    // With the table hidden, any storage access surfaces as `Persistence`, so
    // a typed validation error proves the call stopped before the query.
    sqlx::query("ALTER TABLE subagents RENAME TO subagents_hidden")
        .execute(&fixture.controls().await)
        .await
        .expect("table renames");

    for mode in ["ready", "any", "all"] {
        let error = fixture
            .result_in(Some(closed), serde_json::json!({"mode": mode}))
            .await
            .expect_err("a closed operation rejects omitted-ID collection");
        assert_eq!(error_code(error), "OperationClosed", "{mode}");
    }
    let missing = fixture
        .result_in(None, serde_json::json!({"mode": "ready"}))
        .await
        .expect_err("a missing operation rejects omitted-ID collection");
    assert_eq!(error_code(missing), "MissingOperation");

    let other_key = RuntimeKey::generate().expect("runtime key generates");
    let other_operation = OperationId::generate().expect("operation id generates");
    let foreign_scopes = [
        result_scope_fingerprint(&fixture.root, closed, &key),
        result_scope_fingerprint(&fixture.root, other_operation, &key),
        result_scope_fingerprint(&fixture.root, live, &other_key),
        result_scope_fingerprint("other-root", live, &key),
    ];
    for scope in foreign_scopes {
        let error = fixture
            .result_in(
                Some(live),
                serde_json::json!({"mode": "ready", "cursor": make_result_cursor(&scope, 1, 2)}),
            )
            .await
            .expect_err("a foreign cursor rejects the whole call");
        assert_eq!(error_code(error), "InvalidResultCursor");
    }

    let own_scope = result_scope_fingerprint(&fixture.root, live, &key);
    let control = fixture
        .result_in(
            Some(live),
            serde_json::json!({"mode": "ready", "cursor": make_result_cursor(&own_scope, 1, 2)}),
        )
        .await
        .expect_err("the hidden table makes a valid page query fail");
    assert_eq!(error_code(control), "Persistence");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaying_a_cursor_or_an_explicit_id_changes_no_durable_row() {
    let mut fixture = Fixture::new("page-replay-root", ProviderMode::Complete).await;
    let key = fixture.runtime_key();
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(fixture.spawn_finished(DelegateMode::Spawn).await);
    }
    let detached = fixture
        .finished_row(None, key, SubagentMode::Detached, "detached")
        .await;
    let controls = fixture.controls().await;
    let before = snapshot(&controls).await;
    assert!(
        before.iter().any(|row| row.3.is_some() && row.4.is_none()),
        "the detached row has an undelivered completion notice"
    );

    let first = fixture
        .result(serde_json::json!({"mode": "ready", "limit": 2}))
        .await;
    let cursor = first["next_cursor"]
        .as_str()
        .expect("a second page exists")
        .to_string();
    let second = fixture
        .result(serde_json::json!({"mode": "ready", "limit": 2, "cursor": cursor}))
        .await;
    let replayed = fixture
        .result(serde_json::json!({"mode": "ready", "limit": 2, "cursor": cursor}))
        .await;
    assert_eq!(second, replayed);
    assert_eq!(ids_in(&second["finished"]), vec![ids[2].as_str()]);

    let explicit = serde_json::json!({
        "mode": "ready",
        "ids": [ids[0].as_str(), detached.as_str()]
    });
    let once = fixture.result(explicit.clone()).await;
    let twice = fixture.result(explicit).await;
    assert_eq!(once, twice);
    assert_eq!(ids_in(&once["finished"]).len(), 2);
    assert_eq!(snapshot(&controls).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_rows_consume_slots_and_never_skip_or_repeat_valid_siblings() {
    let mut fixture = Fixture::new("page-corrupt-root", ProviderMode::Wait).await;
    let key = fixture.runtime_key();
    let operation = fixture.operation().to_string();
    let mut rows = Vec::new();
    for label in [
        "valid-1",
        "bad-payload",
        "bad-id",
        "zero",
        "negative",
        "huge",
        "valid-2",
    ] {
        rows.push(
            fixture
                .finished_row(
                    Some(operation.clone()),
                    key.clone(),
                    SubagentMode::Spawn,
                    label,
                )
                .await,
        );
    }
    let [valid_1, bad_payload, bad_id, zero, negative, huge, valid_2] = &rows[..] else {
        panic!("seven rows are registered");
    };
    let controls = fixture.controls().await;
    sqlx::query("UPDATE subagents SET outcome = '{bad json' WHERE id = ?")
        .bind(bad_payload.as_str())
        .execute(&controls)
        .await
        .expect("payload corrupts");
    sqlx::query("UPDATE subagents SET id = 'invalid-id' WHERE id = ?")
        .bind(bad_id.as_str())
        .execute(&controls)
        .await
        .expect("id corrupts");
    for (id, ordinal) in [(zero, 0_i64), (negative, -5), (huge, 70_000)] {
        sqlx::query("UPDATE subagents SET ordinal = ? WHERE id = ?")
            .bind(ordinal)
            .bind(id.as_str())
            .execute(&controls)
            .await
            .expect("ordinal corrupts");
    }

    let mut cursor: Option<String> = None;
    let mut finished = Vec::new();
    let mut failed = Vec::new();
    let mut failed_rows = Vec::new();
    let mut positions = Vec::new();
    loop {
        let mut args = serde_json::json!({"mode": "ready", "limit": 3});
        if let Some(cursor) = &cursor {
            args["cursor"] = cursor.clone().into();
        }
        let page = fixture.result(args).await;
        finished.extend(ids_in(&page["finished"]));
        failed.extend(ids_in(&page["failed"]));
        for row in page["failed_rows"]
            .as_array()
            .expect("failed_rows is an array")
        {
            failed_rows.push(row["ordinal"].as_i64().expect("raw ordinal"));
        }
        match page["next_cursor"].as_str() {
            Some(next) => {
                let scope = result_scope_fingerprint(
                    &fixture.root,
                    fixture.operation(),
                    &fixture.runtime_key(),
                );
                positions.push(parse_result_cursor(&scope, next).expect("cursor parses"));
                cursor = Some(next.to_string());
            }
            None => break,
        }
    }

    assert_eq!(finished, vec![valid_1.as_str(), valid_2.as_str()]);
    assert_eq!(
        failed,
        vec![
            negative.as_str(),
            zero.as_str(),
            bad_payload.as_str(),
            huge.as_str()
        ]
    );
    assert_eq!(failed_rows, vec![3]);
    assert_eq!(positions, vec![(1, 70_000), (7, 70_000)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_page_query_is_one_whole_call_error() {
    let mut fixture = Fixture::new("page-query-failure-root", ProviderMode::Wait).await;
    let key = fixture.runtime_key();
    fixture
        .finished_row(
            Some(fixture.operation().to_string()),
            key,
            SubagentMode::Spawn,
            "x",
        )
        .await;
    sqlx::query("ALTER TABLE subagents RENAME TO subagents_hidden")
        .execute(&fixture.controls().await)
        .await
        .expect("table renames");

    for mode in ["ready", "any", "all"] {
        let error = fixture
            .result_in(
                Some(fixture.operation()),
                serde_json::json!({"mode": mode, "timeout_secs": 0}),
            )
            .await
            .expect_err("the page query fails before any ID is known");
        assert_eq!(error_code(error), "Persistence", "{mode}");
    }
}
