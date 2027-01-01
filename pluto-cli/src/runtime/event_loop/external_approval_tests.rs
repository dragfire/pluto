//! Approval of external files from the model's request to the file, with the
//! production runtime, reducer, key handler, and effects. Only the terminal
//! and the model are scripted.

#![cfg(unix)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use pluto_engine::access::{ApprovalPrompts, ReadScopeDisplay};
use pluto_engine::agent::{AgentCatalog, AgentEvent};
use pluto_engine::config::EngineConfig;
use pluto_engine::history::{History, WorkspaceKey};
use pluto_engine::runtime::{self, RuntimeOptions};
use pluto_engine::tools::subagent::{DelegationCapability, SubagentEvent};
use pluto_tui::geometry::Position;
use pluto_tui::render::Region;
use pluto_tui::theme::{Theme, ThemeCatalog};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers};

use super::{UiMessage, handle_terminal_event, handle_ui_message};
use crate::paths::StateLayout;
use crate::runtime::approval_keys::{ApprovalKeys, HOLD};
use crate::runtime::effects::{EffectDeps, EffectParts, HostState};
use crate::runtime::renderer::ActiveRenderer;
use crate::runtime::session::TaskRegistrar;
use crate::state::CliState;
use crate::theme::ThemeSelection;
use crate::ui::command::test_registry;
use crate::ui::state::UiState;

const SESSION: &str = "external-approval";
const CHILD_PROMPT: &str = "CHILD_TASK";
const DENIED: &str = "denied";

/// The tool calls of one response, by name and arguments.
type Turn = Vec<(&'static str, Value)>;

/// Answers root and child requests from their own scripts, then with text.
struct Script {
    root: Mutex<VecDeque<Turn>>,
    child: Mutex<VecDeque<Turn>>,
}

fn is_child(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|message| message["role"] == "user")
        .is_some_and(|message| message["content"].to_string().contains(CHILD_PROMPT))
}

impl Respond for Script {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().unwrap();
        let script = if is_child(&body) {
            &self.child
        } else {
            &self.root
        };
        let turn = script.lock().unwrap().pop_front().unwrap_or_default();
        let answered = body["messages"].as_array().map_or(0, Vec::len);
        let calls: Vec<_> = turn
            .iter()
            .enumerate()
            .map(|(index, (name, args))| {
                json!({
                    "index": index,
                    "id": format!("call-{answered}-{index}"),
                    "type": "function",
                    "function": {"name": name, "arguments": args.to_string()},
                })
            })
            .collect();
        let choice = if calls.is_empty() {
            json!({"index": 0, "delta": {"content": "done"}, "finish_reason": "stop"})
        } else {
            json!({"index": 0, "delta": {"tool_calls": calls}, "finish_reason": "tool_calls"})
        };
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({ "choices": [choice] })
            ))
    }
}

struct Files {
    _base: tempfile::TempDir,
    root: PathBuf,
}

impl Files {
    fn new() -> Self {
        let base = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(base.path()).unwrap();
        for folder in ["home", "workspace", "outside/dir"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for (file, text) in [
            ("outside/a.txt", "alpha"),
            ("outside/b.txt", "alpha"),
            ("outside/dir/inner.txt", "needle"),
        ] {
            std::fs::write(root.join(file), text).unwrap();
        }
        Self { _base: base, root }
    }

    fn outside(&self, name: &str) -> PathBuf {
        self.root.join("outside").join(name)
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.outside(name)).ok()
    }
}

struct Ran {
    /// The prompt as drawn, for each request.
    prompts: Vec<Vec<String>>,
    root_results: Vec<String>,
    child_results: Vec<String>,
}

fn drawn(state: &UiState) -> Vec<String> {
    let frame = crate::ui::view::layout(state.screen(), 200, 80, &Theme::dark());
    frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Palette)
        .map(|line| line.plain_text())
        .collect()
}

