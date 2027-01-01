//! Approval decisions through the real actor, with a tool that asks for
//! whichever reason its arguments name.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::approval::{
    AnswerError, CheckedAnswers, PendingApproval, WaitingCall, execution_grant_for_call,
};
use super::turn::TurnState;
use super::{AgentRunner, Result};
use crate::access::{ExternalAccessMode, ReadScopeDisplay};
use crate::agent::child::ChildTerminalCause;
use crate::agent::{
    AgentEvent, AgentInput, AgentSpec, AgentState, ApprovalCall, ApprovalDecision,
    ChildActivitySink, OneRunActor, PromptTurnBudget, ToolFilter, ToolStatus,
};
use crate::context::SessionPromptSnapshot;
use crate::history::{History, HistoryError, Message, MessageId, SessionSelector};
use crate::identity::{OperationId, SubagentId};
use crate::providers::{
    LlmProvider, LlmProviderRegistry, LlmRequestOptions, StopReason, StreamEvent, TokenStream,
    ToolCall, ToolCallId,
};
use crate::registry::{Named, Registry};
use crate::store::WorkspaceKey;
use crate::tools::external::{PathAccess, external_requirement};
use crate::tools::subagent::ApprovalRouteOutcome;
use crate::tools::{
    ALL_APPROVAL_REASONS, ApprovalPolicy, ApprovalReason, CanonicalTarget, ExecutionContext,
    ExecutionGrant, ExecutionPolicy, ExecutionRequirement, ExternalFilesystemRequest, GrantKey,
    GrantResolution, GrantScope, HostApprovalReason, PathArgument, PermissionRule, Tool,
    ToolOutput, ToolRegistry,
};

const WAIT: Duration = Duration::from_secs(8);
const TARGET: &str = "same-target";
pub(super) const SESSION: &str = "approval-session";
pub(super) const DENIED: &str = "the user denied this call, so it was not run";
pub(super) const REJECTED: &str = "did not match what was offered";

const DECISIONS: [ApprovalDecision; 4] = [
    ApprovalDecision::AllowOnce,
    ApprovalDecision::AllowSession,
    ApprovalDecision::AllowWorkspace,
    ApprovalDecision::Deny,
];

const NEW_REASONS: [ApprovalReason; 3] = [
    ApprovalReason::McpToolCall,
    ApprovalReason::ExternalFileRead,
    ApprovalReason::ExternalFileWrite,
];

fn is_external(reason: ApprovalReason) -> bool {
    matches!(
        reason,
        ApprovalReason::ExternalFileRead | ApprovalReason::ExternalFileWrite
    )
}

/// Written out rather than read from the offer, which is what is under test.
fn is_offered(reason: ApprovalReason, decision: ApprovalDecision) -> bool {
    match decision {
        ApprovalDecision::AllowOnce | ApprovalDecision::Deny => true,
        ApprovalDecision::AllowSession | ApprovalDecision::AllowWorkspace => {
            !NEW_REASONS.contains(&reason)
        }
    }
}

type Requests = Arc<Mutex<Vec<Vec<Message>>>>;

#[derive(Debug)]
struct Script {
    turns: Mutex<VecDeque<Vec<ToolCall>>>,
    /// What the model was sent each time.
    requests: Requests,
}

impl Named for Script {
    fn name(&self) -> &'static str {
        "approval-script"
    }
}

#[async_trait::async_trait]
impl LlmProvider for Script {
    async fn stream(
        &self,
        history: &[Message],
        _tools: &[Value],
        _options: LlmRequestOptions,
    ) -> crate::providers::Result<TokenStream> {
        self.requests.lock().unwrap().push(history.to_vec());
        let (event, stop_reason) = match self.turns.lock().unwrap().pop_front() {
            Some(calls) => (StreamEvent::ToolCalls(calls), StopReason::ToolCalls),
            None => (
                StreamEvent::TextChunk("done".to_string()),
                StopReason::EndTurn,
            ),
        };
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(event),
            Ok(StreamEvent::Done {
                stop_reason,
                usage: None,
            }),
        ])))
    }
}

/// Records the label of every call that actually ran.
#[derive(Debug)]
struct ProbeTool(Arc<Mutex<Vec<String>>>);

#[derive(Deserialize)]
struct ProbeArgs {
    label: String,
    reason: Option<ApprovalReason>,
}

impl Named for ProbeTool {
    fn name(&self) -> &'static str {
        "probe"
    }
}

#[async_trait::async_trait]
impl Tool for ProbeTool {
    fn description(&self) -> &str {
        "records that it ran"
    }

    fn schema(&self) -> Value {
        json!({"type": "function", "function": {"name": "probe", "parameters": {}}})
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        let args: ProbeArgs = serde_json::from_str(raw_args)?;
        let access = match args.reason {
            None => return Ok(ExecutionRequirement::Sandboxed),
            Some(ApprovalReason::ExternalFileRead) => PathAccess::ReadFile,
            Some(ApprovalReason::ExternalFileWrite) => PathAccess::Overwrite,
            Some(reason) => {
                return Ok(ExecutionRequirement::HostApproval(
                    reason.try_into().unwrap(),
                ));
            }
        };
        external_requirement(ctx, || {
            let path = (PathArgument::Named("label"), "/".to_string());
            Ok((access, vec![path]))
        })
    }

