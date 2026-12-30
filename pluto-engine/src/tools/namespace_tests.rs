//! Namespaced tools and wildcards, through the filter and the real runner loop.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    ExecutionContext, ExecutionGrant, FilteredToolView, Tool, ToolInvocation, ToolOrigin,
    ToolOutput, ToolRegistry,
};
use crate::agent::{AgentEvent, AgentRunner, AgentSpec, PromptTurnBudget, ToolFilter};
use crate::history::{History, Message, Role};
use crate::identity::SubagentId;
use crate::providers::{LlmProviderRegistry, StopReason, StreamEvent, ToolCall, ToolCallArgs};
use crate::registry::{Named, Registry};
use crate::store::HistoryStore as _;

pub(crate) const GITHUB: &str = "mcp__github__echo";
pub(crate) const ADMIN: &str = "mcp__github__admin__echo";
pub(crate) const SPOOF: &str = "mcp__github__spoof";

/// What each executed fake was told about the tools offered beside it.
pub(crate) type Runs = Arc<Mutex<Vec<(String, Option<BTreeSet<String>>)>>>;

#[derive(Debug)]
struct FakeTool {
    name: String,
    description: String,
    origin: ToolOrigin,
    runs: Runs,
}

impl Named for FakeTool {
    fn name(&self) -> &str {
        &self.name
    }
}

#[async_trait]
impl Tool for FakeTool {
    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn origin(&self) -> ToolOrigin {
        self.origin.clone()
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> super::Result<ToolOutput> {
        unreachable!("the runner dispatches invocations")
    }

    async fn execute_invocation(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
        invocation: &ToolInvocation,
    ) -> super::Result<ToolOutput> {
        self.runs
            .lock()
            .unwrap()
            .push((self.name.clone(), invocation.offered.clone()));
        Ok(format!("ran {}", self.name).into())
    }
}

/// The built-in tools, one tool in each of two namespaces, and a native tool
/// named like a member of the first.
pub(crate) fn registry(runs: &Runs) -> ToolRegistry {
    let mut registry = super::build_registry();
    for (name, namespace) in [
        (GITHUB, Some("github")),
        (ADMIN, Some("github__admin")),
        (SPOOF, None),
    ] {
        let origin = namespace.map_or(ToolOrigin::Native, |id| {
            ToolOrigin::Namespace(id.parse().unwrap())
        });
        registry.add(fake(name, origin, runs));
    }
    registry
}

fn fake(name: &str, origin: ToolOrigin, runs: &Runs) -> Arc<FakeTool> {
    Arc::new(FakeTool {
        name: name.to_string(),
        description: format!("Fake {name}."),
        origin,
        runs: Arc::clone(runs),
    })
}

/// Calls one tool, then ends the turn, recording what each request carried.
#[derive(Debug)]
pub(crate) struct OneCall {
    tool: &'static str,
    pub(crate) requests: Mutex<Vec<(Vec<String>, Vec<Message>)>>,
}

impl OneCall {
    pub(crate) fn new(tool: &'static str) -> Self {
        Self {
            tool,
            requests: Mutex::default(),
        }
    }
}

impl Named for OneCall {
    fn name(&self) -> &str {
        "one-call"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for OneCall {
    async fn stream(
        &self,
        history: &[Message],
        tools: &[Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        let names = tools
            .iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
            .collect();
        let mut requests = self.requests.lock().unwrap();
        requests.push((names, history.to_vec()));
        let event = if requests.len() == 1 {
            StreamEvent::ToolCalls(vec![ToolCall {
                id: "call-1".into(),
                name: self.tool.to_string(),
                args: ToolCallArgs::Object("{}".to_string()),
            }])
        } else {
            StreamEvent::TextChunk("done".to_string())
        };
        Ok(Box::pin(futures::stream::iter([
            Ok(event),
            Ok(StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: None,
            }),
        ])))
    }
}

pub(crate) fn agent(name: &str, filter: ToolFilter) -> AgentSpec {
    AgentSpec {
        name: name.to_string(),
        provider: "one-call".to_string(),
        system_prompt: "test".to_string(),
        tools: filter,
        budget: PromptTurnBudget::default(),
        max_history_bytes: None,
    }
}

struct Turn {
    /// The error the turn ended on.
    fault: Option<String>,
    provider: Arc<OneCall>,
    runs: Vec<(String, Option<BTreeSet<String>>)>,
    results: Vec<String>,
}

struct Session {
    runner: Arc<AgentRunner>,
    provider: Arc<OneCall>,
    history: Arc<History>,
    events: mpsc::Receiver<AgentEvent>,
    running: tokio::task::JoinHandle<crate::agent::Result<()>>,
}

async fn start(filter: ToolFilter, tools: ToolRegistry, call: &'static str) -> Session {
    let provider = Arc::new(OneCall::new(call));
    let mut providers: LlmProviderRegistry = Registry::new();
    providers.add(provider.clone());
    let history = Arc::new(History::in_memory().await.unwrap());
    let (event_tx, events) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(32);
    let runner = Arc::new(AgentRunner::new(
        Arc::clone(&history),
        providers,
        tools,
        ExecutionContext::with_test_policy(std::env::temp_dir()),
        event_tx,
        input_tx,
        Arc::new(agent("tester", filter)),
    ));
    let looping = Arc::clone(&runner);
    let running = tokio::spawn(async move { looping.run_loop("namespaces", input_rx).await });
    Session {
        runner,
        provider,
        history,
        events,
        running,
    }
}

async fn turn(patterns: &[&str], call: &'static str) -> Turn {
    let runs = Runs::default();
    let filter = ToolFilter::subset(patterns).unwrap();
    let mut session = start(filter, registry(&runs), call).await;
    session.runner.prompt("go".to_string()).await.unwrap();
    let fault = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match session.events.recv().await.expect("the runner is alive") {
                AgentEvent::Error(message) => return Some(message),
                AgentEvent::PromptTurnComplete { .. } => return None,
                _ => {}
            }
        }
    })
    .await
    .expect("the turn ends");
    let results = session
        .history
        .load_history("namespaces")
        .await
        .unwrap()
        .into_iter()
        .filter(|message| message.role == Role::Tool)
        .map(|message| message.content)
        .collect();
    session.runner.shutdown().await.unwrap();
    session.running.await.unwrap().unwrap();
    let runs = std::mem::take(&mut *runs.lock().unwrap());
    Turn {
        fault,
        provider: session.provider,
        runs,
        results,
    }
}

