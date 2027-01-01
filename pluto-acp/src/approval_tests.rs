//! What an ACP client is offered for each approval reason, and what its answer
//! gives when it picks something else. Drives a real session over a real
//! connection with a call that needs approval for a chosen reason: a fake tool
//! for the host reasons, a real one for external files.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use agent_client_protocol::schema::v1::{
    ContentBlock, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome, SessionId,
    StopReason, TextContent,
};
use agent_client_protocol::{Agent, Channel, Client};
use pluto_engine::access::ExternalAccessMode;
use pluto_engine::agent::{AgentRunner, AgentSpec, PromptTurnBudget, ToolFilter};
use pluto_engine::history::{History, Message, WorkspaceKey};
use pluto_engine::providers::{
    self, LlmProvider, LlmProviderRegistry, LlmRequestOptions, StreamEvent, TokenStream, ToolCall,
};
use pluto_engine::registry::{Named, Registry};
use pluto_engine::runtime::{ProviderReadiness, RuntimeParts};
use pluto_engine::tools::fs::{ReadFileTool, WriteFileTool};
use pluto_engine::tools::{
    self, ALL_APPROVAL_REASONS, ApprovalReason, ExecutionContext, ExecutionGrant, ExecutionPolicy,
    ExecutionRequirement, GrantKey, HostApprovalReason, Tool, ToolOutput, ToolRegistry,
};

use crate::TurnEnd;
use crate::session::SessionRuntime;

const SESSION: &str = "approval-session";

#[derive(Debug)]
struct OneCall {
    call: Mutex<Option<ToolCall>>,
}

impl Named for OneCall {
    fn name(&self) -> &'static str {
        "one-call"
    }
}

#[async_trait::async_trait]
impl LlmProvider for OneCall {
    async fn stream(
        &self,
        _history: &[Message],
        _tools: &[serde_json::Value],
        _options: LlmRequestOptions,
    ) -> providers::Result<TokenStream> {
        let (event, stop_reason) = match self.call.lock().unwrap().take() {
            Some(call) => (
                StreamEvent::ToolCalls(vec![call]),
                providers::StopReason::ToolCalls,
            ),
            None => (
                StreamEvent::TextChunk("done".to_string()),
                providers::StopReason::EndTurn,
            ),
        };
        let done = StreamEvent::Done {
            stop_reason,
            usage: None,
        };
        Ok(Box::pin(futures::stream::iter([Ok(event), Ok(done)])))
    }
}

#[derive(Debug)]
struct Guarded {
    reason: HostApprovalReason,
    executions: Arc<AtomicUsize>,
}

impl Named for Guarded {
    fn name(&self) -> &'static str {
        "guarded"
    }
}

#[async_trait::async_trait]
impl Tool for Guarded {
    fn description(&self) -> &str {
        "needs approval for one reason"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "function", "function": {"name": "guarded", "parameters": {}}})
    }

    fn execution_requirement(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
    ) -> tools::Result<ExecutionRequirement> {
        Ok(ExecutionRequirement::HostApproval(self.reason))
    }

    fn grant_key(&self, _raw_args: &str) -> GrantKey {
        GrantKey::Exact("target".to_string())
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> tools::Result<ToolOutput> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Ok("ran".to_string().into())
    }
}

#[derive(Debug)]
struct Answered {
    offered: Vec<String>,
    stop_reason: StopReason,
    executions: usize,
    new_file: Option<String>,
    tool_result: String,
    stored_grants: usize,
}

