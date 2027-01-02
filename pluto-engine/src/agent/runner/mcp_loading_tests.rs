use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_stream::stream;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc};

use super::AgentRunner;
use crate::agent::{
    AgentEvent, AgentSelection, AgentSpec, ApprovalDecision, PromptTurnBudget, ToolFilter,
};
use crate::history::{History, Message, Role};
use crate::mcp::{
    McpCallResult, McpConfig, McpConnection, McpError, McpResultBlock, McpRuntime, McpRuntimeInput,
    McpServerSession, McpServerSource, McpSession, McpToolList, McpToolLoading,
    McpToolLoadingDecision, McpToolSpec, McpTransportKind,
};
use crate::providers::{
    LlmProvider, LlmProviderRegistry, LlmRequestOptions, StopReason, StreamEvent, TokenStream,
    ToolCall, ToolCallArgs, ToolCallId,
};
use crate::registry::Named;
use crate::store::{HistoryStore as _, WorkspaceKey};
use crate::tools::{ExecutionContext, ExecutionPolicy};

const SESSION: &str = "mcp-loading-runner-test";

#[derive(Debug, Default)]
struct FixtureConnection {
    calls: Mutex<Vec<(String, Map<String, Value>)>>,
}

#[async_trait::async_trait]
impl McpConnection for FixtureConnection {
    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> std::result::Result<McpCallResult, McpError> {
        self.calls
            .lock()
            .unwrap()
            .push((name.to_string(), arguments));
        Ok(McpCallResult {
            is_error: false,
            blocks: vec![McpResultBlock::Text("fixture result".to_string())],
        })
    }

    fn is_closed(&self) -> bool {
        false
    }

    fn last_connect_failed(&self) -> bool {
        false
    }

    async fn close(&self) {}
}

#[derive(Debug, Clone)]
enum ModelStep {
    Calls(Vec<ToolCall>),
    CallsThenHang {
        calls: Vec<ToolCall>,
        progressed: Arc<Notify>,
    },
    Text,
}

#[derive(Debug, Clone)]
struct Request {
    history: Vec<Message>,
    tools: Vec<Value>,
}

#[derive(Debug)]
struct ScriptedProvider {
    steps: Mutex<VecDeque<ModelStep>>,
    requests: Mutex<Vec<Request>>,
}

impl Named for ScriptedProvider {
    fn name(&self) -> &'static str {
        "mcp-loading-script"
    }
}

#[async_trait::async_trait]
impl LlmProvider for ScriptedProvider {
    async fn stream(
        &self,
        history: &[Message],
        tools: &[Value],
        _options: LlmRequestOptions,
    ) -> crate::providers::Result<TokenStream> {
        self.requests.lock().unwrap().push(Request {
            history: history.to_vec(),
            tools: tools.to_vec(),
        });
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("the test queued a model step for every request");
        let events = match step {
            ModelStep::Calls(calls) => vec![
                Ok(StreamEvent::ToolCalls(calls)),
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::ToolCalls,
                    usage: None,
                }),
            ],
            ModelStep::CallsThenHang { calls, progressed } => {
                return Ok(Box::pin(stream! {
                    yield Ok(StreamEvent::ToolCalls(calls));
                    progressed.notify_one();
                    std::future::pending::<()>().await;
                }));
            }
            ModelStep::Text => vec![
                Ok(StreamEvent::TextChunk("finished".to_string())),
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }),
            ],
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct RunResult {
    requests: Vec<Request>,
    stored: Vec<Message>,
    approvals: Vec<crate::agent::ApprovalCall>,
    connection: Arc<FixtureConnection>,
    admin_connection: Arc<FixtureConnection>,
    decision: McpToolLoadingDecision,
}

async fn run(loading: McpToolLoading, steps: Vec<ModelStep>) -> RunResult {
    run_with_options(loading, steps, ApprovalDecision::AllowOnce, ToolFilter::All).await
}

