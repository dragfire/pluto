use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::stream;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{AgentRunner, Result};
use crate::agent::{
    AgentEvent, AgentInput, AgentSpec, ApprovalDecision, PromptTurnBudget, ToolFilter, ToolStatus,
};
use crate::history::{History, Message, Role};
use crate::providers::{
    LlmProvider, LlmProviderRegistry, LlmRequestOptions, StopReason, StreamEvent, TokenStream,
    ToolCall, ToolCallId,
};
use crate::store::WorkspaceKey;
use crate::tools::ExecutionPolicy;
use crate::tools::background::BackgroundTaskStatus;

const EVENT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
enum Step {
    Calls(Vec<(&'static str, Value)>),
    KillFirstListed,
    Text(&'static str),
    Hang,
}

#[derive(Debug)]
struct ScriptedProvider {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Vec<Message>>>,
    req_tx: watch::Sender<usize>,
}

impl ScriptedProvider {
    fn new(steps: Vec<Step>) -> (Arc<Self>, watch::Receiver<usize>) {
        let (req_tx, req_rx) = watch::channel(0usize);
        (
            Arc::new(Self {
                steps: Mutex::new(VecDeque::from(steps)),
                requests: Mutex::new(Vec::new()),
                req_tx,
            }),
            req_rx,
        )
    }
}

impl crate::registry::Named for ScriptedProvider {
    fn name(&self) -> &'static str {
        "bg-script"
    }
}

#[async_trait::async_trait]
impl LlmProvider for ScriptedProvider {
    async fn stream(
        &self,
        history: &[Message],
        _tools: &[Value],
        _options: LlmRequestOptions,
    ) -> crate::providers::Result<TokenStream> {
        self.requests.lock().unwrap().push(history.to_vec());
        let req_n = {
            let next = *self.req_tx.borrow() + 1;
            self.req_tx.send_replace(next);
            next
        };
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text("default end"));
        match step {
            Step::Calls(calls) => {
                let tool_calls: Vec<ToolCall> = calls
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, args))| ToolCall {
                        id: ToolCallId::from(format!("bg-call-{req_n}-{i}")),
                        name: name.to_string(),
                        args: args.to_string().into(),
                    })
                    .collect();
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(StreamEvent::ToolCalls(tool_calls)),
                    Ok(StreamEvent::Done {
                        stop_reason: StopReason::ToolCalls,
                        usage: None,
                    }),
                ])))
            }
            Step::KillFirstListed => {
                let tool_msg = history
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::Tool && m.content.contains("\"tasks\""))
                    .expect("bash_output list tool message present in history");
                let value: Value = serde_json::from_str(&tool_msg.content).unwrap();
                let task_id = value["tasks"][0]["task_id"].as_str().unwrap().to_string();
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(StreamEvent::ToolCalls(vec![ToolCall {
                        id: ToolCallId::from(format!("bg-call-{req_n}")),
                        name: "bash_kill".to_string(),
                        args: json!({"task_id": task_id, "force": true})
                            .to_string()
                            .into(),
                    }])),
                    Ok(StreamEvent::Done {
                        stop_reason: StopReason::ToolCalls,
                        usage: None,
                    }),
                ])))
            }
            Step::Text(text) => Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::TextChunk(text.to_string())),
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }),
            ]))),
            Step::Hang => Ok(Box::pin(stream::once(async {
                futures::future::pending::<()>().await;
                Ok(StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                })
            }))),
        }
    }
}

struct Harness {
    dir: tempfile::TempDir,
    root: &'static str,
    store: Arc<History>,
    provider: Arc<ScriptedProvider>,
    runner: Arc<AgentRunner>,
    req_rx: watch::Receiver<usize>,
    events: mpsc::Receiver<AgentEvent>,
    loop_task: Option<tokio::task::JoinHandle<Result<()>>>,
    _input_tx: mpsc::Sender<AgentInput>,
}

impl Harness {
    async fn start(
        root: &'static str,
        steps: Vec<Step>,
        tools_filter: ToolFilter,
        auto_approve: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(History::connect(&dir.path().join("bg.db")).await.unwrap());
        store
            .register_session(root, &WorkspaceKey::new(dir.path()))
            .await
            .unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(5), 32 * 1024, Vec::new()).unwrap();
        let ctx = crate::tools::ExecutionContext::with_policy(dir.path().to_path_buf(), policy);

        let (provider, req_rx) = ScriptedProvider::new(steps);
        let mut providers: LlmProviderRegistry = crate::registry::Registry::new();
        providers.register("bg-script", provider.clone());

        let (event_tx, mut raw_events) = mpsc::channel(256);
        let (forward_tx, forward_rx) = mpsc::channel(256);
        let (input_tx, input_rx) = mpsc::channel(128);