/// One prompt turn. `keys` answers the requests in order, and any further one
/// is denied.
async fn run(
    files: &Files,
    auto_approve: bool,
    root: Vec<Turn>,
    child: Vec<Turn>,
    keys: &[char],
) -> Ran {
    let waits_for_child = !child.is_empty();
    let server = MockServer::start().await;
    Mock::given(matchers::path("/chat/completions"))
        .respond_with(Script {
            root: Mutex::new(root.into()),
            child: Mutex::new(child.into()),
        })
        .mount(&server)
        .await;
    let workspace = files.root.join("workspace");
    let config_path = files.root.join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[providers.lmstudio]\nmodel = \"fixture\"\nbase_url = \"{}\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let config = EngineConfig::load(&config_path).unwrap();
    let history = Arc::new(History::in_memory().await.unwrap());
    history
        .register_session(SESSION, &WorkspaceKey::new(&workspace))
        .await
        .unwrap();
    let options = RuntimeOptions::new(
        history,
        workspace.clone(),
        Arc::new(AgentCatalog::builder().with_builtins().build()),
        "build",
        "lmstudio",
    )
    .with_context_limit(Some(100_000))
    .with_auto_approve(auto_approve)
    .with_prompt_sources(pluto_engine::access::PromptSourcePaths {
        pluto_home: None,
        home_dir: Some(files.root.join("home")),
    })
    .with_approval_prompts(ApprovalPrompts::Interactive {
        read_scope: ReadScopeDisplay::Shown,
    })
    .with_delegation_capability(DelegationCapability::full());
    let mut parts = runtime::build(&config, options).await.unwrap();

    let runner = Arc::clone(&parts.runner);
    let input_rx = parts.input_rx;
    let actor = tokio::spawn(async move { runner.run_loop(SESSION, input_rx).await });
    let (task_tx, _tasks) = mpsc::unbounded_channel();
    let (control_tx, _control) = mpsc::channel(16);
    let deps = EffectDeps::new(EffectParts {
        runner: Arc::clone(&parts.runner),
        subagents: parts.subagents.clone(),
        mcp: Default::default(),
        session_id: SESSION.to_string(),
        catalog: ThemeCatalog::load(&workspace),
        workspace: workspace.clone(),
        control: control_tx,
        tasks: TaskRegistrar::for_test(task_tx),
        refresh: None,
        layout: StateLayout::at(files.root.join("home")),
    });
    let mut host = HostState::new(
        ActiveRenderer::new(Theme::dark(), 200, 80, Position::new(0, 0), None),
        ThemeSelection::Bundled("kanagawa".to_string()),
        CliState::default(),
    );
    let mut state = UiState::new(test_registry());
    state.start_session(SESSION);

    let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    for code in [KeyCode::Char('g'), KeyCode::Char('o'), KeyCode::Enter] {
        handle_terminal_event(press(code), &mut state, &deps, &mut host)
            .await
            .unwrap();
    }
    let mut prompts = Vec::new();
    let (mut root_done, mut child_done) = (false, !waits_for_child);
    while !(root_done && child_done) {
        let event = tokio::time::timeout(Duration::from_secs(20), parts.event_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("nothing happens after {prompts:#?}"))
            .expect("the runtime is alive");
        root_done |= matches!(event, AgentEvent::PromptTurnComplete { .. });
        if let AgentEvent::Subagent { event, .. } = &event {
            child_done |= matches!(**event, SubagentEvent::Terminal { .. });
        }
        handle_ui_message(UiMessage::Agent(event), &mut state, &deps, &mut host)
            .await
            .unwrap();
        while state.screen().modals().approval().is_some() {
            let key = keys.get(prompts.len()).copied().unwrap_or('n');
            prompts.push(drawn(&state));
            let modals = state.screen().modals();
            host.approval_keys.drawn(modals, Instant::now());
            let before = modals.clone();
            handle_terminal_event(press(KeyCode::Char('1')), &mut state, &deps, &mut host)
                .await
                .unwrap();
            assert_eq!(state.screen().modals(), &before, "answered too early");
            // The same prompt, as if it had been drawn earlier.
            host.approval_keys = ApprovalKeys::default();
            let earlier = Instant::now().checked_sub(HOLD).unwrap();
            host.approval_keys.drawn(state.screen().modals(), earlier);
            handle_terminal_event(press(KeyCode::Char(key)), &mut state, &deps, &mut host)
                .await
                .unwrap();
        }
    }
    actor.abort();

    let bodies: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| request.body_json().ok())
        .collect();
    let results = |of_child: bool| {
        bodies
            .iter()
            .rfind(|body| is_child(body) == of_child)
            .and_then(|body| body["messages"].as_array())
            .into_iter()
            .flatten()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap().to_string())
            .collect()
    };
    Ran {
        prompts,
        root_results: results(false),
        child_results: results(true),
    }
}