async fn run_with_decision(
    loading: McpToolLoading,
    steps: Vec<ModelStep>,
    approval_decision: ApprovalDecision,
) -> RunResult {
    run_with_options(loading, steps, approval_decision, ToolFilter::All).await
}

async fn run_with_filter(
    loading: McpToolLoading,
    steps: Vec<ModelStep>,
    filter: ToolFilter,
) -> RunResult {
    run_with_options(loading, steps, ApprovalDecision::AllowOnce, filter).await
}

async fn run_with_options(
    loading: McpToolLoading,
    steps: Vec<ModelStep>,
    approval_decision: ApprovalDecision,
    filter: ToolFilter,
) -> RunResult {
    let cancel_after_call = steps.iter().find_map(|step| match step {
        ModelStep::CallsThenHang { progressed, .. } => Some(Arc::clone(progressed)),
        ModelStep::Calls(_) | ModelStep::Text => None,
    });
    let directory = tempfile::tempdir().unwrap();
    let history = Arc::new(History::in_memory().await.unwrap());
    history
        .register_session(SESSION, &WorkspaceKey::new(directory.path()))
        .await
        .unwrap();
    let policy = ExecutionPolicy::new(Duration::from_secs(5), 32 * 1024, Vec::new()).unwrap();
    let context = ExecutionContext::with_policy(directory.path().to_path_buf(), policy);
    let mut config = McpConfig::default();
    config.tool_loading = loading;
    let mut mcp = McpRuntime::start(McpRuntimeInput::from(&config), directory.path()).await;
    let connection = Arc::new(FixtureConnection::default());
    let admin_connection = Arc::new(FixtureConnection::default());
    mcp.servers.push(McpServerSession {
        key: "docs".parse().unwrap(),
        source: McpServerSource::GlobalConfig,
        transport: McpTransportKind::Stdio,
        session: McpSession {
            connection: connection.clone(),
            tools: McpToolList {
                tools: vec![McpToolSpec::named("lookup", "Find a document by path")],
                failures: Vec::new(),
                partial: None,
            },
        },
        registered: 0,
    });
    mcp.servers.push(McpServerSession {
        key: "admin".parse().unwrap(),
        source: McpServerSource::GlobalConfig,
        transport: McpTransportKind::Stdio,
        session: McpSession {
            connection: admin_connection.clone(),
            tools: McpToolList {
                tools: vec![McpToolSpec::named("lookup", "Find a protected document")],
                failures: Vec::new(),
                partial: None,
            },
        },
        registered: 0,
    });

    let provider = Arc::new(ScriptedProvider {
        steps: Mutex::new(VecDeque::from(steps)),
        requests: Mutex::default(),
    });
    let mut providers: LlmProviderRegistry = crate::registry::Registry::new();
    providers.register(provider.name(), provider.clone());
    providers.register("mcp-loading-other-model", provider.clone());
    let (event_tx, mut events) = mpsc::channel(128);
    let (input_tx, input_rx) = mpsc::channel(128);
    let spec = Arc::new(AgentSpec {
        name: "mcp-loading-test".to_string(),
        provider: provider.name().to_string(),
        system_prompt: "MCP loading test agent.".to_string(),
        tools: filter.clone(),
        budget: PromptTurnBudget::default(),
        max_history_bytes: None,
    });
    let resolver_filter = filter;
    let resolver: super::SpecResolver = Arc::new(move |selection: &AgentSelection| {
        Ok(Arc::new(AgentSpec {
            name: selection.agent.clone(),
            provider: selection.model.clone(),
            system_prompt: "MCP loading test agent.".to_string(),
            tools: resolver_filter.clone(),
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        }))
    });
    let runner = Arc::new(
        AgentRunner::new(
            Arc::clone(&history),
            providers,
            crate::tools::build_registry(),
            context,
            event_tx,
            input_tx,
            spec,
        )
        .with_mcp_tools(&mut mcp)
        .with_spec_resolver(resolver),
    );
    let decision = mcp.tool_loading_decision();
    runner.set_model("mcp-loading-other-model").await.unwrap();
    let running_runner = Arc::clone(&runner);
    let running = tokio::spawn(async move { running_runner.run_loop(SESSION, input_rx).await });
    runner
        .prompt("run the MCP fixture".to_string())
        .await
        .unwrap();

    let mut approvals = Vec::new();
    let mut cancel_sent = false;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = if let Some(progressed) = &cancel_after_call {
                tokio::select! {
                    event = events.recv() => event.expect("runner event channel stays open"),
                    _ = progressed.notified(), if !cancel_sent => {
                        runner.cancel().await.unwrap();
                        cancel_sent = true;
                        continue;
                    }
                }
            } else {
                events
                    .recv()
                    .await
                    .expect("runner event channel stays open")
            };
            match event {
                AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id,
                    calls,
                } => {
                    approvals.extend(calls);
                    runner
                        .resolve_approval(issuing_message_id, request_id, approval_decision)
                        .await
                        .unwrap();
                }
                AgentEvent::PromptTurnComplete { .. } => break,
                AgentEvent::PromptTurnCancelled => break,
                AgentEvent::Error(error) => panic!("runner failed: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the model turn completes");

    let requests = provider.requests.lock().unwrap().clone();
    let stored = history.load_history(SESSION).await.unwrap();
    runner.shutdown().await.unwrap();
    running.await.unwrap().unwrap();
    mcp.manager.shutdown().await;
    RunResult {
        requests,
        stored,
        approvals,
        connection,
        admin_connection,
        decision,
    }
}