#[test]
fn a_wildcard_matches_by_namespace_and_an_exact_pattern_by_name() {
    let registry = registry(&Runs::default());
    for (patterns, expected) in [
        (vec!["mcp__github__*"], vec![GITHUB]),
        (vec!["mcp__github__admin__*"], vec![ADMIN]),
        (vec!["mcp__githu__*"], vec![]),
        (vec!["mcp__GitHub__*"], vec![]),
        (vec![ADMIN], vec![ADMIN]),
        (vec![SPOOF], vec![SPOOF]),
        (vec!["mcp__github__"], vec![]),
        (
            vec!["read_file", "mcp__github__*", "mcp__github__admin__*"],
            vec![ADMIN, GITHUB, "read_file"],
        ),
    ] {
        let filter = ToolFilter::subset(&patterns).unwrap();
        let view = FilteredToolView::new(&registry, &filter);

        assert_eq!(
            view.exposed_names().collect::<Vec<_>>(),
            expected,
            "{patterns:?}"
        );
        for tool in registry.values() {
            assert_eq!(
                filter.admits_call(&registry, tool.name()),
                view.contains(tool.name()),
                "{patterns:?} disagrees about {}",
                tool.name()
            );
        }
    }
}

#[test]
fn a_wildcard_admits_no_call_to_an_unregistered_name() {
    let registry = registry(&Runs::default());
    let filter = ToolFilter::subset(["mcp__github__*", "mcp__github__listed"]).unwrap();

    assert!(!filter.admits_call(&registry, "mcp__github__missing"));
    assert!(!filter.admits_call(&registry, "mcp__github__*"));
    assert!(filter.admits_call(&registry, "mcp__github__listed"));
}