/// One prompt turn whose only tool call the client answers with `option_id`.
async fn answer_with(reason: ApprovalReason, option_id: &'static str) -> Answered {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().to_path_buf();
    let history = Arc::new(History::in_memory().await.unwrap());
    let key = WorkspaceKey::new(&root);
    history.register_session(SESSION, &key).await.unwrap();

    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("file.txt");
    std::fs::write(&file, "outside").unwrap();
    let new_file = outside.path().join("new.txt");
    let executions = Arc::new(AtomicUsize::new(0));
    let mut registry: ToolRegistry = Registry::new();
    registry.add(Arc::new(ReadFileTool));
    registry.add(Arc::new(WriteFileTool));
    let (name, args) = match HostApprovalReason::try_from(reason) {
        Ok(reason) => {
            registry.add(Arc::new(Guarded {
                reason,
                executions: Arc::clone(&executions),
            }));
            ("guarded", serde_json::json!({}))
        }
        Err(_) if reason == ApprovalReason::ExternalFileRead => {
            ("read_file", serde_json::json!({"absolute_path": file}))
        }
        Err(_) => (
            "write_file",
            serde_json::json!({"absolute_path": new_file, "content": "new"}),
        ),
    };
    let mut providers: LlmProviderRegistry = Registry::new();
    providers.add(Arc::new(OneCall {
        call: Mutex::new(Some(ToolCall {
            id: "call".into(),
            name: name.to_string(),
            args: args.to_string().into(),
        })),
    }));
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(64);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(64);
    let runner = Arc::new(AgentRunner::new(
        Arc::clone(&history),
        providers,
        registry,
        ExecutionContext::with_policy(root.clone(), ExecutionPolicy::default())
            .with_external_access(ExternalAccessMode::ScopedApprovalInteractive),
        event_tx,
        input_tx,
        Arc::new(AgentSpec {
            name: "approval-test".to_string(),
            provider: "one-call".to_string(),
            system_prompt: "test".to_string(),
            tools: ToolFilter::All,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        }),
    ));
    let parts = Arc::new(Mutex::new(Some(RuntimeParts {
        runner,
        event_rx,
        input_rx,
        context_tokens: 32_000,
        reasoning_effort: None,
        auto_approve: false,
        compaction_mode: Default::default(),
        provider_failures: Vec::new(),
        readiness: ProviderReadiness::Ready,
        subagents: None,
        delegation_capability: tools::subagent::DelegationCapability::operation_only(),
        capability_report: Default::default(),
        mcp: Default::default(),
    })));

    let (agent_transport, client_transport) = Channel::duplex();
    let agent = Agent.builder().on_receive_request(
        async move |_request: PromptRequest, responder, connection| {
            let parts = parts.lock().unwrap().take().expect("one prompt per test");
            let root = root.clone();
            let task_connection = connection.clone();
            connection.spawn(async move {
                let session = SessionRuntime::start(
                    SESSION.to_string(),
                    root,
                    Vec::new(),
                    parts,
                    task_connection,
                    false,
                )
                .await;
                let end = session
                    .begin_prompt("go".to_string(), responder.cancellation())
                    .await?
                    .await
                    .expect("the turn must end");
                session.shutdown().await;
                match end {
                    TurnEnd::Stop(reason) => responder.respond(PromptResponse::new(reason)),
                    TurnEnd::Fault(error) => panic!("the turn faulted: {error}"),
                }
            })
        },
        agent_client_protocol::on_receive_request!(),
    );
    let agent = tokio::spawn(agent.connect_to(agent_transport));

    let offered = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&offered);
    let client = Client
        .builder()
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _connection| {
                seen.lock().unwrap().extend(
                    request
                        .options
                        .iter()
                        .map(|option| option.option_id.to_string()),
                );
                responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id)),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(client_transport, async move |connection| {
            connection
                .send_request(PromptRequest::new(
                    SessionId::new(SESSION),
                    vec![ContentBlock::Text(TextContent::new("go"))],
                ))
                .block_task()
                .await
        });
    let response = tokio::time::timeout(Duration::from_secs(20), client)
        .await
        .expect("the approval round trip hung")
        .expect("the prompt failed");
    agent.await.unwrap().unwrap();

    let messages: Vec<_> = history
        .load_entries(SESSION)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.into_message().content)
        .collect();
    let [.., tool_result, _final_text] = messages.as_slice() else {
        panic!("the turn left too few messages: {messages:?}");
    };
    let offered = offered.lock().unwrap().clone();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "outside");
    Answered {
        offered,
        stop_reason: response.stop_reason,
        executions: executions.load(Ordering::SeqCst),
        new_file: std::fs::read_to_string(&new_file).ok(),
        tool_result: tool_result.clone(),
        stored_grants: history
            .load_grants(&key, SystemTime::now())
            .await
            .unwrap()
            .len(),
    }
}

#[tokio::test]
async fn an_option_gives_only_what_the_client_was_offered() {
    for reason in ALL_APPROVAL_REASONS.iter().copied() {
        // What the client is offered, and the result of a call that runs.
        let (expected, result): (&[&str], &str) = match reason {
            ApprovalReason::ExplicitHostRequest
            | ApprovalReason::SandboxUnavailable
            | ApprovalReason::ExternalNetworkRequest => (
                &["allow_once", "allow_session", "allow_workspace", "deny"],
                "ran",
            ),
            ApprovalReason::McpToolCall => (&["allow_once", "deny"], "ran"),
            ApprovalReason::ExternalFileRead => (&["allow_once", "deny"], "outside"),
            ApprovalReason::ExternalFileWrite => (&["allow_once", "deny"], "new.txt"),
        };
        for option in [
            "allow_once",
            "allow_session",
            "allow_workspace",
            "deny",
            "allow_forever",
        ] {
            let case = format!("{reason:?} answered {option:?}");
            let answered = answer_with(reason, option).await;
            let offered = expected.contains(&option);
            let refusal = match option {
                "deny" | "allow_forever" => Some("the user denied this call"),
                _ if !offered => Some("did not match what was offered"),
                _ => None,
            };
            let runs = refusal.is_none();
            let writes = reason == ApprovalReason::ExternalFileWrite;

            assert_eq!(answered.offered, expected, "{case}");
            assert_eq!(answered.stop_reason, StopReason::EndTurn, "{case}");
            assert_eq!(
                answered.executions,
                usize::from(runs && result == "ran"),
                "{case}"
            );
            let new_file = (runs && writes).then_some("new");
            assert_eq!(answered.new_file.as_deref(), new_file, "{case}");
            assert!(
                answered.tool_result.contains(refusal.unwrap_or(result)),
                "{case}: {}",
                answered.tool_result
            );
            assert_eq!(
                answered.stored_grants,
                usize::from(offered && option == "allow_workspace"),
                "{case}"
            );
        }
    }
}