#[tokio::test]
async fn direct_and_helper_calls_share_the_real_user_denial() {
    let direct = run_with_decision(
        McpToolLoading::Direct,
        vec![
            ModelStep::Calls(vec![call(
                "denied-id",
                "mcp__docs__lookup",
                json!({ "path": "entry.md" }),
            )]),
            ModelStep::Text,
        ],
        ApprovalDecision::Deny,
    )
    .await;
    let helper = run_with_decision(
        McpToolLoading::OnDemand,
        vec![
            ModelStep::Calls(vec![call(
                "denied-id",
                "call_mcp_tool",
                json!({
                    "name": "mcp__docs__lookup",
                    "arguments": { "path": "entry.md" },
                }),
            )]),
            ModelStep::Text,
        ],
        ApprovalDecision::Deny,
    )
    .await;

    for result in [&direct, &helper] {
        let [approval] = result.approvals.as_slice() else {
            panic!("expected one MCP approval: {:?}", result.approvals);
        };
        assert_eq!(approval.id, "denied-id");
        assert_eq!(approval.name, "mcp__docs__lookup");
        assert_eq!(approval.mcp_tool().unwrap().tool, "lookup");
        assert!(result.connection.calls.lock().unwrap().is_empty());
        assert!(result.stored.iter().any(|message| {
            message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some("denied-id")
                && message.content.contains("user denied")
        }));
    }
}

#[tokio::test]
async fn wrapper_names_cannot_reach_native_tools_and_fail_without_ending_the_turn() {
    for (name, arguments) in [
        ("bash", json!({ "command": "printf SHOULD_NOT_RUN" })),
        (
            "write_file",
            json!({
                "absolute_path": "mcp-loading-wrapper-target.txt",
                "content": "SHOULD_NOT_RUN",
            }),
        ),
        ("call_mcp_tool", json!({})),
        ("find_mcp_tools", json!({ "query": "document" })),
        ("mcp__missing__lookup", json!({})),
    ] {
        let result = run(
            McpToolLoading::OnDemand,
            vec![
                ModelStep::Calls(vec![call(
                    "wrapper-id",
                    "call_mcp_tool",
                    json!({ "name": name, "arguments": arguments }),
                )]),
                ModelStep::Text,
            ],
        )
        .await;
        assert_eq!(result.requests.len(), 2, "{name}");
        assert!(result.approvals.is_empty(), "{name}");
        assert!(result.connection.calls.lock().unwrap().is_empty(), "{name}");
        assert!(
            result.admin_connection.calls.lock().unwrap().is_empty(),
            "{name}"
        );
        let stored_call = result
            .stored
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .find(|call| call.id.as_str() == "wrapper-id")
            .unwrap();
        assert_eq!(stored_call.name, "call_mcp_tool", "{name}");
        let tool_result = result
            .stored
            .iter()
            .find(|message| {
                message.role == Role::Tool && message.tool_call_id.as_deref() == Some("wrapper-id")
            })
            .unwrap();
        assert!(
            tool_result
                .content
                .contains("there is no such MCP tool, or this agent may not call it"),
            "{name}: {}",
            tool_result.content
        );
    }
}