#[tokio::test]
async fn a_matched_namespaced_tool_is_offered_and_runs() {
    for patterns in [["read_file", "mcp__github__*"], ["read_file", GITHUB]] {
        let turn = turn(&patterns, GITHUB).await;

        assert_eq!(turn.fault, None);
        assert_eq!(turn.results, [format!("ran {GITHUB}")]);
        let offered = [GITHUB, "read_file"].map(str::to_string);
        let requests = turn.provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (names, messages) in requests.iter() {
            assert_eq!(*names, offered);
            assert!(
                messages[0].content.contains(&format!(
                    "Tools available in this request: {}\n",
                    offered.join(", ")
                )),
                "{}",
                messages[0].content
            );
        }
        assert_eq!(
            turn.runs,
            [(GITHUB.to_string(), Some(BTreeSet::from(offered)))]
        );
    }
}

#[tokio::test]
async fn a_call_to_an_unmatched_tool_faults_the_turn_without_running_it() {
    for (patterns, call) in [
        (["read_file", "mcp__github__*"], ADMIN),
        (["read_file", "mcp__github__*"], SPOOF),
        (["read_file", "mcp__github__*"], "mcp__github__missing"),
        (["read_file", "mcp__github__admin__*"], GITHUB),
        // The path a built-in tool outside the list takes.
        (["read_file", "mcp__github__*"], "bash"),
    ] {
        let turn = turn(&patterns, call).await;

        let fault = turn.fault.expect("the turn faults");
        assert!(
            fault.contains(&format!("agent 'tester' cannot use tool '{call}'")),
            "{fault}"
        );
        assert_eq!(turn.runs, []);
        let requests = turn.provider.requests.lock().unwrap();
        let [(names, messages)] = requests.as_slice() else {
            panic!("one request, not {}", requests.len());
        };
        assert!(!names.iter().any(|name| name == call), "{names:?}");
        assert!(!messages[0].content.contains(call));
    }
}

#[tokio::test]
async fn an_empty_namespace_loads_and_an_unknown_exact_name_does_not() {
    let empty = turn(&["read_file", "mcp__absent__*"], "read_file").await;
    assert_eq!(empty.fault, None);
    assert_eq!(
        empty.provider.requests.lock().unwrap()[0].0,
        ["read_file".to_string()]
    );

    for unknown in ["mcp__absent__echo", "mcp__github__missing"] {
        let filter = ToolFilter::subset(["mcp__github__*", unknown]).unwrap();
        let session = start(filter, registry(&Runs::default()), GITHUB).await;
        let error = session.running.await.unwrap().unwrap_err().to_string();
        assert!(
            error.contains(&format!("allows unregistered tool '{unknown}'")),
            "{error}"
        );
    }
}

#[tokio::test]
async fn continuing_a_child_needs_a_delegate_tool_the_agent_is_offered() {
    for (patterns, exposed) in [
        (["read_file", "delegate"], true),
        (["read_file", "mcp__github__*"], false),
    ] {
        let runs = Runs::default();
        let mut tools = registry(&runs);
        tools.add(fake("delegate", ToolOrigin::Native, &runs));
        let filter = ToolFilter::subset(patterns).unwrap();
        let session = start(filter, tools, "read_file").await;

        let continued = session
            .runner
            .continue_subagent(SubagentId::generate().unwrap(), "more".to_string())
            .await;

        let refused = continued.is_err_and(|error| {
            error
                .to_string()
                .contains("does not expose the delegate tool")
        });
        assert_eq!(refused, !exposed, "{patterns:?}");
        session.running.abort();
    }
}
