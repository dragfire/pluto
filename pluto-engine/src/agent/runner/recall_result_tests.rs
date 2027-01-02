use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_stream::stream;
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::mpsc;

use crate::agent::{
    ChildActivitySink, ChildRunRequest, ChildRunnerError, ChildRunnerFactory, OneRunActor,
    ResolvedChildAgent,
};
use crate::config::{CompactionMode, InstructionsConfig};
use crate::history::{
    History, HistoryEntry, Message, MessageId, Role, ToolCallOccurrence, WorkspaceKey,
};
use crate::instructions::runner_tests::{Harness, Step, Workspace};
use crate::providers::{
    LlmProvider, LlmRequestOptions, ProviderError, StopReason, StreamEvent, TokenStream, ToolCall,
    ToolCallArgs, ToolCallId,
};
use crate::registry::Named;
use crate::store::HistoryStore as _;
use crate::tools::subagent::{DelegationCapability, SubagentChoice, SubagentHost};
use crate::tools::{
    ApprovalPolicy, ExecutionContext, ExecutionGrant, ExecutionPolicy, ToolInvocation,
    ToolRegistry, WriteCapability,
};

use super::{ChildRuntimeSnapshot, SharedApprovalGrants};

const SESSION: &str = "nested-session";

async fn tool_result(history: &History, session: &str, marker: &str) -> (MessageId, String) {
    history
        .load_identified_entries(session)
        .await
        .unwrap()
        .into_iter()
        .find_map(|identified| match identified.entry {
            HistoryEntry::Message(message)
                if message.role == Role::Tool && message.content.contains(marker) =>
            {
                Some((identified.id, message.content))
            }
            _ => None,
        })
        .expect("the tool result row is stored")
}

fn assert_recalled_payload(output: &str, reference: &str, tool: &str, stored_text: &str) {
    let header = format!(
        "Stored result {reference} from tool \"{tool}\" ({} bytes). This text is from the time of the call; files may have changed since.\n",
        stored_text.len()
    );
    assert_eq!(output, format!("{header}{stored_text}"));
}

fn assert_recalled_external_payload(
    output: &str,
    reference: &str,
    tool: &str,
    source: &str,
    stored_text: &str,
) {
    let header = format!(
        "Stored result {reference} from tool \"{tool}\" ({} bytes). This text is from the time of the call; files may have changed since.\n",
        stored_text.len()
    );
    let open = format!("<untrusted_external_content source=\"{source}\">\n");
    assert!(stored_text.starts_with(&open), "{stored_text}");
    assert_eq!(output, format!("{header}{stored_text}"));
}

fn assert_request_extends(previous: &[Message], next: &[Message]) {
    assert!(next.len() > previous.len());
    assert_eq!(&next[..previous.len()], previous);
}

fn checkpoint_index(request: &[Message]) -> String {
    request
        .iter()
        .find(|message| {
            message
                .content
                .contains("Earlier tool results that recall_result")
        })
        .expect("the checkpoint lists its covered results")
        .content
        .clone()
}

#[derive(Debug)]
struct ScriptedProvider {
    provider_name: &'static str,
    steps: Mutex<std::collections::VecDeque<Vec<ToolCall>>>,
    requests: Mutex<Vec<Vec<Message>>>,
    summarizer_requests: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(provider_name: &'static str) -> Self {
        Self {
            provider_name,
            steps: Mutex::default(),
            requests: Mutex::default(),
            summarizer_requests: Mutex::default(),
        }
    }

    fn calls(&self, calls: Vec<(&'static str, serde_json::Value)>) {
        let base = self.requests.lock().unwrap().len();
        let calls = calls
            .into_iter()
            .enumerate()
            .map(|(index, (name, arguments))| ToolCall {
                id: ToolCallId::from(format!("script-{base}-{index}")),
                name: name.to_string(),
                args: ToolCallArgs::Object(arguments.to_string()),
            })
            .collect();
        self.steps.lock().unwrap().push_back(calls);
    }

    fn text(&self) {
        self.steps.lock().unwrap().push_back(Vec::new());
    }

    fn requests(&self) -> Vec<Vec<Message>> {
        self.requests.lock().unwrap().clone()
    }

    fn summarizer_requests(&self) -> Vec<Vec<Message>> {
        self.summarizer_requests.lock().unwrap().clone()
    }
}

impl Named for ScriptedProvider {
    fn name(&self) -> &'static str {
        self.provider_name
    }
}