    fn grant_key(&self, _raw_args: &str) -> GrantKey {
        GrantKey::Exact(TARGET.to_string())
    }

    async fn execute(
        &self,
        raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: ProbeArgs = serde_json::from_str(raw_args)?;
        self.0.lock().unwrap().push(args.label);
        Ok("ran".to_string().into())
    }
}

/// A call whose provider id is also its label.
fn probe(id: &str, reason: Option<ApprovalReason>) -> ToolCall {
    labelled_probe(id, id, reason)
}

fn labelled_probe(id: &str, label: &str, reason: Option<ApprovalReason>) -> ToolCall {
    ToolCall {
        id: ToolCallId::from(id),
        name: "probe".to_string(),
        args: json!({"label": label, "reason": reason}).to_string().into(),
    }
}

/// Every way an answer reaches the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    Batch,
    PerCall,
    Child,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Request {
    message_id: MessageId,
    pub(super) id: String,
    pub(super) calls: Vec<ApprovalCall>,
}

#[derive(Debug)]
pub(super) enum Step {
    Asked(Request),
    Finished,
}

pub(super) struct Session {
    pub(super) runner: Arc<AgentRunner>,
    events: mpsc::Receiver<AgentEvent>,
    ran: Arc<Mutex<Vec<String>>>,
    results: Vec<(String, ToolStatus, String)>,
    /// Every event so far, as text.
    pub(super) seen: String,
    pub(super) requests: Requests,
    pub(super) root: Option<JoinHandle<Result<()>>>,
    child: Option<OneRunActor>,
    child_end: Option<ChildTerminalCause>,
    pub(super) store: Arc<History>,
}

impl Session {
    /// Start an actor that can ask about external files, and its first prompt.
    async fn start(
        route: Route,
        dir: &Path,
        policy: ApprovalPolicy,
        rules: &[PermissionRule],
        turns: Vec<Vec<ToolCall>>,
    ) -> Self {
        let execution_policy = ExecutionPolicy::default();
        execution_policy.set_approval(policy);
        let context = ExecutionContext::with_policy(dir.to_path_buf(), execution_policy)
            .with_external_access(ExternalAccessMode::ScopedApprovalInteractive);
        Self::launch(route, dir, context, Registry::new(), rules, turns).await
    }

    /// `tools` are offered beside the probe.
    pub(super) async fn launch(
        route: Route,
        dir: &Path,
        context: ExecutionContext,
        tools: ToolRegistry,
        rules: &[PermissionRule],
        turns: Vec<Vec<ToolCall>>,
    ) -> Self {
        let prompt = Arc::default();
        Self::launch_with(route, dir, context, tools, rules, turns, prompt).await
    }