#[tokio::test]
async fn filtered_agent_sees_and_searches_only_admitted_mcp_tools() {
    let filter = ToolFilter::subset(["mcp__docs__lookup"]).unwrap();
    let filtered = run_with_filter(
        McpToolLoading::OnDemand,
        vec![
            ModelStep::Calls(vec![call(
                "filtered-search-id",
                "find_mcp_tools",
                json!({ "query": "document" }),
            )]),
            ModelStep::Calls(vec![call(
                "filtered-id",
                "call_mcp_tool",
                json!({
                    "name": "mcp__admin__lookup",
                    "arguments": { "path": "secret.md" },
                }),
            )]),
            ModelStep::Text,
        ],
        filter,
    )
    .await;
    assert!(system_message(&filtered.requests[0]).contains("mcp__docs__lookup"));
    assert!(!system_message(&filtered.requests[0]).contains("mcp__admin__lookup"));
    let search_result = filtered.requests[1]
        .history
        .iter()
        .find(|message| {
            message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some("filtered-search-id")
        })
        .unwrap();
    assert!(search_result.content.contains("mcp__docs__lookup"));
    assert!(!search_result.content.contains("mcp__admin__lookup"));
    assert_eq!(filtered.approvals.len(), 0);
    assert!(filtered.connection.calls.lock().unwrap().is_empty());
    assert!(filtered.admin_connection.calls.lock().unwrap().is_empty());
    let helper_names: Vec<_> = filtered.requests[0]
        .tools
        .iter()
        .filter_map(|schema| schema["function"]["name"].as_str())
        .collect();
    assert!(helper_names.contains(&"find_mcp_tools"));
    assert!(helper_names.contains(&"call_mcp_tool"));
    assert!(filtered.stored.iter().any(|message| {
        message.role == Role::Tool
            && message.tool_call_id.as_deref() == Some("filtered-id")
            && message
                .content
                .contains("there is no such MCP tool, or this agent may not call it")
    }));

    let no_mcp = run_with_filter(
        McpToolLoading::OnDemand,
        vec![ModelStep::Text],
        ToolFilter::subset(["read_file"]).unwrap(),
    )
    .await;
    assert!(!system_message(&no_mcp.requests[0]).contains("MCP tool definitions"));
    assert!(!system_message(&no_mcp.requests[0]).contains("mcp__docs__lookup"));
    let names: Vec<_> = no_mcp.requests[0]
        .tools
        .iter()
        .filter_map(|schema| schema["function"]["name"].as_str())
        .collect();
    assert!(!names.contains(&"find_mcp_tools"));
    assert!(!names.contains(&"call_mcp_tool"));
    assert!(!names.contains(&"mcp__docs__lookup"));
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: ToolCallId::from(id),
        name: name.to_string(),
        args: ToolCallArgs::from(arguments.to_string()),
    }
}

fn system_message(request: &Request) -> &str {
    request
        .history
        .iter()
        .find(|message| message.role == Role::System)
        .expect("request includes the system message")
        .content
        .as_str()
}