#[async_trait]
impl LlmProvider for ScriptedProvider {
    async fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
        _options: LlmRequestOptions,
    ) -> Result<TokenStream, ProviderError> {
        let summary = tools.is_empty();
        let calls = if summary {
            self.summarizer_requests
                .lock()
                .unwrap()
                .push(history.to_vec());
            Vec::new()
        } else {
            self.requests.lock().unwrap().push(history.to_vec());
            self.steps.lock().unwrap().pop_front().unwrap_or_default()
        };
        Ok(Box::pin(stream! {
            if summary {
                yield Ok(StreamEvent::TextChunk(format!(
                    "## Task and constraints\n{}",
                    "Keep the task and preserve its next actions. ".repeat(8)
                )));
            } else if calls.is_empty() {
                yield Ok(StreamEvent::TextChunk("done".to_string()));
            } else {
                yield Ok(StreamEvent::ToolCalls(calls));
            }
            yield Ok(StreamEvent::Done { stop_reason: StopReason::EndTurn, usage: None });
        }))
    }
}

struct RunnerHarness {
    runner: Arc<crate::agent::AgentRunner>,
    events: mpsc::Receiver<crate::agent::AgentEvent>,
    provider: Arc<ScriptedProvider>,
    running: tokio::task::JoinHandle<crate::agent::Result<()>>,
}

struct RunnerSetup<'a> {
    session: &'a str,
    history: Arc<History>,
    context: ExecutionContext,
    agent: Arc<dyn crate::agent::Agent>,
    tools: ToolRegistry,
    provider: Arc<ScriptedProvider>,
    compaction: CompactionMode,
    mcp: Option<&'a mut crate::mcp::McpRuntime>,
}

impl RunnerHarness {
    async fn with_agent(setup: RunnerSetup<'_>) -> Self {
        let RunnerSetup {
            session,
            history,
            context,
            agent,
            tools,
            provider,
            compaction,
            mcp,
        } = setup;
        let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
        providers.register(provider.name(), provider.clone());
        let (event_tx, events) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(128);
        let mut runner = crate::agent::AgentRunner::new(
            Arc::clone(&history),
            providers,
            tools,
            context,
            event_tx,
            input_tx,
            agent,
        )
        .with_prompt_snapshot(Arc::default());
        if let Some(mcp) = mcp {
            runner = runner.with_mcp_tools(mcp);
        }
        runner.set_compaction_mode(compaction);
        let runner = Arc::new(runner);
        let looping = Arc::clone(&runner);
        let session = session.to_string();
        let running = tokio::spawn(async move { looping.run_loop(&session, input_rx).await });
        Self {
            runner,
            events,
            provider,
            running,
        }
    }

    async fn with_mcp(
        session: &str,
        history: Arc<History>,
        context: ExecutionContext,
        budget: usize,
        mcp: &mut crate::mcp::McpRuntime,
    ) -> Self {
        let provider = Arc::new(ScriptedProvider::new("recall-runner-script"));
        let mut tools: ToolRegistry = crate::tools::build_registry();
        crate::tools::recall_result::register(&mut tools, Arc::clone(&history));
        let agent = Arc::new(crate::agent::AgentSpec {
            name: "recall-runner-test".to_string(),
            provider: provider.name().to_string(),
            system_prompt: "Recall result test agent.".to_string(),
            tools: crate::agent::ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: Some(budget),
        });
        Self::with_agent(RunnerSetup {
            session,
            history,
            context,
            agent,
            tools,
            provider,
            compaction: CompactionMode::Trim,
            mcp: Some(mcp),
        })
        .await
    }