    pub(super) async fn launch_with(
        route: Route,
        dir: &Path,
        context: ExecutionContext,
        mut tools: ToolRegistry,
        rules: &[PermissionRule],
        turns: Vec<Vec<ToolCall>>,
        prompt: Arc<SessionPromptSnapshot>,
    ) -> Self {
        let store = Arc::new(History::connect(dir.join("pluto.db")).await.unwrap());
        store
            .register_session(SESSION, &WorkspaceKey::new(dir))
            .await
            .unwrap();
        let ran = Arc::new(Mutex::new(Vec::new()));
        tools.add(Arc::new(ProbeTool(Arc::clone(&ran))));
        let mut providers: LlmProviderRegistry = Registry::new();
        let requests = Requests::default();
        providers.add(Arc::new(Script {
            turns: Mutex::new(turns.into()),
            requests: Arc::clone(&requests),
        }));
        let (event_tx, events) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(64);
        let mut runner = AgentRunner::new(
            Arc::clone(&store),
            providers,
            tools,
            context,
            event_tx,
            input_tx,
            Arc::new(AgentSpec {
                name: "approval-test".to_string(),
                provider: "approval-script".to_string(),
                system_prompt: "test".to_string(),
                tools: ToolFilter::All,
                budget: PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        )
        .with_prompt_snapshot(prompt);
        for rule in rules {
            runner.grants.add_session(rule.clone());
        }

        if route != Route::Child {
            let runner = Arc::new(runner);
            let running = Arc::clone(&runner);
            let root = tokio::spawn(async move { running.run_loop(SESSION, input_rx).await });
            runner.prompt("go".to_string()).await.unwrap();
            return Self {
                runner,
                events,
                ran,
                results: Vec::new(),
                seen: String::new(),
                requests,
                root: Some(root),
                child: None,
                child_end: None,
                store,
            };
        }

        // A root loads these before its children share them.
        runner.load_workspace_grants().await;
        let operation = OperationId::generate().unwrap();
        let proposal = Arc::new(Mutex::new(None));
        runner
            .configure_one_run(
                operation,
                "go".to_string(),
                ChildActivitySink::new(|_| {}),
                None,
                Arc::clone(&proposal),
            )
            .unwrap();
        let runner = Arc::new(runner);
        let mut child = OneRunActor::start(
            SubagentId::generate().unwrap(),
            operation,
            Arc::clone(&runner),
            events,
            input_rx,
            proposal,
            SESSION.to_string(),
        );
        Self {
            runner,
            events: child.take_events().unwrap(),
            ran,
            results: Vec::new(),
            seen: String::new(),
            requests,
            root: None,
            child: Some(child),
            child_end: None,
            store,
        }
    }

    async fn asking(route: Route, dir: &Path, turns: Vec<Vec<ToolCall>>) -> Self {
        Self::start(route, dir, ApprovalPolicy::Ask, &[], turns).await
    }

    /// `None` once a child has ended and its events are drained. A child ends by
    /// returning, not with an event.
    async fn next_event(&mut self) -> Option<AgentEvent> {
        let Some(child) = self.child.as_mut() else {
            return self.events.recv().await;
        };
        if self.child_end.is_none() {
            tokio::select! {
                biased;
                event = self.events.recv() => return event,
                end = child.join() => self.child_end = Some(end.unwrap().cause),
            }
        }
        self.events.try_recv().ok()
    }

    /// Run until the next approval request or the end of the prompt turn.
    pub(super) async fn step(&mut self) -> Step {
        let step = tokio::time::timeout(WAIT, async {
            loop {
                let event = self.next_event().await;
                self.seen.push_str(&format!("{event:?}\n"));
                match event {
                    Some(AgentEvent::ApprovalRequested {
                        issuing_message_id,
                        request_id,
                        calls,
                    }) => {
                        return Step::Asked(Request {
                            message_id: issuing_message_id,
                            id: request_id,
                            calls,
                        });
                    }
                    Some(AgentEvent::ToolResult {
                        id, output, status, ..
                    }) => self.results.push((id, status, output)),
                    Some(AgentEvent::Error(error)) => panic!("the turn faulted: {error}"),
                    Some(
                        AgentEvent::PromptTurnComplete { .. } | AgentEvent::PromptTurnCancelled,
                    )
                    | None => return Step::Finished,
                    Some(_) => {}
                }
            }
        })
        .await;
        step.unwrap_or_else(|_| panic!("the turn hung; results so far: {:?}", self.results))
    }

    pub(super) async fn request(&mut self) -> Request {
        match self.step().await {
            Step::Asked(request) => request,
            Step::Finished => panic!("no approval was requested; results: {:?}", self.results),
        }
    }

    pub(super) async fn finish(&mut self) {
        match self.step().await {
            Step::Finished => {
                if self.child.is_some() {
                    assert_eq!(self.child_end, Some(ChildTerminalCause::Completed));
                }
            }
            Step::Asked(request) => panic!("an unexpected approval was requested: {request:?}"),
        }
    }

    /// Give `decision` for every call of `request`.
    pub(super) async fn answer(&self, route: Route, request: &Request, decision: ApprovalDecision) {
        match route {
            Route::Batch => self
                .runner
                .resolve_approval(request.message_id, request.id.as_str(), decision)
                .await
                .unwrap(),
            Route::PerCall => {
                for call in &request.calls {
                    self.answer_call(request, &call.id, decision).await;
                }
            }
            Route::Child => {
                let answers = request
                    .calls
                    .iter()
                    .map(|call| (call.id.as_str(), decision))
                    .collect();
                assert_eq!(
                    self.answer_child(&request.id, answers).await,
                    ApprovalRouteOutcome::Applied
                );
            }
        }
    }

    pub(super) async fn answer_call(
        &self,
        request: &Request,
        id: &str,
        decision: ApprovalDecision,
    ) {
        self.runner
            .resolve_approval_call(request.message_id, request.id.as_str(), id, decision)
            .await
            .unwrap();
    }

    pub(super) async fn answer_child(
        &self,
        request_id: &str,
        answers: Vec<(&str, ApprovalDecision)>,
    ) -> ApprovalRouteOutcome {
        self.child
            .as_ref()
            .unwrap()
            .control()
            .resolve_approval(
                ToolCallId::from(request_id),
                answers
                    .into_iter()
                    .map(|(id, decision)| (ToolCallId::from(id), decision))
                    .collect(),
            )
            .await
            .unwrap()
    }

    fn ran(&self) -> Vec<String> {
        let mut ran = self.ran.lock().unwrap().clone();
        ran.sort();
        ran
    }

    /// The error text of each call that failed, and `None` for each that ran.
    pub(super) fn result(&self, id: &str) -> Option<&str> {
        self.outcome(id).err()
    }

    /// What the call `id` returned: its output, or its error text.
    pub(super) fn outcome(&self, id: &str) -> std::result::Result<&str, &str> {
        let (_, status, output) = self
            .results
            .iter()
            .find(|(result, ..)| result == id)
            .unwrap_or_else(|| panic!("no result for {id}: {:?}", self.results));
        match status {
            ToolStatus::Ok => Ok(output),
            ToolStatus::Err | ToolStatus::Cancelled => Err(output),
        }
    }

    /// Every error of a call id that several responses reuse.
    pub(super) fn errors(&self, id: &str) -> Vec<&str> {
        self.results
            .iter()
            .filter(|(result, status, _)| result == id && *status == ToolStatus::Err)
            .map(|(.., output)| output.as_str())
            .collect()
    }

    pub(super) fn assert_refused(&self, id: &str, why: &str, case: &str) {
        let error = self.result(id);
        assert!(
            error.is_some_and(|error| error.contains(why)),
            "{case}: {id} should be refused because {why:?}, got {error:?}"
        );
    }

    pub(super) fn assert_no_rules(&self, case: &str) {
        assert_eq!(self.runner.live_rules(), [], "{case}");
    }

    pub(super) async fn stop(mut self) {
        if let Some(root) = self.root.take() {
            self.runner.shutdown().await.unwrap();
            tokio::time::timeout(WAIT, root)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }
}

async fn database(dir: &Path) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&format!("sqlite://{}", dir.join("pluto.db").display()))
        .await
        .unwrap()
}

/// Counts rows directly, because the listing hides the rows it ignores.
pub(super) async fn stored_rows(dir: &Path) -> i64 {
    let pool = database(dir).await;
    let rows = sqlx::query_scalar("SELECT COUNT(*) FROM permission_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    rows
}

async fn insert_rule(dir: &Path, reason: &str) {
    let pool = database(dir).await;
    let workspace = WorkspaceKey::new(dir);
    sqlx::query(
        "INSERT INTO permission_grants
             (workspace, tool, reason, key_kind, key_json, expires_at)
         VALUES (?, 'probe', ?, 'exact', ?, ?)",
    )
    .bind(workspace.as_str())
    .bind(reason)
    .bind(json!(TARGET).to_string())
    // 2100-01-01.
    .bind(4_102_444_800_i64)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

fn reason_name(reason: ApprovalReason) -> String {
    serde_json::to_value(reason)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

/// Each reason with each choice: what runs, what is remembered, and whether
/// the next process asks again.
async fn every_choice_for_every_reason(route: Route) {
    for reason in ALL_APPROVAL_REASONS.iter().copied() {
        for decision in DECISIONS {
            let case = format!("{reason:?} answered {decision:?} by {route:?}");
            let offered = is_offered(reason, decision);
            let runs = offered && decision != ApprovalDecision::Deny;
            let session_rule = offered && decision == ApprovalDecision::AllowSession;
            let workspace_rule = offered && decision == ApprovalDecision::AllowWorkspace;
            let founds_rule = session_rule || workspace_rule;

            let dir = tempfile::tempdir().unwrap();
            let mut session = Session::asking(
                route,
                dir.path(),
                vec![
                    vec![probe("first", Some(reason))],
                    vec![probe("again", Some(reason))],
                ],
            )
            .await;
            let request = session.request().await;
            assert_eq!(request.calls.len(), 1, "{case}");
            assert_eq!(request.calls[0].reason, reason, "{case}");
            assert_eq!(request.calls[0].offer().allows(decision), offered, "{case}");
            session.answer(route, &request, decision).await;

            let asked_again = match session.step().await {
                Step::Asked(request) => {
                    session
                        .answer(route, &request, ApprovalDecision::Deny)
                        .await;
                    session.finish().await;
                    true
                }
                Step::Finished => false,
            };
            assert_eq!(asked_again, !founds_rule, "{case}");
            let mut expected = Vec::new();
            if founds_rule {
                expected.push("again");
            }
            if runs {
                expected.push("first");
            }
            assert_eq!(session.ran(), expected, "{case}");
            if !offered {
                session.assert_refused("first", REJECTED, &case);
            } else if decision == ApprovalDecision::Deny {
                session.assert_refused("first", DENIED, &case);
            } else {
                assert_eq!(session.result("first"), None, "{case}");
            }
            assert_eq!(
                session.runner.live_rules().len(),
                usize::from(founds_rule),
                "{case}"
            );
            assert_eq!(
                stored_rows(dir.path()).await,
                i64::from(workspace_rule),
                "{case}"
            );
            session.stop().await;

            let mut restarted = Session::asking(
                Route::Batch,
                dir.path(),
                vec![vec![probe("later", Some(reason))]],
            )
            .await;
            let asked_after_restart = matches!(restarted.step().await, Step::Asked(_));
            assert_eq!(asked_after_restart, !workspace_rule, "{case}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_answer_gives_only_what_was_offered() {
    every_choice_for_every_reason(Route::Batch).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_per_call_answer_gives_only_what_was_offered() {
    every_choice_for_every_reason(Route::PerCall).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_answer_gives_only_what_was_offered() {
    every_choice_for_every_reason(Route::Child).await;
}

#[tokio::test]
async fn auto_approve_never_answers_for_an_external_file() {
    for route in [Route::Batch, Route::PerCall, Route::Child] {
        for reason in ALL_APPROVAL_REASONS.iter().copied() {
            let case = format!("{reason:?} by {route:?}");
            let dir = tempfile::tempdir().unwrap();
            let mut session = Session::start(
                route,
                dir.path(),
                ApprovalPolicy::AutoApprove,
                &[],
                vec![vec![probe("first", Some(reason))]],
            )
            .await;
            if is_external(reason) {
                let request = session.request().await;
                assert!(session.ran().is_empty(), "{case}");
                session
                    .answer(route, &request, ApprovalDecision::AllowOnce)
                    .await;
            }
            session.finish().await;
            assert_eq!(session.ran(), ["first"], "{case}");
            session.assert_no_rules(&case);
            assert_eq!(stored_rows(dir.path()).await, 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_stored_rule_counts_only_for_a_reason_that_may_found_one() {
    for route in [Route::Batch, Route::Child] {
        for reason in ALL_APPROVAL_REASONS.iter().copied() {
            let case = format!("{reason:?} by {route:?}");
            let reusable = !NEW_REASONS.contains(&reason);
            let dir = tempfile::tempdir().unwrap();
            // Creates the schema.
            History::connect(dir.path().join("pluto.db")).await.unwrap();
            insert_rule(dir.path(), &reason_name(reason)).await;

            let mut session =
                Session::asking(route, dir.path(), vec![vec![probe("first", Some(reason))]]).await;
            if reusable {
                session.finish().await;
                assert_eq!(session.ran(), ["first"], "{case}");
            } else {
                let request = session.request().await;
                session
                    .answer(route, &request, ApprovalDecision::Deny)
                    .await;
                session.finish().await;
                assert!(session.ran().is_empty(), "{case}");
            }
            let listed = session.runner.list_grants().await.unwrap();
            assert_eq!(listed.len(), usize::from(reusable), "{case}");
            assert_eq!(
                session.runner.live_rules().len(),
                usize::from(reusable),
                "{case}"
            );
            assert_eq!(stored_rows(dir.path()).await, 1, "{case}: the row stays");
        }
    }
}

/// `PermissionRule::from_call` refuses to build such a rule, so the matcher is
/// reached only through a test constructor.
#[tokio::test]
async fn an_in_memory_rule_for_a_new_reason_is_ignored() {
    for route in [Route::Batch, Route::Child] {
        for reason in NEW_REASONS {
            let case = format!("{reason:?} by {route:?}");
            let dir = tempfile::tempdir().unwrap();
            let mut session = Session::start(
                route,
                dir.path(),
                ApprovalPolicy::Ask,
                &[PermissionRule::unchecked(
                    "probe",
                    reason,
                    GrantKey::Exact(TARGET.to_string()),
                    GrantScope::Session,
                )],
                vec![vec![probe("first", Some(reason))]],
            )
            .await;
            let request = session.request().await;
            session
                .answer(route, &request, ApprovalDecision::Deny)
                .await;
            session.finish().await;
            assert!(session.ran().is_empty(), "{case}");
        }
    }
}

const HOST: Option<ApprovalReason> = Some(ApprovalReason::SandboxUnavailable);
const MCP: Option<ApprovalReason> = Some(ApprovalReason::McpToolCall);
const READ: Option<ApprovalReason> = Some(ApprovalReason::ExternalFileRead);

fn mixed_batch() -> Vec<Vec<ToolCall>> {
    vec![vec![
        probe("plain", None),
        probe("host", HOST),
        probe("mcp", MCP),
        probe("read", READ),
    ]]
}

#[tokio::test]
async fn one_answer_for_a_mixed_batch_is_checked_against_what_every_call_offers() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::asking(Route::Batch, dir.path(), mixed_batch()).await;
    let request = session.request().await;
    assert_eq!(request.calls.len(), 3);
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowSession)
        .await;
    session.finish().await;

    assert_eq!(session.ran(), ["plain"]);
    for id in ["host", "mcp", "read"] {
        session.assert_refused(id, REJECTED, "session choice");
    }
    session.assert_no_rules("session choice");

    let dir = tempfile::tempdir().unwrap();
    let without_mcp = vec![vec![probe("host", HOST), probe("read", READ)]];
    let mut session = Session::asking(Route::Batch, dir.path(), without_mcp).await;
    let request = session.request().await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
        .await;
    session.finish().await;

    assert_eq!(session.ran(), ["host", "read"]);
    session.assert_no_rules("allow once");
}

#[tokio::test]
async fn one_answer_never_allows_an_mcp_call_beside_another_call() {
    let two_mcp_calls = vec![vec![probe("mcp", MCP), probe("other", MCP)]];
    for turns in [mixed_batch(), two_mcp_calls] {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::asking(Route::Batch, dir.path(), turns).await;
        let request = session.request().await;
        session
            .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
            .await;
        session.finish().await;
        let ran = session.ran();
        assert!(ran.iter().all(|label| label == "plain"), "{ran:?}");
        for call in &request.calls {
            session.assert_refused(&call.id, REJECTED, "allow once");
        }
        session.assert_no_rules("allow once");
    }
}

#[tokio::test]
async fn a_mixed_batch_gives_each_call_only_its_own_answer() {
    for route in [Route::PerCall, Route::Child] {
        let case = format!("{route:?}");
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::asking(route, dir.path(), mixed_batch()).await;
        let request = session.request().await;
        let answers = vec![
            ("host", ApprovalDecision::AllowSession),
            ("mcp", ApprovalDecision::Deny),
            ("read", ApprovalDecision::AllowWorkspace),
        ];
        if route == Route::Child {
            session.answer_child(&request.id, answers).await;
        } else {
            for (id, decision) in answers {
                session.answer_call(&request, id, decision).await;
            }
        }
        session.finish().await;

        assert_eq!(session.ran(), ["host", "plain"], "{case}");
        session.assert_refused("mcp", DENIED, &case);
        session.assert_refused("read", REJECTED, &case);
        let rules = session.runner.live_rules();
        assert_eq!(rules.len(), 1, "{case}");
        assert_eq!(rules[0].reason(), ApprovalReason::SandboxUnavailable);
        assert_eq!(stored_rows(dir.path()).await, 0, "{case}");
    }
}

#[tokio::test]
async fn auto_approve_asks_only_about_the_external_call_of_a_mixed_batch() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::start(
        Route::Batch,
        dir.path(),
        ApprovalPolicy::AutoApprove,
        &[],
        mixed_batch(),
    )
    .await;
    let request = session.request().await;
    assert_eq!(request.calls.len(), 1);
    assert_eq!(request.calls[0].id, "read");
    assert!(session.ran().is_empty(), "nothing runs before the answer");
    session
        .answer(Route::Batch, &request, ApprovalDecision::Deny)
        .await;
    session.finish().await;

    assert_eq!(session.ran(), ["host", "mcp", "plain"]);
    session.assert_refused("read", DENIED, "external call");
    session.assert_no_rules("mixed batch");
}

/// The provider reuses its call id, so both requests share a `request_id` and
/// only the message id tells them apart.
#[tokio::test]
async fn an_answer_to_an_earlier_request_does_not_answer_the_open_one() {
    for route in [Route::Batch, Route::PerCall] {
        let case = format!("{route:?}");
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::asking(
            route,
            dir.path(),
            vec![
                vec![labelled_probe("reused", "first", HOST)],
                vec![labelled_probe("reused", "second", HOST)],
            ],
        )
        .await;
        let first = session.request().await;
        session.answer(route, &first, ApprovalDecision::Deny).await;
        let second = session.request().await;
        assert_eq!(first.id, second.id, "{case}");
        assert_ne!(first.message_id, second.message_id, "{case}");

        session
            .answer(route, &first, ApprovalDecision::AllowSession)
            .await;
        session.answer(route, &second, ApprovalDecision::Deny).await;
        session.finish().await;
        assert!(session.ran().is_empty(), "{case}");
        session.assert_no_rules(&case);
    }
}

#[tokio::test]
async fn a_child_answer_to_an_earlier_request_does_not_answer_the_open_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::asking(
        Route::Child,
        dir.path(),
        vec![
            vec![labelled_probe("reused", "first", HOST)],
            vec![labelled_probe("reused", "second", HOST)],
        ],
    )
    .await;
    let first = session.request().await;
    session
        .answer(Route::Child, &first, ApprovalDecision::Deny)
        .await;
    let second = session.request().await;

    assert_eq!(
        session
            .answer_child(&first.id, vec![("reused", ApprovalDecision::AllowSession)])
            .await,
        ApprovalRouteOutcome::AlreadyResolved
    );
    session
        .answer(Route::Child, &second, ApprovalDecision::Deny)
        .await;
    session.finish().await;
    assert!(session.ran().is_empty());
    session.assert_no_rules("child");
}

#[tokio::test]
async fn an_answer_that_names_another_request_or_call_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::asking(
        Route::PerCall,
        dir.path(),
        vec![vec![probe("plain", None), probe("host", HOST)]],
    )
    .await;
    let request = session.request().await;
    let other = Request {
        id: "another-request".to_string(),
        ..request.clone()
    };
    session
        .answer(Route::Batch, &other, ApprovalDecision::AllowSession)
        .await;
    session
        .answer(Route::PerCall, &other, ApprovalDecision::AllowSession)
        .await;
    for id in ["plain", "missing"] {
        session
            .answer_call(&request, id, ApprovalDecision::AllowSession)
            .await;
    }
    session
        .answer_call(&request, "host", ApprovalDecision::Deny)
        .await;
    session.finish().await;

    assert_eq!(session.ran(), ["plain"]);
    session.assert_refused("host", DENIED, "the only valid answer");
    session.assert_no_rules("other ids");
}

#[tokio::test]
async fn the_first_answer_for_a_call_is_final() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::asking(
        Route::PerCall,
        dir.path(),
        vec![vec![probe("one", HOST), probe("two", HOST)]],
    )
    .await;
    let request = session.request().await;
    session
        .answer_call(&request, "one", ApprovalDecision::Deny)
        .await;
    session
        .answer_call(&request, "one", ApprovalDecision::AllowSession)
        .await;
    // Covers only what is still unanswered.
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
        .await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowSession)
        .await;
    session.finish().await;

    assert_eq!(session.ran(), ["two"]);
    session.assert_refused("one", DENIED, "second answer");
    session.assert_no_rules("second answer");
}

#[tokio::test]
async fn an_answer_after_cancellation_gives_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::asking(
        Route::Batch,
        dir.path(),
        vec![vec![probe("first", HOST)], vec![probe("second", HOST)]],
    )
    .await;
    let cancelled = session.request().await;
    session.runner.cancel().await.unwrap();
    session.finish().await;
    session
        .answer(Route::Batch, &cancelled, ApprovalDecision::AllowSession)
        .await;
    session
        .answer(Route::PerCall, &cancelled, ApprovalDecision::AllowSession)
        .await;

    session.runner.prompt("again".to_string()).await.unwrap();
    let request = session.request().await;
    session.assert_no_rules("after cancellation");
    session
        .answer(Route::Batch, &request, ApprovalDecision::Deny)
        .await;
    session.finish().await;
    assert!(session.ran().is_empty());
}

#[tokio::test]
async fn child_answers_that_do_not_name_the_waiting_calls_refuse_all_of_them() {
    use ApprovalDecision::AllowSession;

    for answers in [
        vec![],
        vec![("one", AllowSession)],
        vec![("one", AllowSession), ("one", AllowSession)],
        vec![("one", AllowSession), ("other", AllowSession)],
        vec![
            ("one", AllowSession),
            ("two", AllowSession),
            ("two", AllowSession),
        ],
        vec![
            ("one", AllowSession),
            ("two", AllowSession),
            ("other", AllowSession),
        ],
    ] {
        let case = format!("{answers:?}");
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::asking(
            Route::Child,
            dir.path(),
            vec![vec![probe("one", HOST), probe("two", HOST)]],
        )
        .await;
        let request = session.request().await;
        assert_eq!(
            session.answer_child(&request.id, answers).await,
            ApprovalRouteOutcome::Applied,
            "{case}"
        );
        session.finish().await;
        assert!(session.ran().is_empty(), "{case}");
        session.assert_refused("one", REJECTED, &case);
        session.assert_refused("two", REJECTED, &case);
        session.assert_no_rules(&case);
        session.stop().await;
    }
}

#[tokio::test]
async fn a_withdrawn_child_request_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::asking(
        Route::Child,
        dir.path(),
        vec![vec![probe("host", HOST), probe("read", READ)]],
    )
    .await;
    let request = session.request().await;
    let control = session.child.as_ref().unwrap().control();
    let id = ToolCallId::from(request.id.as_str());
    assert_eq!(
        control.withdraw_approval(&id).await.unwrap(),
        ApprovalRouteOutcome::Withdrawn
    );
    session.finish().await;
    session.assert_refused("host", DENIED, "withdrawn");
    session.assert_refused("read", DENIED, "withdrawn");
    assert!(session.ran().is_empty());
}

/// The child input is reachable on a root actor, which owns no child run.
#[tokio::test]
async fn a_root_actor_does_not_accept_a_child_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut session =
        Session::asking(Route::Batch, dir.path(), vec![vec![probe("host", HOST)]]).await;
    let request = session.request().await;
    let outcome = session
        .runner
        .route_child_approval(
            OperationId::generate().unwrap(),
            ToolCallId::from(request.id.as_str()),
            vec![(ToolCallId::from("host"), ApprovalDecision::AllowSession)],
        )
        .await
        .unwrap();
    assert_eq!(outcome, ApprovalRouteOutcome::AlreadyResolved);
    session
        .answer(Route::Batch, &request, ApprovalDecision::Deny)
        .await;
    session.finish().await;
    assert!(session.ran().is_empty());
    session.assert_no_rules("child answer at the root");
}

#[tokio::test]
async fn a_session_paused_at_each_reason_loads_without_running_the_call() {
    for reason in ALL_APPROVAL_REASONS.iter().copied() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::asking(
            Route::Batch,
            dir.path(),
            vec![vec![probe("first", Some(reason))]],
        )
        .await;
        let request = session.request().await;
        assert!(matches!(
            session.store.get_state(SESSION).await.unwrap(),
            AgentState::AwaitingApproval { .. }
        ));
        // Aborting stands in for a killed process; shutdown would settle it.
        session.root.take().unwrap().abort();
        drop(session);

        let store = History::connect(dir.path().join("pluto.db")).await.unwrap();
        store
            .resume(SessionSelector::Id(SESSION.to_string()))
            .await
            .unwrap();
        assert_eq!(store.get_state(SESSION).await.unwrap(), AgentState::Idle);
        drop(store);

        let mut resumed = Session::asking(Route::Batch, dir.path(), Vec::new()).await;
        resumed
            .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
            .await;
        resumed.finish().await;
        assert!(resumed.ran().is_empty(), "{reason:?}");
    }
}

/// What a Pluto that does not know a stored reason does with the session.
#[tokio::test]
async fn a_session_paused_at_an_unknown_reason_does_not_load() {
    let dir = tempfile::tempdir().unwrap();
    let mut session =
        Session::asking(Route::Batch, dir.path(), vec![vec![probe("first", MCP)]]).await;
    session.request().await;
    session.root.take().unwrap().abort();
    drop(session);
    let pool = database(dir.path()).await;
    let changed = sqlx::query(
        "UPDATE agent_states SET state_json = replace(state_json, 'mcp_tool_call', 'a_later_reason')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    pool.close().await;

    let store = History::connect(dir.path().join("pluto.db")).await.unwrap();
    assert!(matches!(
        store.resume(SessionSelector::Id(SESSION.to_string())).await,
        Err(HistoryError::InvalidState { .. })
    ));
}

fn requirement_for(reason: ApprovalReason) -> ExecutionRequirement {
    let external = |access| {
        let target = CanonicalTarget::Existing("/outside/file".into());
        ExecutionRequirement::ExternalFilesystem(ExternalFilesystemRequest::for_test(
            access,
            vec![(PathArgument::Named("path"), "file", target)],
            None,
        ))
    };
    match reason {
        ApprovalReason::ExternalFileRead => external(PathAccess::ReadFile),
        ApprovalReason::ExternalFileWrite => external(PathAccess::Overwrite),
        _ => ExecutionRequirement::HostApproval(reason.try_into().unwrap()),
    }
}

fn open_request(call: &ToolCall, reason: ApprovalReason) -> PendingApproval {
    PendingApproval::new(
        MessageId::from(1),
        ToolCallId::from("request"),
        vec![
            WaitingCall::new(call, None, requirement_for(reason), ReadScopeDisplay::Shown).unwrap(),
        ],
    )
}

/// The actor and the registry each block these cases too, so only a direct
/// call can show that the grant builder does.
#[test]
fn the_grant_builder_spends_one_answer_on_exactly_what_was_asked() {
    let id = ToolCallId::from("call");
    for reason in ALL_APPROVAL_REASONS.iter().copied() {
        let needs_ask = HashMap::from([(id.clone(), GrantResolution::NeedsAsk(reason))]);
        assert_eq!(
            execution_grant_for_call(&id, &needs_ask, &mut CheckedAnswers::none()),
            ExecutionGrant::sandboxed(),
            "{reason:?} unanswered"
        );

        let host = HostApprovalReason::try_from(reason).ok();
        let answered = |decision| {
            let mut approval = open_request(&probe("call", Some(reason)), reason);
            approval
                .answer_all(MessageId::from(1), &ToolCallId::from("request"), decision)
                .unwrap();
            approval.into_answers().unwrap()
        };
        let mut allowed = answered(ApprovalDecision::AllowOnce);
        let expected = match requirement_for(reason) {
            ExecutionRequirement::ExternalFilesystem(request) => {
                ExecutionGrant::external_filesystem(request)
            }
            ExecutionRequirement::HostApproval(reason) => ExecutionGrant::host_approved(reason),
            ExecutionRequirement::Sandboxed => unreachable!(),
        };
        assert_eq!(
            execution_grant_for_call(&id, &needs_ask, &mut allowed),
            expected,
            "{reason:?} allowed once"
        );
        assert_eq!(
            execution_grant_for_call(&id, &needs_ask, &mut allowed),
            ExecutionGrant::sandboxed(),
            "{reason:?} allowed once and used twice"
        );
        assert_eq!(
            execution_grant_for_call(&id, &needs_ask, &mut answered(ApprovalDecision::Deny)),
            ExecutionGrant::host_denied(),
            "{reason:?} denied"
        );

        let automatic = HashMap::from([(id.clone(), GrantResolution::AutoApproved(reason))]);
        assert_eq!(
            execution_grant_for_call(&id, &automatic, &mut CheckedAnswers::none()),
            host.map_or_else(ExecutionGrant::sandboxed, ExecutionGrant::host_approved),
            "{reason:?} approved by policy"
        );
    }
}

#[test]
fn a_fully_answered_request_takes_no_more_answers() {
    let request = ToolCallId::from("request");
    let mut approval = open_request(&probe("call", HOST), ApprovalReason::SandboxUnavailable);
    let mut answer = |decision| approval.answer_all(MessageId::from(1), &request, decision);
    assert_eq!(answer(ApprovalDecision::Deny), Ok(()));
    assert_eq!(
        answer(ApprovalDecision::AllowSession),
        Err(AnswerError::AlreadyAnswered)
    );
}

#[test]
fn leaving_the_approval_phase_closes_the_request() {
    let mut turn = TurnState::new(AgentState::Idle);
    turn.approval = Some(open_request(
        &probe("call", HOST),
        ApprovalReason::SandboxUnavailable,
    ));
    turn.set_phase(AgentState::Idle);
    assert_eq!(turn.open_approval().err(), Some(AnswerError::NoOpenRequest));
}

/// Sending the raw input skips the runner's typed methods, as a frontend that
/// holds the channel could.
#[tokio::test]
async fn a_raw_input_is_checked_like_any_other_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut session =
        Session::asking(Route::Batch, dir.path(), vec![vec![probe("read", READ)]]).await;
    let request = session.request().await;
    session
        .runner
        .input_tx
        .send(AgentInput::ApprovalResolved {
            issuing_message_id: request.message_id,
            request_id: ToolCallId::from(request.id.as_str()),
            decision: ApprovalDecision::AllowWorkspace,
        })
        .await
        .unwrap();
    session.finish().await;
    session.assert_refused("read", REJECTED, "raw input");
    assert_eq!(stored_rows(dir.path()).await, 0);
}