#[tokio::test]
async fn on_demand_search_call_and_result_use_the_real_tool_after_approval() {
    let result = run(
        McpToolLoading::OnDemand,
        vec![
            ModelStep::Calls(vec![call(
                "search-id",
                "find_mcp_tools",
                json!({ "query": "document" }),
            )]),
            ModelStep::Calls(vec![
                call(
                    "real-id",
                    "call_mcp_tool",
                    json!({
                        "name": "mcp__docs__lookup",
                        "arguments": { "path": "entry.md" },
                    }),
                ),
                call("native-id", "list_directory", json!({})),
            ]),
            ModelStep::Text,
        ],
    )
    .await;

    assert_eq!(result.decision, McpToolLoadingDecision::OnDemand);
    assert_eq!(result.requests.len(), 3);
    assert!(result.requests.windows(2).all(|pair| {
        pair[0].history.len() < pair[1].history.len()
            && pair[1].history.starts_with(&pair[0].history)
    }));
    assert!(result.requests.iter().all(|request| {
        request.tools == result.requests[0].tools
            && system_message(request) == system_message(&result.requests[0])
    }));
    assert!(system_message(&result.requests[0]).contains("mcp__docs__lookup"));
    assert!(system_message(&result.requests[0]).contains("find_mcp_tools"));
    assert!(!system_message(&result.requests[0]).contains("Find a document"));

    let schema_names: Vec<_> = result.requests[0]
        .tools
        .iter()
        .filter_map(|schema| schema["function"]["name"].as_str())
        .collect();
    assert!(schema_names.contains(&"find_mcp_tools"));
    assert!(schema_names.contains(&"call_mcp_tool"));
    assert!(schema_names.contains(&"list_directory"));
    assert!(!schema_names.contains(&"mcp__docs__lookup"));
    let search_result = result.requests[1]
        .history
        .iter()
        .find(|message| {
            message.role == Role::Tool && message.tool_call_id.as_deref() == Some("search-id")
        })
        .expect("the search result is in the next request");
    assert!(
        search_result
            .content
            .contains("<untrusted_external_content source=\"mcp:docs:lookup\">")
    );
    assert!(search_result.content.contains("mcp__docs__lookup"));

    let [approval] = result.approvals.as_slice() else {
        panic!("expected one real MCP approval: {:?}", result.approvals);
    };
    assert_eq!(approval.id, "real-id");
    assert_eq!(approval.name, "mcp__docs__lookup");
    assert_eq!(
        approval
            .mcp_tool()
            .unwrap()
            .server
            .as_ref()
            .unwrap()
            .as_str(),
        "docs"
    );
    assert_eq!(approval.mcp_tool().unwrap().tool, "lookup");
    assert_eq!(
        serde_json::from_str::<Value>(&approval.args).unwrap(),
        json!({ "path": "entry.md" })
    );
    assert_eq!(
        *result.connection.calls.lock().unwrap(),
        [(
            "lookup".to_string(),
            json!({ "path": "entry.md" }).as_object().unwrap().clone()
        )]
    );

    let stored_call = result
        .stored
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .find(|call| call.id.as_str() == "real-id")
        .expect("rewritten MCP call is stored");
    assert_eq!(stored_call.name, "mcp__docs__lookup");
    assert_eq!(
        serde_json::from_str::<Value>(stored_call.args.raw()).unwrap(),
        json!({ "path": "entry.md" })
    );
    let request_calls: Vec<_> = result.requests[2]
        .history
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect();
    assert!(request_calls.windows(2).any(|pair| {
        pair == [
            ("real-id", "mcp__docs__lookup"),
            ("native-id", "list_directory"),
        ]
    }));
    let stored_order: Vec<_> = result
        .stored
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect();
    assert!(stored_order.windows(2).any(|pair| {
        pair == [
            ("real-id", "mcp__docs__lookup"),
            ("native-id", "list_directory"),
        ]
    }));
}