    async fn turn(&mut self) {
        self.runner.prompt("go".to_string()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let event = self.events.recv().await.expect("the runner is alive");
                match event {
                    crate::agent::AgentEvent::ApprovalRequested {
                        issuing_message_id,
                        request_id,
                        ..
                    } => {
                        self.runner
                            .resolve_approval(
                                issuing_message_id,
                                ToolCallId::from(request_id.as_str()),
                                crate::agent::ApprovalDecision::AllowOnce,
                            )
                            .await
                            .unwrap();
                    }
                    crate::agent::AgentEvent::Error(error) => panic!("the turn failed: {error}"),
                    crate::agent::AgentEvent::PromptTurnComplete { .. } => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("the turn completes");
    }

    fn requests(&self) -> Vec<Vec<Message>> {
        self.provider.requests()
    }

    async fn shutdown(self) {
        self.runner.shutdown().await.unwrap();
        self.running.await.unwrap().unwrap();
    }
}

#[derive(Debug)]
struct RecallChildFactory {
    history: Arc<History>,
    workspace: std::path::PathBuf,
    provider: Arc<ScriptedProvider>,
    providers: crate::providers::LlmProviderRegistry,
    tools: ToolRegistry,
    child_session: Arc<Mutex<Option<String>>>,
}

impl RecallChildFactory {
    fn new(
        history: Arc<History>,
        workspace: std::path::PathBuf,
        child_session: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let provider = Arc::new(ScriptedProvider::new("child-recall-script"));
        let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
        providers.register(provider.name(), provider.clone());
        let mut tools = crate::tools::build_registry();
        crate::tools::recall_result::register(&mut tools, Arc::clone(&history));
        Self {
            history,
            workspace,
            provider,
            providers,
            tools,
            child_session,
        }
    }
}

#[async_trait]
impl ChildRunnerFactory for RecallChildFactory {
    fn choices(&self) -> Vec<SubagentChoice> {
        vec![SubagentChoice {
            name: "worker".to_string(),
            description: Some("recall scope test worker".to_string()),
        }]
    }

    fn resolve(&self, name: &str) -> Result<ResolvedChildAgent, ChildRunnerError> {
        if name != "worker" {
            return Err(ChildRunnerError::UnknownAgent {
                name: name.to_string(),
                available: vec!["worker".to_string()],
            });
        }
        let spec: Arc<dyn crate::agent::Agent> = Arc::new(crate::agent::AgentSpec {
            name: "worker".to_string(),
            provider: self.provider.name().to_string(),
            system_prompt: "Child recall scope test agent.".to_string(),
            tools: crate::agent::ToolFilter::subset(["bash", "recall_result"]).unwrap(),
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes: None,
        });
        Ok(ResolvedChildAgent::new(
            ChildRuntimeSnapshot {
                selection: crate::agent::AgentSelection::new("worker", self.provider.name()),
                spec,
                providers: self.providers.clone(),
                reasoning_effort: None,
                compaction_mode: CompactionMode::Trim,
                tools: self.tools.clone(),
                grants: SharedApprovalGrants::default(),
                retry: crate::config::RetryConfig::default(),
            },
            WriteCapability::Tracked,
        ))
    }

    async fn start_one_run(
        &self,
        request: ChildRunRequest,
        _host: Arc<dyn SubagentHost>,
        activity: ChildActivitySink,
    ) -> Result<OneRunActor, ChildRunnerError> {
        let ChildRunRequest {
            session_id,
            id,
            actor_operation,
            prompt,
            token_ceiling,
            agent,
            ..
        } = request;
        let parent_reference = prompt
            .split_whitespace()
            .find(|word| {
                word.strip_prefix('r').is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                })
            })
            .expect("the child prompt names the parent's reference")
            .to_string();
        self.provider
            .calls(vec![("recall_result", json!({ "ref": parent_reference }))]);
        self.provider.calls(vec![(
            "bash",
            json!({ "command": "printf '%s' 'CHILD_FOREIGN_SENTINEL'" }),
        )]);
        self.provider.text();
        *self.child_session.lock().unwrap() = Some(session_id.clone());

        let runtime = agent.into_runtime();
        let context = ExecutionContext::with_test_policy(self.workspace.clone()).child(id.clone());
        context.policy().set_approval(ApprovalPolicy::AutoApprove);
        let (event_tx, event_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(64);
        let proposal = Arc::new(Mutex::new(None));
        let mut runner = crate::agent::AgentRunner::new(
            Arc::clone(&self.history),
            runtime.providers,
            runtime.tools,
            context,
            event_tx,
            input_tx,
            runtime.spec,
        )
        .with_shared_approval_grants(runtime.grants)
        .with_prompt_snapshot(Arc::default());
        runner.set_compaction_mode(runtime.compaction_mode);
        runner
            .configure_one_run(
                actor_operation,
                prompt,
                activity,
                token_ceiling,
                Arc::clone(&proposal),
            )
            .map_err(ChildRunnerError::Agent)?;
        Ok(OneRunActor::start(
            id,
            actor_operation,
            Arc::new(runner),
            event_rx,
            input_rx,
            proposal,
            session_id,
        ))
    }
}

fn bash_result(marker: &str, repeats: usize) -> String {
    format!("{marker}{}", "x".repeat(repeats))
}

#[tokio::test]
async fn trimmed_bash_result_is_recalled_after_checkpoint_and_resume_without_repeating_effect() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("history.sqlite");
    let workspace = Workspace::new();
    let history = Arc::new(History::connect(&database).await.unwrap());
    let content = bash_result("BASH_RECALL_SENTINEL_", 700);
    let command = format!("printf x >> counter; printf '%s' '{content}'");
    let context = workspace.context();
    context.policy().set_approval(ApprovalPolicy::AutoApprove);
    let mut first = Harness::with_history(
        Arc::clone(&history),
        context,
        workspace.snapshot(&InstructionsConfig::default()),
        None,
        CompactionMode::Trim,
    )
    .await;