fn delegate() -> Turn {
    vec![(
        "delegate",
        json!({"agent": "build", "prompt": CHILD_PROMPT}),
    )]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Once,
    Session,
    Deny,
}

struct Operation {
    /// Calls that have to run first, allowed once.
    before: Turn,
    call: (&'static str, Value),
    heading: &'static str,
    paths: Vec<PathBuf>,
    /// A part of the result of a call that ran.
    result: &'static str,
    /// What `new.txt`, `a.txt`, and `b.txt` hold after a call that ran.
    after: [Option<&'static str>; 3],
}

const BEFORE: [Option<&str>; 3] = [None, Some("alpha"), Some("alpha")];

fn operations(files: &Files) -> Vec<Operation> {
    let [file, other, folder, new] =
        ["a.txt", "b.txt", "dir", "new.txt"].map(|name| files.outside(name));
    let read = "▸ Approve external file read?";
    let write = "▸ Approve external file write?";
    let edits = json!([{"old_text": "alpha", "new_text": "beta"}]);
    // An edit needs an earlier read of the file.
    let first_read = |path: &PathBuf| ("read_file", json!({"absolute_path": path}));
    vec![
        Operation {
            before: Vec::new(),
            call: ("read_file", json!({"absolute_path": file, "force": true})),
            heading: read,
            paths: vec![file.clone()],
            result: "alpha",
            after: BEFORE,
        },
        Operation {
            before: Vec::new(),
            call: ("list_directory", json!({"absolute_path": folder})),
            heading: read,
            paths: vec![folder.clone()],
            result: "inner.txt",
            after: BEFORE,
        },
        Operation {
            before: Vec::new(),
            call: ("search_files", json!({"pattern": "needle", "path": folder})),
            heading: read,
            paths: vec![folder.clone()],
            result: "inner.txt",
            after: BEFORE,
        },
        Operation {
            before: Vec::new(),
            call: (
                "write_file",
                json!({"absolute_path": new, "content": "made", "mode": "create"}),
            ),
            heading: write,
            paths: vec![new.clone()],
            result: "new.txt",
            after: [Some("made"), Some("alpha"), Some("alpha")],
        },
        Operation {
            before: vec![first_read(&file), first_read(&other)],
            call: (
                "edit_file",
                json!({"files": [
                    {"absolute_path": file, "edits": edits},
                    {"absolute_path": other, "edits": edits},
                ]}),
            ),
            heading: write,
            paths: vec![file.clone(), other.clone()],
            result: "b.txt",
            after: [None, Some("beta"), Some("beta")],
        },
    ]
}

fn shows_path(prompt: &[String], path: &Path) -> bool {
    prompt.contains(&format!("  {}", path.display()))
}

async fn check(index: usize, answer: Answer, in_child: bool) {
    let files = Files::new();
    let operation = operations(&files).swap_remove(index);
    let is_read = operation.heading.contains("read");
    let case = format!("{} {answer:?} in child {in_child}", operation.call.0);
    let key = match answer {
        Answer::Once => '1',
        Answer::Session => '2',
        Answer::Deny => 'n',
    };
    let mut turns = vec![vec![operation.call.clone()], vec![operation.call.clone()]];
    let mut keys = vec![key];
    let calls_before = operation.before.len();
    if calls_before > 0 {
        turns.insert(0, operation.before.clone());
        keys.insert(0, '1');
    }
    let prompts_before = keys.len() - 1;
    let (root, child) = if in_child {
        (vec![delegate()], turns)
    } else {
        (turns, Vec::new())
    };
    let ran = run(&files, false, root, child, &keys).await;
    let results = if in_child {
        &ran.child_results[calls_before..]
    } else {
        &ran.root_results[calls_before..]
    };
    let prompts = &ran.prompts[prompts_before..];

    let prompt = &prompts[0];
    let shown = prompt.join("\n");
    assert!(prompt.iter().any(|row| row == operation.heading), "{shown}");
    for path in &operation.paths {
        assert!(shows_path(prompt, path), "{case}:\n{shown}");
    }
    assert_eq!(
        prompt.iter().any(|row| row.contains("for this session")),
        is_read,
        "{case}:\n{shown}"
    );
    assert_eq!(shown.contains("Approval requested by"), in_child, "{case}");

    // Only a session answer lets the same call run again without asking.
    let asked = if answer == Answer::Session { 1 } else { 2 };
    assert_eq!(prompts.len(), asked, "{case}: {prompts:#?}");
    assert_eq!(results.len(), 2, "{case}: {results:?}");
    let runs = answer != Answer::Deny;
    let expected = if runs { operation.result } else { DENIED };
    assert!(results[0].contains(expected), "{case}: {}", results[0]);
    assert_eq!(!results[0].contains(DENIED), runs, "{case}: {}", results[0]);
    let second = if answer == Answer::Session {
        operation.result
    } else {
        DENIED
    };
    assert!(results[1].contains(second), "{case}: {}", results[1]);
    let after = ["new.txt", "a.txt", "b.txt"].map(|name| files.read(name));
    let expected = if runs { operation.after } else { BEFORE };
    assert_eq!(after.each_ref().map(Option::as_deref), expected, "{case}");
}

#[tokio::test]
async fn each_answer_gives_the_root_agent_what_the_prompt_said() {
    check_all(false).await;
}

#[tokio::test]
async fn each_answer_gives_a_child_agent_what_the_prompt_said() {
    check_all(true).await;
}

async fn check_all(in_child: bool) {
    let mut cases = Vec::new();
    for (index, operation) in operations(&Files::new()).iter().enumerate() {
        cases.push((index, Answer::Once));
        cases.push((index, Answer::Deny));
        if operation.heading.contains("read") {
            cases.push((index, Answer::Session));
        }
    }
    assert_eq!(cases.len(), 13);
    let checks = cases
        .into_iter()
        .map(|(index, answer)| check(index, answer, in_child));
    futures::future::join_all(checks).await;
}

#[tokio::test]
async fn auto_approve_still_asks_for_external_files() {
    let files = Files::new();
    let turns: Vec<Turn> = operations(&files)
        .into_iter()
        .map(|operation| vec![operation.call])
        .chain([vec![("bash", json!({"command": "printf ran"}))]])
        .collect();
    let ran = run(&files, true, turns, Vec::new(), &[]).await;
    assert_eq!(ran.prompts.len(), 5, "{:#?}", ran.prompts);
    let (bash, external) = ran.root_results.split_last().unwrap();
    assert!(bash.contains("ran"), "{bash}");
    for result in external {
        assert!(result.contains(DENIED), "{result}");
    }
    assert_eq!(files.read("new.txt"), None);
}

#[tokio::test]
async fn a_session_answer_covers_the_child_agents_and_no_write() {
    let files = Files::new();
    let list = || {
        (
            "list_directory",
            json!({"absolute_path": files.outside("dir")}),
        )
    };
    let inner = files.outside("dir/inner.txt");
    let read = || ("read_file", json!({"absolute_path": inner}));
    let write = || {
        (
            "write_file",
            json!({"absolute_path": files.outside("dir/new.txt"), "content": "x"}),
        )
    };
    let ran = run(
        &files,
        false,
        vec![vec![list()], delegate()],
        vec![vec![read()], vec![write()]],
        &['2', 'n'],
    )
    .await;
    assert_eq!(ran.prompts.len(), 2, "{:#?}", ran.prompts);
    assert!(ran.prompts[1].contains(&"▸ Approve external file write?".to_string()));
    let [read, write] = ran.child_results.as_slice() else {
        panic!("{:?}", ran.child_results);
    };
    assert!(read.contains("needle"), "{read}");
    assert!(write.contains(DENIED), "{write}");
    assert_eq!(files.read("dir/new.txt"), None);
}

#[tokio::test]
async fn one_answer_for_several_calls_offers_only_what_they_all_offer() {
    let files = Files::new();
    let batch = vec![
        (
            "read_file",
            json!({"absolute_path": files.outside("a.txt")}),
        ),
        (
            "write_file",
            json!({"absolute_path": files.outside("new.txt"), "content": "made"}),
        ),
    ];
    let ran = run(&files, false, vec![batch], Vec::new(), &['1']).await;
    let [prompt] = ran.prompts.as_slice() else {
        panic!("{:#?}", ran.prompts);
    };
    let shown = prompt.join("\n");
    assert!(shown.contains("▸ Approve external file read and write?"));
    assert!(!shown.contains("for this session"), "{shown}");
    assert!(shown.contains("These 2 calls only."), "{shown}");
    assert!(shows_path(prompt, &files.outside("a.txt")), "{shown}");
    assert!(shows_path(prompt, &files.outside("new.txt")), "{shown}");
    assert!(ran.root_results[0].contains("alpha"));
    assert_eq!(files.read("new.txt").as_deref(), Some("made"));
}