        let spec = Arc::new(AgentSpec {
            name: "bg-test".to_string(),
            provider: "bg-script".to_string(),
            system_prompt: "Background test agent.".to_string(),
            tools: tools_filter,
            budget: PromptTurnBudget::default(),
            max_history_bytes: None,
        });
        let runner = Arc::new(AgentRunner::new(
            Arc::clone(&store),
            providers,
            crate::tools::build_registry(),
            ctx,
            event_tx.clone(),
            input_tx.clone(),
            spec,
        ));
        // Mirror runtime.rs's root-only nonblocking Progress observer.
        {
            let obs_tx = event_tx.clone();
            runner
                .execution_context()
                .background_commands()
                .set_event_observer(move |event| {
                    let _ = obs_tx.try_send(event);
                });
        }
        let running = Arc::clone(&runner);
        let loop_task = tokio::spawn(async move { running.run_loop(root, input_rx).await });

        let approval_runner = Arc::clone(&runner);
        tokio::spawn(async move {
            while let Some(event) = raw_events.recv().await {
                if let AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id,
                    ..
                } = &event
                    && auto_approve
                {
                    let _ = approval_runner
                        .resolve_approval(
                            *issuing_message_id,
                            ToolCallId::from(request_id.as_str()),
                            ApprovalDecision::AllowOnce,
                        )
                        .await;
                    continue;
                }
                if forward_tx.send(event).await.is_err() {
                    break;
                }
            }
        });

        Self {
            dir,
            root,
            store,
            provider,
            runner,
            req_rx,
            events: forward_rx,
            loop_task: Some(loop_task),
            _input_tx: input_tx,
        }
    }

    fn bg_manager(&self) -> crate::tools::background::BackgroundCommandManager {
        self.runner
            .execution_context()
            .background_commands()
            .clone()
    }

    async fn next_event<F>(&mut self, pred: F) -> AgentEvent
    where
        F: Fn(&AgentEvent) -> bool,
    {
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = self.events.recv().await.expect("event stream open");
                if pred(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("expected event before timeout")
    }

    async fn wait_requests(&mut self, min: usize) {
        tokio::time::timeout(EVENT_TIMEOUT, self.req_rx.wait_for(|n| *n >= min))
            .await
            .expect("model requests reached count")
            .unwrap();
    }

    async fn shutdown_clean(mut self) {
        let _ = self.runner.shutdown().await;
        if let Some(task) = self.loop_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(8), task).await;
        }
        let _ = self.bg_manager().drain_within(Duration::from_secs(3)).await;
    }
}

fn single_bg_job(
    mgr: &crate::tools::background::BackgroundCommandManager,
) -> crate::identity::BackgroundTaskId {
    let ids = mgr.test_job_ids();
    assert_eq!(
        ids.len(),
        1,
        "expected exactly one background job, got {ids:?}"
    );
    ids.into_iter().next().unwrap()
}