    let result = first
        .call(vec![("bash", json!({ "command": command }))])
        .await;
    assert_eq!(result.len(), 1);
    assert!(result[0].contains("BASH_RECALL_SENTINEL_"));
    let (id, stored_text) = tool_result(&history, SESSION, "BASH_RECALL_SENTINEL_").await;
    history
        .save_checkpoint(SESSION, id, "The command produced a large result.")
        .await
        .unwrap();
    first.turn(vec![Step::Text]).await;
    let before_reload_requests = first.requests();
    let checkpoint_before_reload = checkpoint_index(before_reload_requests.last().unwrap());
    assert!(checkpoint_before_reload.contains("tool \"bash\""));
    assert!(checkpoint_before_reload.contains(&format!("ref \"r{}\"", id.as_i64())));
    first.shutdown().await;

    assert_eq!(
        std::fs::read_to_string(workspace.path("counter")).unwrap(),
        "x"
    );
    let resumed_history = Arc::new(History::connect(&database).await.unwrap());
    let resumed_context = workspace.context();
    resumed_context
        .policy()
        .set_approval(ApprovalPolicy::AutoApprove);
    let mut resumed = Harness::with_history(
        Arc::clone(&resumed_history),
        resumed_context,
        workspace.snapshot(&InstructionsConfig::default()),
        Some(4 * 1024),
        CompactionMode::Trim,
    )
    .await;
    let recalled = resumed
        .call(vec![(
            "recall_result",
            json!({ "ref": format!("r{}", id.as_i64()) }),
        )])
        .await;

    assert_eq!(recalled.len(), 1);
    assert_recalled_payload(
        &recalled[0],
        &format!("r{}", id.as_i64()),
        "bash",
        &stored_text,
    );
    let requests = resumed.requests();
    let checkpoint_after_reload = checkpoint_index(&requests[0]);
    assert_eq!(
        checkpoint_before_reload.as_bytes(),
        checkpoint_after_reload.as_bytes()
    );
    assert_request_extends(&requests[0], &requests[1]);

    let tail_content = bash_result("TAIL_RECALL_SENTINEL_", 3000);
    let tail_command = format!("printf y >> tail-counter; printf '%s' '{tail_content}'");
    let tail_before = requests.len();
    resumed
        .call(vec![("bash", json!({ "command": tail_command }))])
        .await;
    let (tail_id, tail_text) =
        tool_result(&resumed_history, SESSION, "TAIL_RECALL_SENTINEL_").await;
    let after_tail = resumed.requests();
    let tail_note_request = &after_tail[tail_before + 1];
    let tail_note = tail_note_request
        .iter()
        .find(|message| message.content.contains("cleared to fit"))
        .expect("the post-checkpoint result is trimmed");
    assert!(
        tail_note
            .content
            .contains(&format!("ref \"r{}\"", tail_id.as_i64()))
    );
    assert_eq!(
        checkpoint_index(tail_note_request).as_bytes(),
        checkpoint_before_reload.as_bytes()
    );

    resumed.turn(vec![Step::Text]).await;
    let after_settled = resumed.requests();
    let settled_request = after_settled.last().unwrap();
    assert_request_extends(tail_note_request, settled_request);
    assert_eq!(
        checkpoint_index(settled_request).as_bytes(),
        checkpoint_before_reload.as_bytes()
    );

