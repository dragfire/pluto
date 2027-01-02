//! Nested `AGENTS.md` delivery, driven through the runner loop and the real
//! file tools.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_stream::stream;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{InstructionRoots, load};
use crate::access::PromptSourcePaths;
use crate::agent::{Agent, AgentEvent, AgentRunner, AgentSpec, ToolFilter, ToolStatus};
use crate::config::{CompactionMode, InstructionsConfig};
use crate::context::SessionPromptSnapshot;
use crate::history::{History, HistoryEntry, Message, Role};
use crate::identity::SubagentId;
use crate::providers::{LlmProviderRegistry, StopReason, StreamEvent, ToolCall, ToolCallArgs};
use crate::tools::ExecutionContext;

const SESSION: &str = "nested-session";

/// One scripted model response.
pub(crate) enum Step {
    Calls(Vec<(&'static str, Value)>),
    Text,
}

#[derive(Debug, Default)]
struct Script {
    steps: Mutex<VecDeque<Vec<ToolCall>>>,
    requests: Mutex<Vec<Vec<Message>>>,
    /// The serialized `tools` argument of each recorded request.
    tools: Mutex<Vec<Vec<u8>>>,
}

impl crate::registry::Named for Script {
    fn name(&self) -> &'static str {
        "script"
    }
}

#[async_trait]
impl crate::providers::LlmProvider for Script {
    async fn stream(
        &self,
        history: &[Message],
        tools: &[Value],
        _options: crate::providers::LlmRequestOptions,
    ) -> Result<crate::providers::TokenStream, crate::providers::ProviderError> {
        // Only a summarization request advertises no tools.
        let summary = tools.is_empty();
        let calls = if summary {
            Vec::new()
        } else {
            self.requests.lock().unwrap().push(history.to_vec());
            self.tools
                .lock()
                .unwrap()
                .push(serde_json::to_vec(tools).unwrap());
            self.steps.lock().unwrap().pop_front().unwrap_or_default()
        };
        Ok(Box::pin(stream! {
            if summary {
                yield Ok(StreamEvent::TextChunk(format!(
                    "## Task and constraints\n{}",
                    "Keep reading the files and preserve the next steps. ".repeat(8)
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

pub(crate) struct Workspace {
    _directory: tempfile::TempDir,
    pub(crate) root: PathBuf,
}

impl Workspace {
    pub(crate) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap().join("ws");
        std::fs::create_dir(&root).unwrap();
        Self {
            _directory: directory,
            root,
        }
    }

    pub(crate) fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub(crate) fn write(&self, relative: &str, content: impl AsRef<[u8]>) -> &Self {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        self
    }

    pub(crate) fn read(&self, relative: &str) -> (&'static str, Value) {
        ("read_file", json!({ "absolute_path": self.path(relative) }))
    }

    fn roots(&self) -> InstructionRoots {
        InstructionRoots {
            workspace: self.root.clone(),
            extra_roots: Vec::new(),
            caches: vec![self.path("cache")],
            protected: vec![self.path("protected")],
            sources: PromptSourcePaths {
                pluto_home: None,
                home_dir: None,
            },
        }
    }

    pub(crate) fn snapshot(&self, limits: &InstructionsConfig) -> Arc<SessionPromptSnapshot> {
        let loaded = load(&self.roots(), limits);
        Arc::new(SessionPromptSnapshot {
            instructions_block: loaded.block,
            nested_instructions: loaded.nested,
            skills: Default::default(),
        })
    }

    pub(crate) fn context(&self) -> ExecutionContext {
        ExecutionContext::with_test_policy(self.root.clone())
            .with_protected_roots(vec![self.path("protected")])
    }
}

pub(crate) struct Harness {
    runner: Arc<AgentRunner>,
    events: mpsc::Receiver<AgentEvent>,
    script: Arc<Script>,
    pub(crate) history: Arc<History>,
    pub(crate) seen_events: Vec<AgentEvent>,
    running: tokio::task::JoinHandle<crate::agent::Result<()>>,
}

impl Harness {
    pub(crate) async fn new(
        context: ExecutionContext,
        snapshot: Arc<SessionPromptSnapshot>,
        budget: Option<usize>,
        compaction: CompactionMode,
    ) -> Self {
        let history = Arc::new(History::in_memory().await.unwrap());
        Self::with_history(history, context, snapshot, budget, compaction).await
    }

    pub(crate) async fn with_history(
        history: Arc<History>,
        context: ExecutionContext,
        snapshot: Arc<SessionPromptSnapshot>,
        budget: Option<usize>,
        compaction: CompactionMode,
    ) -> Self {
        let spec = Arc::new(Self::spec(budget));
        Self::with_agent(history, context, snapshot, spec, compaction).await
    }

    pub(crate) fn spec(max_history_bytes: Option<usize>) -> AgentSpec {
        AgentSpec {
            name: "test".to_string(),
            provider: "script".to_string(),
            system_prompt: "You are a test agent.".to_string(),
            tools: ToolFilter::All,
            budget: crate::agent::PromptTurnBudget::default(),
            max_history_bytes,
        }
    }

    pub(crate) async fn with_agent(
        history: Arc<History>,
        context: ExecutionContext,
        snapshot: Arc<SessionPromptSnapshot>,
        agent: Arc<dyn Agent>,
        compaction: CompactionMode,
    ) -> Self {
        let script = Arc::new(Script::default());
        let mut providers: LlmProviderRegistry = crate::registry::Registry::new();
        providers.register("script", script.clone());
        let (event_tx, events) = mpsc::channel(1_024);
        let (input_tx, input_rx) = mpsc::channel(256);
        let mut tools = crate::tools::build_registry();
        crate::tools::recall_result::register(&mut tools, Arc::clone(&history));
        let runner = AgentRunner::new(
            Arc::clone(&history),
            providers,
            tools,
            context,
            event_tx,
            input_tx,
            agent,
        )
        .with_prompt_snapshot(snapshot);
        runner.set_compaction_mode(compaction);
        let runner = Arc::new(runner);
        let looping = Arc::clone(&runner);
        let running = tokio::spawn(async move { looping.run_loop(SESSION, input_rx).await });
        Self {
            runner,
            events,
            script,
            history,
            seen_events: Vec::new(),
            running,
        }
    }

    pub(crate) async fn plain(workspace: &Workspace) -> Self {
        Self::new(
            workspace.context(),
            workspace.snapshot(&InstructionsConfig::default()),
            None,
            CompactionMode::Trim,
        )
        .await
    }

    pub(crate) async fn turn(&mut self, steps: Vec<Step>) {
        {
            let mut queue = self.script.steps.lock().unwrap();
            let base = self.script.requests.lock().unwrap().len();
            for (index, step) in steps.into_iter().enumerate() {
                queue.push_back(match step {
                    Step::Calls(calls) => calls
                        .into_iter()
                        .enumerate()
                        .map(|(call, (name, args))| ToolCall {
                            id: format!("call-{base}-{index}-{call}").into(),
                            name: name.to_string(),
                            args: ToolCallArgs::Object(args.to_string()),
                        })
                        .collect(),
                    Step::Text => Vec::new(),
                });
            }
        }
        self.runner.prompt("go".to_string()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let event = self.events.recv().await.expect("the runner is alive");
                let done = matches!(event, AgentEvent::PromptTurnComplete { .. });
                if let AgentEvent::Error(error) = &event {
                    panic!("the turn failed: {error}");
                }
                self.seen_events.push(event);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("the turn completes");
    }

    /// One response holding `calls`, then the end of the turn.
    pub(crate) async fn call(&mut self, calls: Vec<(&'static str, Value)>) -> Vec<String> {
        let before = self.results().await.len();
        self.turn(vec![Step::Calls(calls), Step::Text]).await;
        self.results().await.split_off(before)
    }

    /// What the model reads back for each tool call, in order.
    async fn results(&self) -> Vec<String> {
        self.history
            .store_history(SESSION)
            .await
            .into_iter()
            .filter(|message| message.role == Role::Tool)
            .map(|message| message.content)
            .collect()
    }

    async fn entries(&self) -> Vec<HistoryEntry> {
        self.history.load_entries(SESSION).await.unwrap()
    }

    async fn attachments(&self) -> Vec<String> {
        self.entries()
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                HistoryEntry::Attachment { content, .. } => Some(content),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn requests(&self) -> Vec<Vec<Message>> {
        self.script.requests.lock().unwrap().clone()
    }

    pub(crate) fn tool_payloads(&self) -> Vec<Vec<u8>> {
        self.script.tools.lock().unwrap().clone()
    }

    pub(crate) async fn shutdown(self) {
        self.runner.shutdown().await.unwrap();
        self.running.await.unwrap().unwrap();
    }
}

impl History {
    async fn store_history(&self, session: &str) -> Vec<Message> {
        use crate::store::HistoryStore as _;
        self.load_history(session).await.unwrap()
    }
}

fn count(results: &[String], needle: &str) -> usize {
    results.iter().map(|r| r.matches(needle).count()).sum()
}

#[tokio::test]
async fn a_folder_attaches_once_and_a_sibling_attaches_its_own() {
    let ws = Workspace::new();
    ws.write("AGENTS.md", "ROOT_RULES")
        .write("a/AGENTS.md", "A_RULES")
        .write("a/one.txt", "one")
        .write("a/two.txt", "two")
        .write("b/AGENTS.md", "B_RULES")
        .write("b/one.txt", "three");
    let mut harness = Harness::plain(&ws).await;

    let first = harness.call(vec![ws.read("a/one.txt")]).await;
    let second = harness.call(vec![ws.read("a/two.txt")]).await;
    let sibling = harness.call(vec![ws.read("b/one.txt")]).await;
    let repeated = harness.call(vec![ws.read("a/one.txt")]).await;

    let header = format!(
        "<repo_instructions path=\"{}\" scope=\"nested\">\nA_RULES\n</repo_instructions>",
        ws.path("a/AGENTS.md").display()
    );
    assert!(first[0].contains("one"), "{}", first[0]);
    assert!(first[0].ends_with(&header), "{}", first[0]);
    assert_eq!(count(&second, "<repo_instructions"), 0, "{second:?}");
    assert_eq!(count(&sibling, "B_RULES"), 1, "{sibling:?}");
    assert_eq!(count(&sibling, "A_RULES"), 0, "{sibling:?}");
    assert!(repeated[0].contains("one"), "{repeated:?}");
    assert!(!repeated[0].contains("unchanged"), "{repeated:?}");
    assert_eq!(count(&repeated, "A_RULES"), 0, "{repeated:?}");

    let requests = harness.requests();
    let system = &requests[0][0];
    assert_eq!(system.role, Role::System);
    assert!(!system.content.contains("A_RULES"));
    for request in &requests {
        assert_eq!(request[0], *system);
    }
    assert!(
        requests[1].iter().any(|m| m.content.contains("A_RULES")),
        "the request after the read carries the attachment"
    );

    let shown: Vec<String> = harness
        .seen_events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(shown.len(), 4);
    assert_eq!(count(&shown, "_RULES"), 0, "{shown:?}");
    assert_eq!(count(&shown, "repo_instructions"), 0, "{shown:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn nested_levels_arrive_outermost_first_and_roots_are_never_attached_again() {
    let ws = Workspace::new();
    // `0` sorts before `AGENTS.md`, so only ordering by directory gets this right.
    ws.write("AGENTS.md", "ROOT_RULES")
        .write("a/AGENTS.md", "OUTER_RULES")
        .write("a/0/AGENTS.md", "INNER_RULES")
        .write("a/0/file.txt", "x");
    let mut harness = Harness::plain(&ws).await;

    let results = harness.call(vec![ws.read("a/0/file.txt")]).await;

    let outer = results[0].find("OUTER_RULES").expect("outer");
    let inner = results[0].find("INNER_RULES").expect("inner");
    assert!(outer < inner, "{}", results[0]);
    assert_eq!(count(&results, "ROOT_RULES"), 0);
    assert_eq!(count(&results, "OUTER_RULES"), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn edits_writes_and_partial_reads_attach_but_listing_searching_and_failures_do_not() {
    let ws = Workspace::new();
    for folder in [
        "edit", "preview", "write", "range", "list", "search", "fail",
    ] {
        ws.write(
            &format!("{folder}/AGENTS.md"),
            format!("{}_RULES", folder.to_uppercase()),
        )
        .write(&format!("{folder}/file.txt"), "needle\nsecond\n");
    }
    let mut harness = Harness::plain(&ws).await;

    let listed = harness
        .call(vec![
            (
                "list_directory",
                json!({ "absolute_path": ws.path("list") }),
            ),
            (
                "search_files",
                json!({ "pattern": "needle", "path": ws.path("search") }),
            ),
            ws.read("fail/missing.txt"),
        ])
        .await;
    assert_eq!(count(&listed, "_RULES"), 0, "{listed:?}");
    assert!(listed.iter().any(|r| r.contains("needle")), "{listed:?}");

    let ranged = harness
        .call(vec![(
            "read_file",
            json!({ "absolute_path": ws.path("range/file.txt"), "end_line": 1 }),
        )])
        .await;
    assert_eq!(count(&ranged, "RANGE_RULES"), 1, "{ranged:?}");

    let written = harness
        .call(vec![(
            "write_file",
            json!({ "absolute_path": ws.path("write/new.txt"), "content": "x" }),
        )])
        .await;
    assert_eq!(count(&written, "WRITE_RULES"), 1, "{written:?}");

    // `expected_sha256` stands in for a read, so only the edit can attach.
    let edit = |path: &str, preview: bool| {
        // sha256 of "needle\nsecond\n".
        let digest = "deb351bd77e60501238e5837d598ab718d9af53577f87a9f5679de3be2ecef85";
        (
            "edit_file",
            json!({
                "absolute_path": ws.path(path),
                "edits": [{ "old_text": "needle", "new_text": "found" }],
                "expected_sha256": digest,
                "preview": preview,
            }),
        )
    };
    let edited = harness.call(vec![edit("edit/file.txt", false)]).await;
    assert_eq!(count(&edited, "EDIT_RULES"), 1, "{edited:?}");
    let previewed = harness.call(vec![edit("preview/file.txt", true)]).await;
    assert_eq!(count(&previewed, "PREVIEW_RULES"), 1, "{previewed:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn an_edit_after_a_read_that_carried_an_attachment_passes_its_revision_check() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/file.txt", "needle\n");
    let mut harness = Harness::plain(&ws).await;

    let read = harness.call(vec![ws.read("a/file.txt")]).await;
    assert_eq!(count(&read, "A_RULES"), 1);
    let edited = harness
        .call(vec![(
            "edit_file",
            json!({
                "absolute_path": ws.path("a/file.txt"),
                "edits": [{ "old_text": "needle", "new_text": "found" }],
            }),
        )])
        .await;

    assert_eq!(
        std::fs::read_to_string(ws.path("a/file.txt")).unwrap(),
        "found\n",
        "{edited:?}"
    );
    assert_eq!(count(&edited, "A_RULES"), 0, "{edited:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn parallel_reads_in_one_response_attach_once() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES");
    let files: Vec<String> = (0..6).map(|i| format!("a/{i}.txt")).collect();
    for file in &files {
        ws.write(file, "x");
    }
    let mut harness = Harness::plain(&ws).await;

    let results = harness
        .call(files.iter().map(|file| ws.read(file)).collect())
        .await;

    assert_eq!(results.len(), 6);
    assert_eq!(count(&results, "A_RULES"), 1, "{results:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn reading_the_file_itself_whole_counts_as_delivered_and_a_window_does_not() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/file.txt", "x")
        .write("b/AGENTS.md", "B_RULES\nmore\n")
        .write("b/file.txt", "x");
    let mut harness = Harness::plain(&ws).await;

    let whole = harness.call(vec![ws.read("a/AGENTS.md")]).await;
    assert_eq!(count(&whole, "<repo_instructions"), 0, "{whole:?}");
    assert_eq!(whole, ["A_RULES"]);
    let repeated = harness.call(vec![ws.read("a/AGENTS.md")]).await;
    assert_eq!(repeated, whole);
    let after = harness.call(vec![ws.read("a/file.txt")]).await;
    assert_eq!(count(&after, "A_RULES"), 0, "{after:?}");

    harness
        .call(vec![(
            "read_file",
            json!({ "absolute_path": ws.path("b/AGENTS.md"), "start_line": 2 }),
        )])
        .await;
    let attached = harness.attachments().await;
    assert_eq!(count(&attached, "B_RULES"), 1, "{attached:?}");
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reading_a_linked_agents_md_whole_counts_as_delivered() {
    let ws = Workspace::new();
    ws.write("a/CLAUDE.md", "A_RULES")
        .write("a/file.txt", "x")
        .write("b/CLAUDE.md", "B_RULES")
        .write("b/file.txt", "x");
    for folder in ["a", "b"] {
        std::os::unix::fs::symlink("CLAUDE.md", ws.path(&format!("{folder}/AGENTS.md"))).unwrap();
    }
    let mut harness = Harness::plain(&ws).await;

    let unread = harness.call(vec![ws.read("b/file.txt")]).await;
    assert_eq!(count(&unread, "B_RULES"), 1, "{unread:?}");

    let whole = harness.call(vec![ws.read("a/AGENTS.md")]).await;
    assert_eq!(count(&whole, "A_RULES"), 1, "{whole:?}");
    let after = harness.call(vec![ws.read("a/file.txt")]).await;
    assert_eq!(count(&after, "A_RULES"), 0, "{after:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_trimmed_attachment_is_delivered_again() {
    let ws = Workspace::new();
    let rules = format!("A_RULES\n{}", "rule line\n".repeat(200));
    ws.write("a/AGENTS.md", &rules)
        .write("a/one.txt", "one")
        .write("a/two.txt", "two")
        .write("a/three.txt", "three");
    for i in 0..4 {
        ws.write(&format!("big{i}.txt"), "filler line\n".repeat(400));
    }
    let mut harness = Harness::new(
        ws.context(),
        ws.snapshot(&InstructionsConfig::default()),
        Some(16 * 1024),
        CompactionMode::Trim,
    )
    .await;

    harness.call(vec![ws.read("a/one.txt")]).await;
    let held = harness.call(vec![ws.read("a/two.txt")]).await;
    assert_eq!(count(&held, "A_RULES"), 0, "still in the history");
    for i in 0..4 {
        harness.call(vec![ws.read(&format!("big{i}.txt"))]).await;
    }
    let last = harness.requests().pop().unwrap();
    assert!(
        !last.iter().any(|m| m.content.contains("A_RULES")),
        "the fixture must trim the first result"
    );
    let again = harness.call(vec![ws.read("a/three.txt")]).await;

    assert_eq!(count(&again, "A_RULES"), 1, "{again:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn trim_drops_read_evidence_but_edit_then_overwrite_is_refused() {
    let ws = Workspace::new();
    let subject = format!("alpha\nbeta\n{}", "filler line\n".repeat(200));
    ws.write("subject.txt", &subject);
    for i in 0..6 {
        ws.write(&format!("big{i}.txt"), "filler line\n".repeat(400));
    }
    let mut harness = Harness::new(
        ws.context(),
        ws.snapshot(&InstructionsConfig::default()),
        Some(4 * 1024),
        CompactionMode::Trim,
    )
    .await;
    let path = ws.path("subject.txt");

    let searched = harness
        .call(vec![(
            "search_files",
            json!({ "pattern": "alpha", "path": &path }),
        )])
        .await;
    assert!(
        searched.iter().any(|result| result.contains("alpha")),
        "{searched:?}"
    );
    let ranged = harness
        .call(vec![(
            "read_file",
            json!({ "absolute_path": &path, "end_line": 202 }),
        )])
        .await;
    assert!(
        ranged.iter().any(|result| result.contains("alpha\nbeta\n")),
        "{ranged:?}"
    );
    assert!(
        harness
            .runner
            .execution_context()
            .previous_read(&path)
            .is_some()
    );
    for i in 0..6 {
        harness.call(vec![ws.read(&format!("big{i}.txt"))]).await;
        if harness
            .runner
            .execution_context()
            .previous_read(&path)
            .is_none()
        {
            break;
        }
    }
    assert!(
        harness
            .runner
            .execution_context()
            .previous_read(&path)
            .is_none()
    );

    let edited = harness
        .call(vec![(
            "edit_file",
            json!({
                "absolute_path": &path,
                "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }],
            }),
        )])
        .await;
    assert!(
        edited
            .iter()
            .any(|result| result.contains("\"operation\":\"edit\"")),
        "{edited:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        subject.replacen("alpha", "ALPHA", 1)
    );

    let overwritten = harness
        .call(vec![(
            "write_file",
            json!({ "absolute_path": &path, "content": "clobbered" }),
        )])
        .await;
    assert!(
        overwritten
            .iter()
            .any(|result| result.contains("no revision evidence")),
        "{overwritten:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        subject.replacen("alpha", "ALPHA", 1)
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_compacted_attachment_is_delivered_again() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/one.txt", "one")
        .write("a/two.txt", "two");
    for i in 0..10 {
        ws.write(&format!("big{i}.txt"), "filler line\n".repeat(500));
    }
    let mut harness = Harness::new(
        ws.context(),
        ws.snapshot(&InstructionsConfig::default()),
        Some(48 * 1024),
        CompactionMode::Summarize,
    )
    .await;

    harness.call(vec![ws.read("a/one.txt")]).await;
    let mut compacted = false;
    for i in 0..10 {
        harness.call(vec![ws.read(&format!("big{i}.txt"))]).await;
        compacted = harness
            .seen_events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }));
        if compacted {
            break;
        }
    }
    assert!(compacted, "the fixture must compact");
    let last = harness.requests().pop().unwrap();
    assert!(!last.iter().any(|m| m.content.contains("A_RULES")));
    assert!(
        !last.iter().any(|m| m.content.contains("elided to fit")),
        "compaction, not trimming, must have removed it"
    );
    let again = harness.call(vec![ws.read("a/two.txt")]).await;

    assert_eq!(count(&again, "A_RULES"), 1, "{again:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_child_receives_its_own_copy() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES").write("a/file.txt", "x");
    let mut root = Harness::plain(&ws).await;
    let first = root.call(vec![ws.read("a/file.txt")]).await;

    let mut child = Harness::new(
        root.runner
            .execution_context()
            .child(SubagentId::generate().unwrap()),
        Arc::clone(root.runner.prompt_snapshot()),
        None,
        CompactionMode::Trim,
    )
    .await;
    let second = child.call(vec![ws.read("a/file.txt")]).await;

    assert_eq!(count(&first, "A_RULES"), 1);
    assert_eq!(count(&second, "A_RULES"), 1, "{second:?}");
    root.shutdown().await;
    child.shutdown().await;
}

#[tokio::test]
async fn ignored_dependency_protected_and_cache_files_are_never_attached() {
    let ws = Workspace::new();
    ws.write(".gitignore", "ignored/\n");
    std::fs::create_dir(ws.path(".git")).unwrap();
    let folders = ["ignored", "node_modules/pkg", "protected", "cache", "later"];
    for folder in folders {
        ws.write(&format!("{folder}/file.txt"), "x");
        if folder != "later" {
            ws.write(
                &format!("{folder}/AGENTS.md"),
                format!("HIDDEN_RULES {folder}"),
            );
        }
    }
    ws.write("seen/AGENTS.md", "SEEN_RULES")
        .write("seen/file.txt", "x");
    // The tools would refuse the protected path themselves.
    let context = ExecutionContext::with_test_policy(ws.root.clone());
    let mut harness = Harness::new(
        context,
        ws.snapshot(&InstructionsConfig::default()),
        None,
        CompactionMode::Trim,
    )
    .await;
    ws.write("later/AGENTS.md", "HIDDEN_RULES later");

    let results = harness
        .call(
            folders
                .iter()
                .chain([&"seen"])
                .map(|folder| ws.read(&format!("{folder}/file.txt")))
                .collect(),
        )
        .await;

    assert_eq!(count(&results, "HIDDEN_RULES"), 0, "{results:?}");
    assert_eq!(count(&results, "SEEN_RULES"), 1, "{results:?}");
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_swapped_for_a_link_outside_is_refused_and_named_once() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/one.txt", "ONE_BODY")
        .write("a/two.txt", "TWO_BODY")
        .write("elsewhere.md", "OUTSIDE_RULES");
    let mut harness = Harness::plain(&ws).await;
    std::fs::remove_file(ws.path("a/AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(ws.path("elsewhere.md"), ws.path("a/AGENTS.md")).unwrap();

    let first = harness.call(vec![ws.read("a/one.txt")]).await;
    let second = harness.call(vec![ws.read("a/two.txt")]).await;

    let note = format!(
        "{} also governs this file but could not be attached: resolves outside its directory.",
        ws.path("a/AGENTS.md").display()
    );
    assert!(first[0].contains("ONE_BODY"), "{first:?}");
    assert!(first[0].ends_with(&note), "{first:?}");
    assert!(second[0].contains("TWO_BODY"), "{second:?}");
    assert_eq!(count(&second, "could not be attached"), 0, "{second:?}");
    assert_eq!(count(&first, "OUTSIDE_RULES"), 0);
    assert_eq!(count(&second, "OUTSIDE_RULES"), 0);
    let ok = harness.seen_events.iter().all(|event| {
        !matches!(
            event,
            AgentEvent::ToolResult {
                status: ToolStatus::Err,
                ..
            }
        )
    });
    assert!(ok, "the reads succeeded");
    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_swapped_for_a_link_into_a_protected_path_is_refused() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/file.txt", "x")
        .write("a/secret/key", "PROTECTED_CONTENT");
    let mut roots = ws.roots();
    roots.protected = vec![ws.path("a/secret")];
    let loaded = load(&roots, &InstructionsConfig::default());
    let mut harness = Harness::new(
        ws.context(),
        Arc::new(SessionPromptSnapshot {
            instructions_block: loaded.block,
            nested_instructions: loaded.nested,
            skills: Default::default(),
        }),
        None,
        CompactionMode::Trim,
    )
    .await;
    std::fs::remove_file(ws.path("a/AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(ws.path("a/secret/key"), ws.path("a/AGENTS.md")).unwrap();

    let results = harness.call(vec![ws.read("a/file.txt")]).await;

    assert_eq!(count(&results, "PROTECTED_CONTENT"), 0, "{results:?}");
    assert_eq!(
        count(&results, "resolves inside a protected path"),
        1,
        "{results:?}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_file_left_out_of_the_displayed_list_is_still_attached() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES").write("a/file.txt", "x");
    let limits = InstructionsConfig {
        max_nested_files: 0,
        ..InstructionsConfig::default()
    };
    let mut harness = Harness::new(
        ws.context(),
        ws.snapshot(&limits),
        None,
        CompactionMode::Trim,
    )
    .await;

    let results = harness.call(vec![ws.read("a/file.txt")]).await;

    assert_eq!(count(&results, "A_RULES"), 1, "{results:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn one_result_carries_at_most_the_per_file_limit() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "OUTER_RULES ".repeat(20))
        .write("a/b/AGENTS.md", "INNER_RULES ".repeat(20))
        .write("a/b/file.txt", "x");

    let block_len = |attachment: &str, name: &str| {
        let start = attachment[..attachment.find(name).unwrap()]
            .rfind("<repo_instructions")
            .unwrap();
        let end = start + attachment[start..].find("</repo_instructions>").unwrap();
        end + "</repo_instructions>".len() - start
    };
    let attach = async |limit: usize| {
        let limits = InstructionsConfig {
            max_file_bytes: limit,
            ..InstructionsConfig::default()
        };
        let mut harness = Harness::new(
            ws.context(),
            ws.snapshot(&limits),
            None,
            CompactionMode::Trim,
        )
        .await;
        let first = harness.call(vec![ws.read("a/b/file.txt")]).await.remove(0);
        let second = harness.call(vec![ws.read("a/b/file.txt")]).await.remove(0);
        harness.shutdown().await;
        (first, second)
    };

    let (whole, _) = attach(usize::MAX).await;
    let both = block_len(&whole, "OUTER_RULES") + block_len(&whole, "INNER_RULES");
    let too_large = format!(
        "{} also governs this file but is too large to attach. Read it with read_file.",
        ws.path("a/b/AGENTS.md").display()
    );

    let (exact, _) = attach(both).await;
    assert!(exact.contains("INNER_RULES"), "{exact}");
    assert!(!exact.contains("too large"), "{exact}");

    let (over, again) = attach(both - 1).await;
    assert!(over.contains("OUTER_RULES"), "{over}");
    assert!(!over.contains("INNER_RULES"), "{over}");
    assert!(over.contains(&too_large), "{over}");
    // It was not delivered, and now fits beside nothing else.
    assert!(again.contains("INNER_RULES"), "{again}");

    // Longer than the limit on disk, so the loader's read cuts it.
    let (cut, again) = attach(100).await;
    for result in [cut, again] {
        assert!(!result.contains("_RULES "), "{result}");
        assert_eq!(result.matches("too large to attach").count(), 2, "{result}");
    }
}

#[test]
fn a_dropped_claim_delivers_nothing_and_a_committed_one_does() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES").write("a/file.txt", "x");
    let snapshot = ws.snapshot(&InstructionsConfig::default());
    let deliveries = super::Deliveries::default();
    let touched = [crate::tools::TouchedFile {
        path: ws.path("a/file.txt"),
        shown_whole: false,
    }];
    let attach = |call: &str| {
        snapshot
            .nested_instructions
            .attach(&touched, call, &deliveries)
    };

    let unsaved = attach("one").expect("a first delivery");
    assert!(attach("while-held").is_none());
    drop(unsaved);
    let saved = attach("two").expect("the unsaved one delivered nothing");
    saved.claim.commit();
    assert!(attach("three").is_none());
    deliveries.release("one");
    assert!(attach("four").is_none(), "another call holds it");
    deliveries.release("two");
    assert!(attach("five").is_some());
}

#[test]
fn a_batch_over_two_folders_attaches_both() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("b/AGENTS.md", "B_RULES");
    let snapshot = ws.snapshot(&InstructionsConfig::default());
    let touched = ["a/file.txt", "b/file.txt"].map(|file| crate::tools::TouchedFile {
        path: ws.path(file),
        shown_whole: false,
    });

    let attachment = snapshot
        .nested_instructions
        .attach(&touched, "batch", &super::Deliveries::default())
        .expect("both folders are governed");

    let text = attachment.text.as_deref().unwrap();
    assert!(
        text.contains("A_RULES") && text.contains("B_RULES"),
        "{text}"
    );
}

#[tokio::test]
async fn an_attachment_stays_with_its_result_across_reload_and_checkpoint_boundaries() {
    use crate::store::HistoryStore as _;
    let history = History::in_memory().await.unwrap();
    let message = |role: Role, content: &str, call: Option<&str>| Message {
        role,
        content: content.to_string(),
        tool_call_id: call.map(str::to_string),
        tool_calls: Vec::new(),
        reasoning: None,
        tool_status: None,
    };
    let mut assistant = message(Role::Assistant, "", None);
    assistant.tool_calls = vec![ToolCall {
        id: "c".into(),
        name: "read_file".to_string(),
        args: ToolCallArgs::Object("{}".to_string()),
    }];
    history
        .save_message(SESSION, message(Role::User, "go", None))
        .await
        .unwrap();
    history.save_message(SESSION, assistant).await.unwrap();
    history
        .save_attached_result(
            SESSION,
            message(Role::Tool, "body", Some("c")),
            &"c".into(),
            "RULES",
        )
        .await
        .unwrap();
    history
        .save_message(SESSION, message(Role::Assistant, "done", None))
        .await
        .unwrap();

    let loaded = history.load_history(SESSION).await.unwrap();
    assert_eq!(loaded.len(), 4);
    assert_eq!(loaded[2].content, "body\n\nRULES");
    let compacted = history.load_compacted(SESSION).await.unwrap();
    assert_eq!(compacted.clone().into_plain_messages(), loaded);
    assert_eq!(
        compacted.durable_history_bytes,
        loaded
            .iter()
            .map(crate::context::message_bytes)
            .sum::<usize>()
    );

    let entries = history.load_identified_entries(SESSION).await.unwrap();
    // Keeping two entries would put the boundary between result and attachment.
    let boundary = history.checkpoint_boundary(SESSION, 2).await.unwrap();
    assert_eq!(boundary, Some(entries[0].id));
    let boundary = history.checkpoint_boundary(SESSION, 1).await.unwrap();
    assert_eq!(boundary, Some(entries[3].id));
}