#[test]
fn tool_filter_companion_rules() {
    let shell = ["bash", "bash_output", "bash_kill"];
    let subset = |names: &[&str]| ToolFilter::subset(names).unwrap();
    // The rule holds for a call to a tool the registry lacks, too.
    for registry in [crate::tools::build_registry(), Default::default()] {
        for (filter, expected) in [
            (subset(&["bash"]), shell.as_slice()),
            (subset(&["bash_output"]), &["bash_output"]),
            (subset(&["bash_kill"]), &["bash_kill"]),
            (subset(&["read_file"]), &[]),
            (subset(&["mcp__bash__*"]), &[]),
            (ToolFilter::All, &shell),
            (ToolFilter::None, &[]),
        ] {
            let admitted: Vec<&str> = shell
                .into_iter()
                .filter(|name| filter.admits_call(&registry, name))
                .collect();
            assert_eq!(admitted, expected, "{filter:?}");
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn esc_cancels_turn_not_job_and_idle_notice_lands_before_next_prompt() {
    let mut h = Harness::start(
        "bg-esc-session",
        vec![
            Step::Calls(vec![(
                "bash",
                json!({
                    "command": "while [ ! -f release-marker ]; do sleep 0.02; done; printf survived",
                    "execution": "host",
                    "run_in_background": true,
                }),
            )]),
            Step::Hang,
            Step::Text("follow-up answer"),
        ],
        ToolFilter::All,
        true,
    )
    .await;

    h.runner.prompt("start".to_string()).await.unwrap();
    h.wait_requests(2).await;
    h.next_event(|e| {
        matches!(e, AgentEvent::ToolResult { name, status, .. } if name == "bash" && *status == ToolStatus::Ok)
    })
    .await;

    let mgr = h.bg_manager();
    let job_id = single_bg_job(&mgr);
    let pgid = mgr.test_group_pgid(&job_id).unwrap();
    assert_eq!(job_status_of(&mgr, &job_id), BackgroundTaskStatus::Running);

    h.runner.cancel().await.unwrap();
    h.next_event(|e| matches!(e, AgentEvent::PromptTurnCancelled))
        .await;
    assert_eq!(job_status_of(&mgr, &job_id), BackgroundTaskStatus::Running);
    assert_eq!(unsafe { libc::kill(-pgid, 0) }, 0);

    std::fs::write(h.dir.path().join("release-marker"), b"1").unwrap();
    h.next_event(|e| matches!(e, AgentEvent::Progress(text) if text.contains(job_id.as_str())))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        *h.req_rx.borrow(),
        2,
        "Idle completion must not start a model turn"
    );

    h.runner.prompt("next".to_string()).await.unwrap();
    h.wait_requests(3).await;
    h.next_event(|e| matches!(e, AgentEvent::PromptTurnComplete { response } if response == "follow-up answer")).await;

    {
        let reqs = h.provider.requests.lock().unwrap();
        let third_history = &reqs[2];
        let notice_pos = third_history
            .iter()
            .position(|m| {
                m.role == Role::System
                    && m.content.contains(job_id.as_str())
                    && m.content.contains("finished")
            })
            .expect("Role::System background completion notice in next model request");
        let notice = &third_history[notice_pos].content;
        assert!(
            !notice.contains("printf survived"),
            "notice must not contain raw command text: {notice}"
        );
        let last_user = third_history
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap();
        assert!(
            notice_pos < last_user,
            "prompt-boundary notice lands before record_prompt"
        );
    }

    let persisted = h.store.load_entries(h.root).await.unwrap();
    assert!(
        format!("{persisted:?}").contains(job_id.as_str()),
        "completion notice was not persisted to history store"
    );
    h.shutdown_clean().await;
}

fn job_status_of(
    mgr: &crate::tools::background::BackgroundCommandManager,
    id: &crate::identity::BackgroundTaskId,
) -> BackgroundTaskStatus {
    mgr.job_status_for_tests(id).unwrap()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn between_tool_batches_notice_is_last_system_after_tool_results() {
    let mut h = Harness::start(
        "bg-batch-session",
        vec![
            // The foreground call holds the batch open until the test has seen
            // the background job finish.
            Step::Calls(vec![
                (
                    "bash",
                    json!({
                        "command": "printf batchdone",
                        "execution": "host",
                        "run_in_background": true,
                    }),
                ),
                (
                    "bash",
                    json!({
                        "command": "while [ ! -f release-marker ]; do sleep 0.02; done",
                        "execution": "host",
                    }),
                ),
            ]),
            Step::Text("batch complete"),
        ],
        ToolFilter::All,
        true,
    )
    .await;

    h.runner.prompt("run tools".to_string()).await.unwrap();
    let mgr = h.bg_manager();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while !mgr
            .test_job_ids()
            .first()
            .is_some_and(|id| job_status_of(&mgr, id).is_terminal())
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the background job finishes");
    std::fs::write(h.dir.path().join("release-marker"), b"1").unwrap();
    h.wait_requests(2).await;
    h.next_event(|e| matches!(e, AgentEvent::PromptTurnComplete { .. }))
        .await;

    let job_id = single_bg_job(&mgr);
    {
        let reqs = h.provider.requests.lock().unwrap();
        let second_history = &reqs[1];
        let last = second_history.last().expect("history non-empty");
        assert_eq!(
            last.role,
            Role::System,
            "notice lands after complete tool block at starting_llm: {second_history:?}"
        );
        assert!(last.content.contains(job_id.as_str()));
        assert!(!last.content.contains("printf batchdone"));
        assert_eq!(
            second_history
                .iter()
                .filter(|m| m.role == Role::Tool)
                .count(),
            2
        );
        for (i, msg) in second_history.iter().enumerate() {
            if !msg.tool_calls.is_empty() {
                let mut j = i + 1;
                let mut answered = 0;
                while j < second_history.len() && second_history[j].role == Role::Tool {
                    answered += 1;
                    j += 1;
                }
                assert_eq!(
                    answered,
                    msg.tool_calls.len(),
                    "orphan tool call at index {i} after notice insertion"
                );
            }
        }
    }
    h.shutdown_clean().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subset_with_bash_runs_bash_output_companion() {
    let mut h = Harness::start(
        "bg-filter-session",
        vec![
            Step::Calls(vec![(
                "bash",
                json!({"command": "sleep 20", "execution": "host", "run_in_background": true}),
            )]),
            Step::Calls(vec![("bash_output", json!({}))]),
            Step::Text("filtered end"),
        ],
        ToolFilter::subset(["bash"]).unwrap(),
        true,
    )
    .await;

    h.runner.prompt("go".to_string()).await.unwrap();
    h.next_event(|e| matches!(e, AgentEvent::PromptTurnComplete { .. }))
        .await;

    {
        let reqs = h.provider.requests.lock().unwrap();
        let last_hist = &reqs.last().unwrap();
        let tool_msgs: Vec<&Message> = last_hist.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tool_msgs.len(), 2);
        assert!(
            tool_msgs[1].content.contains("\"tasks\""),
            "{}",
            tool_msgs[1].content
        );
    }
    h.shutdown_clean().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subset_with_only_bash_output_does_not_allow_bash() {
    let mut h = Harness::start(
        "bg-filter-one-way",
        vec![Step::Calls(vec![(
            "bash",
            json!({"command": "echo nope", "execution": "host", "run_in_background": true}),
        )])],
        ToolFilter::subset(["bash_output"]).unwrap(),
        true,
    )
    .await;
    h.runner.prompt("go".to_string()).await.unwrap();
    h.next_event(|e| matches!(e, AgentEvent::Error(msg) if msg.contains("bash")))
        .await;
    assert_eq!(h.bg_manager().active_count_for_tests(), 0);
    assert!(h.bg_manager().test_job_ids().is_empty());
    h.shutdown_clean().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_background_prompts_once_and_companions_skip_approval() {
    let mut h = Harness::start(
        "bg-approval-session",
        vec![
            Step::Calls(vec![(
                "bash",
                json!({"command": "sleep 20", "execution": "host", "run_in_background": true}),
            )]),
            Step::Calls(vec![("bash_output", json!({}))]),
            Step::KillFirstListed,
            Step::Text("approved done"),
        ],
        ToolFilter::All,
        false,
    )
    .await;

    h.runner.prompt("start".to_string()).await.unwrap();
    let (issuing_message_id, request_id, first_args) = tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let ev = h.events.recv().await.unwrap();
            if let AgentEvent::ApprovalRequested {
                issuing_message_id,
                request_id,
                calls,
            } = ev
            {
                break (issuing_message_id, request_id, calls[0].args.clone());
            }
        }
    })
    .await
    .unwrap();
    assert!(first_args.contains("run_in_background"));

    h.runner
        .resolve_approval(
            issuing_message_id,
            ToolCallId::from(request_id.as_str()),
            ApprovalDecision::AllowOnce,
        )
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            match h.events.recv().await.unwrap() {
                AgentEvent::ApprovalRequested { .. } => {
                    panic!("companion tool requested host approval")
                }
                AgentEvent::PromptTurnComplete { response } => break response,
                _ => {}
            }
        }
    })
    .await
    .expect("run completed without companion approval");
    assert_eq!(h.bg_manager().active_count_for_tests(), 0);
    h.shutdown_clean().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_requested_and_run_loop_drop_both_kill_groups_and_close_admission() {
    for explicit_shutdown in [true, false] {
        let mut h = Harness::start(
            if explicit_shutdown {
                "bg-shut-1"
            } else {
                "bg-shut-2"
            },
            vec![
                Step::Calls(vec![(
                    "bash",
                    json!({"command": "sleep 30", "execution": "host", "run_in_background": true}),
                )]),
                Step::Hang,
            ],
            ToolFilter::All,
            true,
        )
        .await;
        h.runner.prompt("go".to_string()).await.unwrap();
        h.wait_requests(2).await;
        let mgr = h.bg_manager();
        let job_id = single_bg_job(&mgr);
        let pgid = mgr.test_group_pgid(&job_id).unwrap();
        assert_eq!(job_status_of(&mgr, &job_id), BackgroundTaskStatus::Running);
        assert_eq!(unsafe { libc::kill(-pgid, 0) }, 0);

        if explicit_shutdown {
            h.runner.shutdown().await.unwrap();
            let task = h.loop_task.take().unwrap();
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("run_loop exited within shutdown timeout")
                .unwrap()
                .unwrap();
        } else {
            let task = h.loop_task.take().unwrap();
            task.abort();
            let _ = task.await;
        }

        assert!(
            mgr.is_admission_closed(),
            "admission closed after run_loop ended"
        );
        if explicit_shutdown {
            // run_loop itself drained workers before returning.
            assert_eq!(mgr.active_count_for_tests(), 0);
        } else {
            assert_eq!(
                mgr.drain_within(Duration::from_secs(4)).await,
                crate::tools::background::BackgroundDrain::Settled
            );
        }
        assert_eq!(job_status_of(&mgr, &job_id), BackgroundTaskStatus::Killed);
        tokio::time::timeout(Duration::from_secs(4), async {
            while unsafe { libc::kill(-pgid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("process group gone after runtime shutdown");
        assert!(mgr.job_status_for_tests(&job_id).is_some());
    }
}