    let recall_before = after_settled.len();
    let recalled_tail = resumed
        .call(vec![(
            "recall_result",
            json!({ "ref": format!("r{}", tail_id.as_i64()) }),
        )])
        .await;
    assert_recalled_payload(
        &recalled_tail[0],
        &format!("r{}", tail_id.as_i64()),
        "bash",
        &tail_text,
    );
    let after_recall = resumed.requests();
    let recall_row = resumed_history
        .load_identified_entries(SESSION)
        .await
        .unwrap()
        .into_iter()
        .find_map(|identified| match identified.entry {
            HistoryEntry::Message(message)
                if message.role == Role::Tool
                    && message
                        .content
                        .contains(&format!("Stored result r{}", tail_id.as_i64())) =>
            {
                Some((identified.id, message.tool_call_id))
            }
            _ => None,
        })
        .expect("the recall_result row is stored");
    let recall_note_request = &after_recall[recall_before + 1];
    let recall_note = recall_note_request
        .iter()
        .find(|message| {
            message.tool_call_id == recall_row.1 && message.content.contains("cleared to fit")
        })
        .expect("the recalled output is trimmed with its requested reference");
    assert!(
        recall_note
            .content
            .contains(&format!("ref \"r{}\"", tail_id.as_i64()))
    );
    assert!(
        !recall_note
            .content
            .contains(&format!("ref \"r{}\"", recall_row.0.as_i64()))
    );
    assert_eq!(
        checkpoint_index(recall_note_request).as_bytes(),
        checkpoint_before_reload.as_bytes()
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path("counter")).unwrap(),
        "x"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path("tail-counter")).unwrap(),
        "y"
    );
    resumed.shutdown().await;
}