#[tokio::test]
async fn cancellation_after_tool_calls_preserves_incomplete_stream_storage_behavior() {
    let progressed = Arc::new(Notify::new());
    let result = run(
        McpToolLoading::OnDemand,
        vec![ModelStep::CallsThenHang {
            calls: vec![call(
                "cancelled-id",
                "call_mcp_tool",
                json!({
                    "name": "mcp__docs__lookup",
                    "arguments": { "path": "entry.md" },
                }),
            )],
            progressed,
        }],
    )
    .await;
    assert_eq!(result.requests.len(), 1);
    assert!(result.approvals.is_empty());
    assert!(result.connection.calls.lock().unwrap().is_empty());
    assert!(result.admin_connection.calls.lock().unwrap().is_empty());
    assert!(
        !result
            .stored
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .any(|call| call.id.as_str() == "cancelled-id")
    );
}

#[tokio::test]
async fn on_demand_accepts_a_real_mcp_name_from_the_system_message() {
    let result = run(
        McpToolLoading::OnDemand,
        vec![
            ModelStep::Calls(vec![call(
                "real-name-id",
                "mcp__docs__lookup",
                json!({ "path": "entry.md" }),
            )]),
            ModelStep::Text,
        ],
    )
    .await;

    assert_eq!(result.decision, McpToolLoadingDecision::OnDemand);
    assert!(system_message(&result.requests[0]).contains(": mcp__docs__lookup"));
    assert!(
        !result.requests[0]
            .tools
            .iter()
            .any(|schema| schema["function"]["name"] == "mcp__docs__lookup")
    );
    let [approval] = result.approvals.as_slice() else {
        panic!("expected one approval for the real MCP name");
    };
    assert_eq!(approval.id, "real-name-id");
    assert_eq!(approval.name, "mcp__docs__lookup");
    assert_eq!(
        *result.connection.calls.lock().unwrap(),
        [(
            "lookup".to_string(),
            json!({ "path": "entry.md" }).as_object().unwrap().clone()
        )]
    );
    let stored_call = result
        .stored
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .find(|call| call.id.as_str() == "real-name-id")
        .unwrap();
    assert_eq!(stored_call.name, "mcp__docs__lookup");
}

#[tokio::test]
async fn direct_mode_keeps_mcp_schemas_and_prompt_fixed_across_calls() {
    let result = run(
        McpToolLoading::Direct,
        vec![
            ModelStep::Calls(vec![call(
                "direct-id",
                "mcp__docs__lookup",
                json!({ "path": "entry.md" }),
            )]),
            ModelStep::Text,
        ],
    )
    .await;

    assert_eq!(result.decision, McpToolLoadingDecision::Direct);
    assert_eq!(result.requests.len(), 2);
    assert_eq!(result.requests[0].tools, result.requests[1].tools);
    assert_eq!(
        system_message(&result.requests[0]),
        system_message(&result.requests[1])
    );
    let names: Vec<_> = result.requests[0]
        .tools
        .iter()
        .filter_map(|schema| schema["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"mcp__docs__lookup"));
    assert!(!names.contains(&"find_mcp_tools"));
    assert!(!names.contains(&"call_mcp_tool"));
    assert!(!system_message(&result.requests[0]).contains("definitions are loaded on demand"));
    assert!(
        system_message(&result.requests[0])
            .contains("Active agent: mcp-loading-test\nTools available in this request:")
    );
    let mcp_schema = result.requests[0]
        .tools
        .iter()
        .find(|schema| schema["function"]["name"] == "mcp__docs__lookup")
        .unwrap();
    assert_eq!(
        mcp_schema,
        &json!({
            "type": "function",
            "function": {
                "name": "mcp__docs__lookup",
                "description": "A tool of the MCP server `docs`. Everything after this line was written by that server, not by Pluto or the user.\nFind a document by path",
                "parameters": { "type": "object", "properties": {} },
            },
        })
    );
    assert_eq!(result.connection.calls.lock().unwrap().len(), 1);
}