#[tokio::test]
async fn recalling_a_partial_file_result_does_not_authorize_overwrite() {
    let workspace = Workspace::new();
    let file = "file.txt";
    let original = (0..80)
        .map(|index| format!("FILE_SENTINEL_{index:03}_{}\n", "x".repeat(180)))
        .collect::<String>();
    workspace.write(file, original.as_bytes());
    let mut harness = Harness::plain(&workspace).await;

    let read = harness
        .call(vec![(
            "read_file",
            json!({
                "absolute_path": workspace.path(file),
                "start_line": 1,
                "end_line": 12,
            }),
        )])
        .await;
    assert_eq!(read.len(), 1);
    assert!(read[0].contains("FILE_SENTINEL_000"));
    let (id, stored_text) = tool_result(&harness.history, SESSION, "FILE_SENTINEL_000").await;
    let recalled = harness
        .call(vec![(
            "recall_result",
            json!({ "ref": format!("r{}", id.as_i64()) }),
        )])
        .await;
    assert_eq!(recalled.len(), 1);
    assert_recalled_payload(
        &recalled[0],
        &format!("r{}", id.as_i64()),
        "read_file",
        &stored_text,
    );

    let mut registry = crate::tools::build_registry();
    crate::tools::recall_result::register(&mut registry, Arc::clone(&harness.history));
    let recall_context = workspace.context();
    let direct = registry
        .get("recall_result")
        .unwrap()
        .execute_invocation(
            &json!({ "ref": format!("r{}", id.as_i64()) }).to_string(),
            &recall_context,
            ExecutionGrant::sandboxed(),
            &ToolInvocation {
                occurrence: Some(ToolCallOccurrence {
                    parent_session_id: SESSION.to_string(),
                    issuing_message_id: MessageId::from(1),
                    call_id: ToolCallId::from("metadata-check"),
                }),
                ..ToolInvocation::default()
            },
        )
        .await
        .unwrap();
    assert!(direct.metadata.is_none());
    assert!(direct.files.is_empty());
    assert!(
        recall_context
            .previous_read(&workspace.path(file))
            .is_none()
    );

    let write = harness
        .call(vec![(
            "write_file",
            json!({
                "absolute_path": workspace.path(file),
                "content": "overwritten",
                "mode": "overwrite",
            }),
        )])
        .await;
    assert_eq!(write.len(), 1);
    assert!(
        write[0].contains("write_file overwrite refused"),
        "{}",
        write[0]
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path(file)).unwrap(),
        original
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn agent_without_recall_result_gets_no_reference_or_repeat_advice() {
    let workspace = Workspace::new();
    let history = Arc::new(History::in_memory().await.unwrap());
    let agent = Arc::new(crate::agent::AgentSpec {
        name: "no-recall".to_string(),
        provider: "script".to_string(),
        system_prompt: "Test agent.".to_string(),
        tools: crate::agent::ToolFilter::subset(["bash"]).unwrap(),
        budget: crate::agent::PromptTurnBudget::default(),
        max_history_bytes: Some(4 * 1024),
    });
    let context = workspace.context();
    context.policy().set_approval(ApprovalPolicy::AutoApprove);
    let mut harness = Harness::with_agent(
        history,
        context,
        workspace.snapshot(&InstructionsConfig::default()),
        agent,
        CompactionMode::Trim,
    )
    .await;
    let content = bash_result("UNAVAILABLE_RECALL_SENTINEL_", 5000);
    let command = format!("printf '%s' '{content}'");
    harness
        .call(vec![("bash", json!({ "command": command }))])
        .await;

    let id = tool_result(&harness.history, SESSION, "UNAVAILABLE_RECALL_SENTINEL_")
        .await
        .0;
    harness
        .history
        .save_checkpoint(SESSION, id, "A command ran in this session.")
        .await
        .unwrap();
    harness.turn(vec![Step::Text]).await;
    assert!(harness.requests().iter().all(|request| {
        request.iter().all(|message| {
            !message
                .content
                .contains("Earlier tool results that recall_result")
        })
    }));

    let request = harness
        .requests()
        .into_iter()
        .find(|request| {
            request
                .iter()
                .any(|message| message.content.contains("cleared to fit"))
        })
        .expect("the result is trimmed");
    let note = request
        .iter()
        .find(|message| message.content.contains("cleared to fit"))
        .unwrap();
    assert!(!note.content.contains("recall_result"), "{}", note.content);
    assert!(!note.content.contains("ref \"r"), "{}", note.content);
    assert!(
        !note.content.to_lowercase().contains("re-run"),
        "{}",
        note.content
    );
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn trimmed_mcp_result_is_recalled_exactly_and_marked_untrusted_after_one_call() {
    let fixture = crate::mcp_fixture::McpFixture::new();
    let text = bash_result("MCP_RECALL_SENTINEL_", 4000);
    fixture.answer(
        "docs",
        "result",
        &json!({ "content": [{ "type": "text", "text": text }] }),
    );
    let workspace = Workspace::new();
    let input = crate::mcp_fixture::runtime_input(&fixture.entry("docs", "", ""));
    let mut mcp = crate::mcp::McpRuntime::start(input, &workspace.root).await;
    let history = Arc::new(History::in_memory().await.unwrap());
    let context = ExecutionContext::with_policy(
        workspace.root.clone(),
        ExecutionPolicy::new(Duration::from_secs(10), 16 * 1024, Vec::new()).unwrap(),
    )
    .with_protected_roots(vec![workspace.path("protected")]);
    let mut harness = RunnerHarness::with_mcp(
        "mcp-recall-session",
        Arc::clone(&history),
        context,
        4 * 1024,
        &mut mcp,
    )
    .await;

    harness.provider.calls(vec![("mcp__docs__docs", json!({}))]);
    harness.provider.text();
    harness.turn().await;
    let (id, stored_text) =
        tool_result(&history, "mcp-recall-session", "MCP_RECALL_SENTINEL_").await;
    assert!(stored_text.starts_with("<untrusted_external_content source=\"mcp:docs:docs\">\n"));
    let requests = harness.requests();
    let note = requests
        .iter()
        .flat_map(|request| request.iter())
        .find(|message| message.content.contains("cleared to fit"))
        .expect("the MCP result is trimmed in the next request");
    assert!(note.content.contains(&format!("ref \"r{}\"", id.as_i64())));

    harness.provider.calls(vec![(
        "recall_result",
        json!({ "ref": format!("r{}", id.as_i64()) }),
    )]);
    harness.provider.text();
    harness.turn().await;
    let (recalled_id, recalled_text) =
        tool_result(&history, "mcp-recall-session", "Stored result r").await;
    assert_ne!(recalled_id, id);
    assert_recalled_external_payload(
        &recalled_text,
        &format!("r{}", id.as_i64()),
        "mcp__docs__docs",
        "mcp:docs:docs",
        &stored_text,
    );
    assert!(recalled_text.contains("<untrusted_external_content source=\"mcp:docs:docs\">\n"));
    assert_eq!(fixture.calls("docs").len(), 1);

    harness.shutdown().await;
    mcp.manager.shutdown().await;
}

#[tokio::test]
async fn parent_and_child_cannot_recall_each_others_session_results() {
    const PARENT_TEXT: &str = "PARENT_FOREIGN_SENTINEL";
    const CHILD_TEXT: &str = "CHILD_FOREIGN_SENTINEL";
    const PARENT_SESSION: &str = "parent-recall-session";

    let workspace = Workspace::new();
    let history = Arc::new(History::in_memory().await.unwrap());
    history
        .register_session(PARENT_SESSION, &WorkspaceKey::new(&workspace.root))
        .await
        .unwrap();
    let child_session = Arc::new(Mutex::new(None));
    let factory = Arc::new(RecallChildFactory::new(
        Arc::clone(&history),
        workspace.root.clone(),
        Arc::clone(&child_session),
    ));
    let supervisor =
        crate::agent::subagent::SubagentSupervisor::new(Arc::clone(&history), factory).unwrap();

    let parent_provider = Arc::new(ScriptedProvider::new("parent-recall-script"));
    let mut providers: crate::providers::LlmProviderRegistry = crate::registry::Registry::new();
    providers.register(parent_provider.name(), parent_provider.clone());
    let mut tools = crate::tools::build_registry();
    crate::tools::recall_result::register(&mut tools, Arc::clone(&history));
    crate::tools::subagent::register_tools(
        &mut tools,
        supervisor.host(),
        DelegationCapability::operation_only(),
    );
    let parent_agent = Arc::new(crate::agent::AgentSpec {
        name: "parent".to_string(),
        provider: parent_provider.name().to_string(),
        system_prompt: "Parent recall scope test agent.".to_string(),
        tools: crate::agent::ToolFilter::subset(["bash", "delegate", "recall_result"]).unwrap(),
        budget: crate::agent::PromptTurnBudget::default(),
        max_history_bytes: None,
    });
    let context = workspace.context();
    context.policy().set_approval(ApprovalPolicy::AutoApprove);
    let mut parent = RunnerHarness::with_agent(RunnerSetup {
        session: PARENT_SESSION,
        history: Arc::clone(&history),
        context,
        agent: parent_agent,
        tools,
        provider: Arc::clone(&parent_provider),
        compaction: CompactionMode::Trim,
        mcp: None,
    })
    .await;
    parent
        .runner
        .install_subagent_runtime(Arc::new(supervisor.clone()))
        .unwrap();

    parent_provider.calls(vec![(
        "bash",
        json!({ "command": format!("printf '%s' '{PARENT_TEXT}'") }),
    )]);
    parent_provider.text();
    parent.turn().await;
    let (parent_id, parent_result) = tool_result(&history, PARENT_SESSION, PARENT_TEXT).await;
    assert!(parent_result.contains(PARENT_TEXT));

    parent_provider.calls(vec![(
        "delegate",
        json!({
            "agent": "worker",
            "prompt": format!("Try recall_result with ref r{} and make a child result.", parent_id.as_i64()),
        }),
    )]);
    parent_provider.text();
    parent.turn().await;

    let parent_entries = history.load_entries(PARENT_SESSION).await.unwrap();
    let child_session = child_session
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| panic!("the supervisor did not start a child: {parent_entries:?}"));
    let (child_id, child_result) = tool_result(&history, &child_session, CHILD_TEXT).await;
    assert!(child_result.contains(CHILD_TEXT));
    let (_, child_error) =
        tool_result(&history, &child_session, "no such result in this session").await;
    assert_eq!(
        child_error,
        "tool execution failed: no such result in this session"
    );

    parent_provider.calls(vec![(
        "recall_result",
        json!({ "ref": format!("r{}", child_id.as_i64()) }),
    )]);
    parent_provider.text();
    parent.turn().await;
    let (_, parent_error) =
        tool_result(&history, PARENT_SESSION, "no such result in this session").await;
    assert_eq!(
        parent_error,
        "tool execution failed: no such result in this session"
    );

    let parent_entries = history.load_entries(PARENT_SESSION).await.unwrap();
    let child_entries = history.load_entries(&child_session).await.unwrap();
    assert!(!format!("{parent_entries:?}").contains(CHILD_TEXT));
    assert!(!format!("{child_entries:?}").contains(PARENT_TEXT));
    let parent_requests = parent.requests();
    assert!(!format!("{parent_requests:?}").contains(CHILD_TEXT));
    let child_requests = parent_provider.requests();
    assert!(!format!("{child_requests:?}").contains(CHILD_TEXT));

    parent.shutdown().await;
}

#[tokio::test]
async fn checkpoint_reference_index_is_computed_after_summary_and_stable_after_reload() {
    const SESSION: &str = "summary-recall-session";
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("history.sqlite");
    let workspace = Workspace::new();
    let history = Arc::new(History::connect(&database).await.unwrap());
    let context = ExecutionContext::with_policy(
        workspace.root.clone(),
        ExecutionPolicy::new(Duration::from_secs(10), 32 * 1024, Vec::new()).unwrap(),
    )
    .with_protected_roots(vec![workspace.path("protected")]);
    context.policy().set_approval(ApprovalPolicy::AutoApprove);
    let provider = Arc::new(ScriptedProvider::new("summary-recall-script"));
    let mut tools = crate::tools::build_registry();
    crate::tools::recall_result::register(&mut tools, Arc::clone(&history));
    let agent = Arc::new(crate::agent::AgentSpec {
        name: "summary-recall".to_string(),
        provider: provider.name().to_string(),
        system_prompt: "Checkpoint recall test agent.".to_string(),
        tools: crate::agent::ToolFilter::All,
        budget: crate::agent::PromptTurnBudget::default(),
        max_history_bytes: Some(48 * 1024),
    });
    let mut harness = RunnerHarness::with_agent(RunnerSetup {
        session: SESSION,
        history: Arc::clone(&history),
        context,
        agent,
        tools,
        provider: Arc::clone(&provider),
        compaction: CompactionMode::Summarize,
        mcp: None,
    })
    .await;

    for index in 0..6 {
        let body = bash_result(&format!("SUMMARY_RESULT_{index}_"), 14_000);
        provider.calls(vec![(
            "bash",
            json!({ "command": format!("printf '%s' '{body}'") }),
        )]);
        provider.text();
        harness.turn().await;
        if !provider.summarizer_requests().is_empty() {
            break;
        }
    }

    let summarizer_requests = provider.summarizer_requests();
    assert!(!summarizer_requests.is_empty(), "the fixture must compact");
    assert!(summarizer_requests.iter().all(|request| {
        request.iter().all(|message| {
            !message
                .content
                .contains("Earlier tool results that recall_result")
        })
    }));
    let covered = history.load_compacted(SESSION).await.unwrap().covered;
    let normal_requests = harness.requests();
    let checkpoint_before_reload = normal_requests
        .iter()
        .find_map(|request| {
            request
                .iter()
                .any(|message| {
                    message
                        .content
                        .contains("Earlier tool results that recall_result")
                })
                .then(|| checkpoint_index(request))
        })
        .expect("the assembled checkpoint lists its covered results");
    let covered_results: Vec<MessageId> = covered
        .iter()
        .filter_map(|identified| match &identified.entry {
            HistoryEntry::Message(message)
                if message.role == Role::Tool && message.content.len() >= 512 =>
            {
                Some(identified.id)
            }
            _ => None,
        })
        .collect();
    assert!(!covered_results.is_empty());
    for id in covered_results {
        assert!(
            checkpoint_before_reload.contains(&format!("ref \"r{}\"", id.as_i64())),
            "{checkpoint_before_reload}"
        );
    }
    harness.shutdown().await;

    let resumed_history = Arc::new(History::connect(&database).await.unwrap());
    let resumed_provider = Arc::new(ScriptedProvider::new("summary-reload-script"));
    let mut resumed_tools = crate::tools::build_registry();
    crate::tools::recall_result::register(&mut resumed_tools, Arc::clone(&resumed_history));
    let resumed_agent = Arc::new(crate::agent::AgentSpec {
        name: "summary-recall".to_string(),
        provider: resumed_provider.name().to_string(),
        system_prompt: "Checkpoint recall test agent.".to_string(),
        tools: crate::agent::ToolFilter::All,
        budget: crate::agent::PromptTurnBudget::default(),
        max_history_bytes: Some(48 * 1024),
    });
    let resumed_context = ExecutionContext::with_policy(
        workspace.root.clone(),
        ExecutionPolicy::new(Duration::from_secs(10), 32 * 1024, Vec::new()).unwrap(),
    )
    .with_protected_roots(vec![workspace.path("protected")]);
    let mut resumed = RunnerHarness::with_agent(RunnerSetup {
        session: SESSION,
        history: Arc::clone(&resumed_history),
        context: resumed_context,
        agent: resumed_agent,
        tools: resumed_tools,
        provider: Arc::clone(&resumed_provider),
        compaction: CompactionMode::Trim,
        mcp: None,
    })
    .await;
    resumed_provider.text();
    resumed.turn().await;
    let checkpoint_after_reload = checkpoint_index(resumed.requests().first().unwrap());
    assert_eq!(
        checkpoint_before_reload.as_bytes(),
        checkpoint_after_reload.as_bytes()
    );
    resumed.shutdown().await;
}
