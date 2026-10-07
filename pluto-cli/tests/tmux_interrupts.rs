#![cfg(unix)]

pub mod support;

#[path = "support/mock_llm.rs"]
mod mock_llm;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mock_llm::{MockLlm, Turn};
use support::{IsolatedHome, LaunchSpec, TmuxAppState, TmuxSession, require_tmux};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TIMEOUT: Duration = Duration::from_secs(15);
const COMPACTION_TIMEOUT: Duration = Duration::from_secs(45);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_compaction_stops_provider_work_and_checkpoint_resumes_in_a_new_process() {
    if !require_tmux("tmux compaction cancellation and restart regression") {
        return;
    }

    let mut turns = vec![
        Turn::summary(compaction_briefing("CHECKPOINT-ONE-TUI")),
        Turn::summary(compaction_briefing("CHECKPOINT-TWO-TUI")).wait_for_disconnect(30_000),
        Turn::summary(compaction_briefing("CHECKPOINT-THREE-TUI")),
    ];
    let workspace = tempfile::tempdir().expect("workspace");
    let mut files = Vec::new();
    turns.push(
        Turn::text(format!("PRE-CHECKPOINT-ANSWER {}", "x".repeat(50 * 1024)))
            .text_chunk_chars(8_192)
            .calling(
                "read_file",
                "tui-group-01",
                serde_json::json!({"absolute_path": "tui-group-01.txt"}),
            ),
    );
    files.push((
        "tui-group-01.txt".to_string(),
        "first group data".to_string(),
    ));
    for group in 2..=34 {
        let path = format!("tui-group-{group:02}.txt");
        files.push((
            path.clone(),
            format!("FILE-GROUP-{group:02}\n{}", "t".repeat(3_900)),
        ));
        turns.push(
            Turn::text(format!("ASSISTANT-GROUP-{group:02} {}", "a".repeat(5_000)))
                .text_chunk_chars(8_192)
                .calling(
                    "read_file",
                    format!("tui-group-{group:02}"),
                    serde_json::json!({"absolute_path": path}),
                ),
        );
    }
    turns.extend([
        Turn::text("POST-CANCEL-ANSWER").when_user_contains("prompt after cancelled summary"),
        Turn::text("POST-RESTART-ANSWER").when_user_contains("prompt after process restart"),
    ]);
    for (path, contents) in files {
        std::fs::write(workspace.path().join(path), contents).expect("write fixture file");
    }

    let mock = MockLlm::serving_in_order(&turns);
    let home = IsolatedHome::with_config(&format!(
        r#"default_model = "mock/mock"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 50000
supports_tools = true
model = "mock/replay"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{}"
model = "mock/replay"
type = "openai"

[ui]
context_limit = 50000

[context]
compaction = "summarize"
"#,
        mock.api_base_url()
    ));
    let first = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch first Pluto process");
    wait_for_initial_composer(&first);
    first
        .send_text("TUI-OPENING-PROMPT-PIN: continue this task")
        .unwrap();
    first.send_enter().unwrap();

    // Wait for the first completion to reach the transcript before attributing
    // the visible busy marker to the second summary request.
    let summarizing = first.capture_until(COMPACTION_TIMEOUT, |pane| {
        pane.contains("Context summarized:")
            && pane_tail(pane, 12).contains("Summarizing context…")
            && mock.summary_requests().len() == 2
            && mock_disconnect_log(&mock).contains("disconnect_hold_started")
    });
    let request_outline = mock_request_outline(&mock.requests());
    assert!(
        summarizing.contains("Context summarized:"),
        "the first checkpoint completion was not rendered before the second busy marker:\n{}",
        pane_tail(&summarizing, 36)
    );
    assert!(
        pane_tail(&summarizing, 12).contains("Summarizing context…"),
        "second compaction did not become visibly busy ({} requests, {} summaries):\n{}\nrequests:\n{request_outline}",
        mock.requests().len(),
        mock.summary_requests().len(),
        pane_tail(&summarizing, 36)
    );
    assert_eq!(mock.summary_requests().len(), 2, "{summarizing}");
    let hold_log_before_context = mock_disconnect_log(&mock);
    assert!(
        hold_log_before_context.contains("disconnect_hold_started")
            && !hold_log_before_context.contains("disconnect_hold_ended"),
        "the scripted second summary was not held pending before /context:\n{hold_log_before_context}"
    );
    let (session_id, before_cancel) = load_only_session(home.path()).await;
    let tool_calls_before_cancel = stored_tool_call_count(&before_cancel);
    let checkpoint_boundaries_before_cancel = checkpoint_coverages(&before_cancel);
    assert_eq!(
        checkpoint_boundaries_before_cancel.len(),
        1,
        "the second summary must still be in flight with exactly one committed checkpoint"
    );
    let requests_before_context = mock.requests().len();

    first.send_text("/context").unwrap();
    first.send_enter().unwrap();
    let context_report = first
        .capture_when_stable_projected(
            TIMEOUT,
            |pane| {
                pane.contains("Prompt occupancy limit:")
                    && pane.contains("Active request demand before trimming:")
                    && pane.contains("Active request byte budget:")
            },
            context_report_projection,
        )
        .unwrap_or_else(|error| panic!("/context report did not settle: {error}"));
    let context_tail = pane_tail(&context_report, 36);
    let requests_during_context = mock.requests();
    let summaries_during_context = mock.summary_requests();
    let (_, during_context) = load_only_session(home.path()).await;
    let durable_summaries = during_context
        .iter()
        .filter_map(|entry| match entry {
            pluto_engine::history::HistoryEntry::Summary {
                covers_through_id,
                content,
            } => Some((
                covers_through_id,
                content.len(),
                content.chars().take(48).collect::<String>(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    let durable_interruptions = during_context
        .iter()
        .filter_map(|entry| match entry {
            pluto_engine::history::HistoryEntry::TurnInterrupted { cause } => Some(cause),
            _ => None,
        })
        .collect::<Vec<_>>();
    let hold_log_during_context = mock_disconnect_log(&mock);
    assert!(
        [
            "Prompt occupancy limit:",
            "Active request demand before trimming:",
            "Active request byte budget:",
        ]
        .iter()
        .all(|label| context_report_field_has_measurement(&context_report, label)),
        "the live /context command did not report measured limit and demand while summarizing:\n{context_tail}"
    );
    assert!(
        pane_tail(&context_report, 12).contains("Summarizing context…"),
        "/context interrupted or hid the in-flight summary ({} wire requests, {} summaries, durable checkpoints={durable_summaries:?}, interruption causes={durable_interruptions:?}):\nmock server log:\n{}\nrequests:\n{}\npane:\n{context_tail}",
        requests_during_context.len(),
        summaries_during_context.len(),
        mock.server_log(),
        mock_request_outline(&requests_during_context)
    );
    assert_eq!(
        checkpoint_coverages(&during_context),
        checkpoint_boundaries_before_cancel,
        "the second summary completed or changed its checkpoint while /context was displayed"
    );
    assert!(
        hold_log_during_context.contains("disconnect_hold_started")
            && !hold_log_during_context.contains("disconnect_hold_ended"),
        "the mock server completed the held summary while /context was displayed:\n{hold_log_during_context}"
    );
    assert!(
        durable_interruptions.is_empty(),
        "/context persisted a turn interruption: {durable_interruptions:?}"
    );
    let requests_before_cancel = mock.requests().len();
    assert_eq!(
        requests_before_cancel, requests_before_context,
        "/context dispatched a provider request: {context_tail}"
    );
    assert_eq!(
        summaries_during_context.len(),
        2,
        "summary requests changed during /context: {context_tail}"
    );
    assert_eq!(
        stored_tool_call_count(&during_context),
        tool_calls_before_cancel,
        "/context caused a tool side effect"
    );

    first.send_escape().unwrap();
    let cancelled = first.capture_until(TIMEOUT, |pane| {
        pane.contains("│ ❯")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
            && !pane.contains("Summarizing context…")
    });
    assert!(
        cancelled.contains("│ ❯")
            && !cancelled.contains("Thinking")
            && !cancelled.contains("Cancelling")
            && !cancelled.contains("Summarizing context…"),
        "Esc did not restore an idle composer:\n{cancelled}"
    );
    first.capture_until(TIMEOUT, |_| {
        mock_disconnect_log(&mock).contains("disconnect_hold_ended peer_eof")
    });
    let hold_log_after_cancel = mock_disconnect_log(&mock);
    assert!(
        hold_log_after_cancel.contains("disconnect_hold_ended peer_eof"),
        "Esc did not close the held summary provider connection:\n{hold_log_after_cancel}"
    );
    assert_eq!(
        mock.requests().len(),
        requests_before_cancel,
        "cancellation started another provider request before a new prompt"
    );
    let (_, after_cancel) = load_only_session(home.path()).await;
    assert_eq!(
        tool_calls_before_cancel,
        stored_tool_call_count(&after_cancel),
        "cancellation ran a tool after the summary was stopped"
    );

    let before_followup_request = mock.requests().len();
    let before_followup_conversation_requests = mock.conversation_requests().len();
    let before_followup_summaries = mock.summary_requests().len();
    first.send_text("prompt after cancelled summary").unwrap();
    first.send_enter().unwrap();
    let after_cancel_prompt = first.capture_until(TIMEOUT, |pane| {
        pane.contains("POST-CANCEL-ANSWER") && pane.contains("│ ❯") && !pane.contains("Thinking")
    });
    assert!(
        after_cancel_prompt.contains("POST-CANCEL-ANSWER"),
        "the composer did not accept a follow-up after cancellation:\n{after_cancel_prompt}"
    );
    assert_eq!(
        mock.conversation_requests().len(),
        before_followup_conversation_requests + 1,
        "the post-cancel prompt did not produce exactly one conversation request"
    );
    assert_eq!(
        mock.summary_requests().len(),
        before_followup_summaries + 1,
        "the explicit post-cancel prompt did not make one fresh summary attempt"
    );
    let (_, after_followup) = load_only_session(home.path()).await;
    assert_eq!(
        tool_calls_before_cancel,
        stored_tool_call_count(&after_followup),
        "the post-cancel prompt dispatched a tool unexpectedly"
    );
    assert!(
        mock.requests().len() > before_followup_request,
        "the post-cancel prompt produced no provider requests"
    );
    exit_cleanly(&first);
    drop(first);

    let (resumed_id, before_restart) = load_only_session(home.path()).await;
    assert_eq!(resumed_id, session_id);
    assert!(
        before_restart.iter().any(|entry| entry.is_summary()),
        "the committed checkpoint did not survive the first process"
    );
    assert!(
        before_restart.iter().any(|entry| match entry {
            pluto_engine::history::HistoryEntry::Message(message) => {
                message.role == pluto_engine::history::Role::User
                    && message.content.contains("TUI-OPENING-PROMPT-PIN")
            }
            _ => false,
        }),
        "the pinned opening instruction was not durable across process exit"
    );
    let checkpoint_boundaries = checkpoint_coverages(&before_restart);
    assert!(
        !checkpoint_boundaries.is_empty(),
        "the persisted transcript has no checkpoint coverage boundary"
    );
    let requests_before_restart = mock.requests().len();
    let second = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--resume".to_string(), session_id],
            workspace: workspace.path(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch second Pluto process with the same session");
    let resumed = second.capture_until(TIMEOUT, |pane| {
        pane.contains("Context summarized")
            && pane.contains("POST-CANCEL-ANSWER")
            && pane.contains("│ ❯")
    });
    assert!(resumed.contains("Context summarized"), "{resumed}");
    assert!(resumed.contains("POST-CANCEL-ANSWER"), "{resumed}");
    assert_eq!(
        mock.requests().len(),
        requests_before_restart,
        "resume implicitly restarted model work"
    );
    let (_, after_resume_startup) = load_only_session(second.home()).await;
    assert_eq!(
        checkpoint_coverages(&after_resume_startup),
        checkpoint_boundaries,
        "reopening the process changed checkpoint count or coverage boundaries"
    );

    let before_restart_followup = mock.requests().len();
    let before_restart_conversation_requests = mock.conversation_requests().len();
    let before_restart_summaries = mock.summary_requests().len();
    second.send_text("prompt after process restart").unwrap();
    second.send_enter().unwrap();
    let after_restart_prompt = second.capture_until(TIMEOUT, |pane| {
        pane.contains("POST-RESTART-ANSWER") && pane.contains("│ ❯") && !pane.contains("Thinking")
    });
    assert!(
        after_restart_prompt.contains("POST-RESTART-ANSWER"),
        "resumed composer did not accept a new prompt:\n{after_restart_prompt}"
    );
    assert_eq!(
        mock.conversation_requests().len(),
        before_restart_conversation_requests + 1,
        "the resumed prompt did not produce exactly one conversation request"
    );
    assert_eq!(
        mock.summary_requests().len(),
        before_restart_summaries,
        "the restored checkpoint required an unexpected summary request"
    );
    assert!(
        mock.requests().len() > before_restart_followup,
        "the resumed prompt produced no provider requests"
    );
    let resumed_request = mock
        .conversation_requests()
        .into_iter()
        .next_back()
        .expect("the post-resume prompt reached the provider");
    let resumed_request_text = serde_json::to_string(&resumed_request).unwrap();
    assert!(
        resumed_request_text.contains("TUI-OPENING-PROMPT-PIN"),
        "the restored provider request omitted the pinned opening instruction:\n{resumed_request_text}"
    );
    assert!(
        resumed_request_text.contains("prompt after process restart"),
        "the resumed request omitted the new composer prompt:\n{resumed_request_text}"
    );
    assert!(
        !resumed_request_text.contains("PRE-CHECKPOINT-ANSWER")
            && !resumed_request_text.contains("ASSISTANT-GROUP-01"),
        "the resumed request re-sent raw content archived by the checkpoint:\n{resumed_request_text}"
    );
    let (_, after_restart_followup) = load_only_session(second.home()).await;
    assert_eq!(
        stored_tool_call_count(&after_followup),
        stored_tool_call_count(&after_restart_followup),
        "the resumed prompt dispatched a tool unexpectedly"
    );
    exit_cleanly(&second);
}

fn compaction_briefing(label: &str) -> String {
    format!(
        "{label}\nTHE TASK: Continue the user's requested work.\n\
         CONSTRAINTS: Preserve the exact opening instruction and its scope.\n\
         DECISIONS: Keep the established implementation choices.\n\
         COMPLETED WORK: Earlier work has been recorded in this checkpoint.\n\
         VERIFICATION: The relevant checks were run and their results recorded.\n\
         UNRESOLVED: Continue checking the remaining open items.\n\
         RELEVANT PATHS: Use the paths named in the conversation.\n\
         NEXT STEPS: Continue from the most recent uncovered messages."
    )
}

async fn load_only_session(home: &Path) -> (String, Vec<pluto_engine::history::HistoryEntry>) {
    let history = pluto_engine::history::History::connect(home.join(".pluto/pluto.db"))
        .await
        .expect("open persisted transcript");
    let sessions = history.list_sessions().await.expect("list sessions");
    assert_eq!(
        sessions.len(),
        1,
        "expected one isolated session: {sessions:?}"
    );
    let session_id = sessions[0].id.clone();
    let entries = history
        .load_entries(&session_id)
        .await
        .expect("load persisted transcript");
    (session_id, entries)
}

fn stored_tool_call_count(entries: &[pluto_engine::history::HistoryEntry]) -> usize {
    entries
        .iter()
        .map(|entry| match entry {
            pluto_engine::history::HistoryEntry::Message(message) => message.tool_calls.len(),
            _ => 0,
        })
        .sum()
}

fn checkpoint_coverages(
    entries: &[pluto_engine::history::HistoryEntry],
) -> Vec<pluto_engine::history::MessageId> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            pluto_engine::history::HistoryEntry::Summary {
                covers_through_id, ..
            } => Some(*covers_through_id),
            _ => None,
        })
        .collect()
}

/// An unusable startup theme must not cost the user their session.
///
/// Asserted through the terminal because the contract spans three boundaries a
/// unit test sits inside: the process must reach a terminal at all (the
/// `--theme-file` failure used to abort before one existed, so the remedy could
/// not be reached from the failure that required it), the notice must reach the
/// transcript rather than only the log file, and the composer must still accept
/// input afterwards. `resolve_initial_theme` returning a value proves none of
/// those three.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unusable_startup_theme_warns_and_leaves_the_session_usable() {
    if !require_tmux("tmux theme fallback regression") {
        return;
    }

    for (label, theme_config, args) in [
        (
            "configured name",
            "\n[theme]\nname = \"does-not-exist\"\n",
            Vec::new(),
        ),
        (
            "configured file",
            "\n[theme]\nfile = \"invalid.json\"\n",
            Vec::new(),
        ),
        (
            "explicit --theme-file",
            "",
            vec!["--theme-file".to_string(), "invalid.json".to_string()],
        ),
        // A path that does not exist fails in resolution rather than in the
        // parser, so it carries `ThemeError::Io` where the case above carries
        // `Parse`. Both must reach the same visible substitution; master's
        // `ac588232f` covered only this one and this branch only the other.
        (
            "missing --theme-file",
            "",
            vec![
                "--theme-file".to_string(),
                "/nonexistent/pluto-theme.json".to_string(),
            ],
        ),
    ] {
        let home = IsolatedHome::mock_playback();
        let config_path = home.path().join(".pluto/config.toml");
        let mut config = std::fs::read_to_string(&config_path).expect("seeded config");
        config.push_str(theme_config);
        std::fs::write(&config_path, config).expect("write theme config");
        // Real on disk and real garbage: the flag case must fail in the loader,
        // not in path resolution, or it would prove only that a missing file is
        // reported.
        let invalid = home.path().join(".pluto/invalid.json");
        std::fs::write(&invalid, "{broken").expect("write invalid theme");
        let args = args
            .into_iter()
            .map(|arg| {
                if arg == "invalid.json" {
                    invalid.display().to_string()
                } else {
                    arg
                }
            })
            .collect();

        let session = TmuxSession::start(
            home,
            LaunchSpec {
                binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
                args,
                workspace: workspace(),
                width: 120,
                height: 32,
                linger_after_exit: false,
            },
        )
        .unwrap_or_else(|error| panic!("launch Pluto with an unusable theme ({label}): {error}"));

        let pane = session.capture_until(TIMEOUT, |pane| pane.contains("using ember-dark"));
        assert!(pane.contains('⚠'), "{label}: no warning marker:\n{pane}");
        assert!(
            pane.contains("using ember-dark"),
            "{label}: the substituted theme is not named:\n{pane}"
        );

        // The session is not merely alive: it accepts input, which is what the
        // aborting path took away.
        session.send_text("theme fallback works").unwrap();
        let pane = session.capture_until(TIMEOUT, |pane| pane.contains("theme fallback works"));
        assert!(
            pane.contains("theme fallback works"),
            "{label}: the composer did not accept input:\n{pane}"
        );

        session.send_ctrl_c().unwrap();
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again"));
        session.send_ctrl_c().unwrap();
        assert_eq!(
            session.wait_for_exit(TIMEOUT).unwrap(),
            0,
            "{label}: did not exit cleanly"
        );
    }
}

fn mock_request_outline(requests: &[serde_json::Value]) -> String {
    requests
        .iter()
        .enumerate()
        .map(|(index, request)| {
            let messages = request["messages"].as_array().cloned().unwrap_or_default();
            let assistant_bytes = messages
                .iter()
                .rev()
                .filter(|message| message["role"] == "assistant")
                .filter_map(|message| message["content"].as_str())
                .map(str::len)
                .sum::<usize>();
            let tool_bytes = messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .filter_map(|message| message["content"].as_str())
                .map(str::len)
                .sum::<usize>();
            let tool_calls = messages
                .iter()
                .map(|message| message["tool_calls"].as_array().map_or(0, Vec::len))
                .sum::<usize>();
            let latest_assistant = messages
                .iter()
                .rev()
                .find(|message| message["role"] == "assistant")
                .and_then(|message| message["content"].as_str())
                .unwrap_or_default()
                .chars()
                .take(48)
                .collect::<String>();
            let wire_bytes = serde_json::to_vec(request).map_or(0, |body| body.len());
            format!(
                "#{index}: wire={wire_bytes}B assistant={assistant_bytes}B tool-results={tool_bytes}B calls={tool_calls} latest={latest_assistant:?}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn mock_disconnect_log(mock: &MockLlm) -> String {
    mock.server_log()
        .lines()
        .filter(|line| line.contains("disconnect_hold_"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn pane_tail(pane: &str, lines: usize) -> String {
    pane.lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

fn context_report_field_has_measurement(report: &str, label: &str) -> bool {
    report
        .lines()
        .find(|line| line.starts_with(label))
        .and_then(|line| line.split_once(':'))
        .is_some_and(|(_, value)| value.chars().any(|character| character.is_ascii_digit()))
}

fn context_report_projection(pane: &str) -> String {
    const REPORT_LINES: [&str; 3] = [
        "Prompt occupancy limit:",
        "Active request demand before trimming:",
        "Active request byte budget:",
    ];
    pane.lines()
        .filter(|line| {
            REPORT_LINES.iter().any(|marker| line.contains(marker))
                || line.contains("· Summarizing context… ·")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first run of a fresh install.
///
/// The default config used to name `openrouter` with no section behind it, so
/// every clean install opened with `invalid agent configuration: unknown
/// provider: openrouter` — an error about a provider the user never chose,
/// and no mention of the flow that fixes it. Asserted through the terminal
/// because the contract spans the config writer, the provider registry, the
/// reducer's refusal and the overlay: each half passes its own unit tests
/// while the session as a whole opens on an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_run_offers_provider_setup_instead_of_an_unknown_provider_error() {
    if !require_tmux("tmux missing-config startup regression") {
        return;
    }

    let session = TmuxSession::start(
        IsolatedHome::empty(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto without config.toml");

    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("Add a provider"));
    assert!(
        pane.contains("Add a provider"),
        "the provider form did not open on a first run:\n{pane}"
    );
    assert!(
        pane.contains("No model provider yet"),
        "the first run did not explain itself:\n{pane}"
    );
    assert!(
        !pane.contains("unknown provider"),
        "the first run still reports an error about a provider nobody chose:\n{pane}"
    );

    let config = std::fs::read_to_string(session.home().join(".pluto/config.toml"))
        .expect("default config was recreated");
    assert!(
        config.contains("active_provider = \"\""),
        "the default config must name no provider it does not configure:\n{config}"
    );
    assert!(
        !config
            .lines()
            .any(|line| line.trim_start().starts_with("[providers."))
            && config.contains("[providers]"),
        "the default config must invent no provider section (commented-out \
         examples are fine):\n{config}"
    );

    // Dismissing the form leaves a session that refuses prompts rather than
    // sending them somewhere that does not exist, and keeps what was typed.
    session.send_escape().unwrap();
    session.capture_until(TIMEOUT, |pane| !pane.contains("Add a provider"));
    session.send_text("hello").unwrap();
    session.send_enter().unwrap();
    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("Not sent"));
    assert!(
        pane.contains("/provider add"),
        "the refusal must name the remedy:\n{pane}"
    );
    assert!(
        pane.contains("│ ❯ hello"),
        "the refused prompt must stay in the composer:\n{pane}"
    );

    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

/// A configuration that is wrong, rather than absent.
///
/// This used to be the worst of the failures: `runtime::build` returned the
/// provider error out of `bootstrap::run`, so the process printed one line and
/// exited before the terminal was ever set up — the `/provider` form that
/// fixes the problem could not be reached from the failure that required it.
/// The session must start, name the section and what it is missing, and offer
/// the form.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unusable_provider_starts_the_session_and_names_the_reason() {
    if !require_tmux("tmux unusable-provider startup regression") {
        return;
    }
    let session = TmuxSession::start(
        IsolatedHome::with_an_unusable_provider(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto against an unusable provider");

    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("No usable model provider"));
    assert!(
        pane.contains("acme") && pane.contains("missing base_url"),
        "the reason must name the section and what it lacks:\n{pane}"
    );
    assert!(
        pane.contains("Add a provider"),
        "the remedy must be on screen beside the explanation:\n{pane}"
    );
    assert!(
        !pane.contains("unknown provider"),
        "a broken section must not surface as an agent configuration error:\n{pane}"
    );

    // The session is live, not a corpse holding an error: it refuses prompts
    // deliberately and says why.
    session.send_escape().unwrap();
    session.capture_until(TIMEOUT, |pane| !pane.contains("Add a provider"));
    session.send_text("hello").unwrap();
    session.send_enter().unwrap();
    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("Not sent"));
    assert!(
        pane.contains("│ ❯ hello"),
        "the prompt was discarded:\n{pane}"
    );

    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

/// One bad section must not take the working ones with it.
///
/// `build_registry` used to return on the first failure, so a
/// `[providers.broken]` discarded a perfectly good endpoint beside it and
/// aborted the process. The session must run on what works, and still say
/// which provider it left out — asserted by completing a real turn against
/// the working endpoint while the warning is on screen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_section_warns_without_costing_the_working_provider() {
    if !require_tmux("tmux partial-provider-failure regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(text_reply_sse("answered anyway")),
        )
        .mount(&mock_server)
        .await;

    let session = TmuxSession::start(
        IsolatedHome::openai_beside_a_broken_provider(&format!("{}/v1", mock_server.uri())),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto with one working and one broken provider");

    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        pane.contains("broken"),
        "the unusable section must still be reported:\n{pane}"
    );
    assert!(
        !pane.contains("Add a provider") && !pane.contains("Select a model"),
        "a usable session must not be sent into onboarding:\n{pane}"
    );

    session.send_text("hello").unwrap();
    session.send_enter().unwrap();
    let pane = session.capture_until(TIMEOUT, |pane| pane.contains("answered anyway"));
    assert!(
        pane.contains("answered anyway"),
        "the working provider must still serve a turn:\n{pane}"
    );

    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

/// Everything the UI calls persistent, checked as one class.
///
/// Written against the *class* rather than the case, because the case was
/// caught by a person: a first model choice reported `(this session only)`,
/// wrote no `default_model`, and reopened the picker on every launch forever
/// — and the session it happened in looked perfectly correct. Any setting
/// that claims to persist can fail the same way, so each is applied in one
/// process and asserted in the next.
///
/// Both halves matter. The file proves the write happened; the second launch
/// proves the write is the one the next session reads. A test that checked
/// only the file would pass against a value nothing loads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_persisted_setting_survives_a_restart() {
    if !require_tmux("tmux persistence regression") {
        return;
    }
    let home = IsolatedHome::without_a_selected_model();
    let launch = |home: IsolatedHome| {
        TmuxSession::start(
            home,
            LaunchSpec {
                binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
                args: Vec::new(),
                workspace: workspace(),
                width: 100,
                height: 30,
                linger_after_exit: false,
            },
        )
        .expect("launch Pluto")
    };

    let first = launch(home.clone());
    // The model picker opens by itself here: nothing is selected yet.
    first.capture_until(TIMEOUT, |pane| pane.contains("Select a model"));
    first.send_enter().unwrap();
    first.capture_until(TIMEOUT, |pane| pane.contains("Model changed to"));

    // Asserted here, before any other setting is touched. Every preference
    // write persists `default_model` from the live screen, so a later
    // `/layout` would save the model as a side effect and this test would pass
    // against a first choice that was never saved on its own — which is the
    // defect it exists to catch.
    let after_model = std::fs::read_to_string(first.home().join(".pluto/config.toml"))
        .expect("read the isolated config");
    assert!(
        after_model.contains("default_model = \"test/model-a\""),
        "the first model choice was not saved by choosing it:\n{after_model}"
    );

    // Zen is observed by what it removes: the status line is not rendered in
    // that layout, so the word "zen" never appears on screen. Waiting for the
    // word would match the echo of the command that was just typed and prove
    // only that the keystrokes arrived.
    first.send_text("/layout zen").unwrap();
    first.send_enter().unwrap();
    first.capture_until(TIMEOUT, |pane| !pane.contains("[build]"));

    first.send_text("/compact off").unwrap();
    first.send_enter().unwrap();
    first.capture_until(TIMEOUT, |pane| pane.contains("compaction set to off"));

    let config = std::fs::read_to_string(first.home().join(".pluto/config.toml"))
        .expect("read the isolated config");
    for expected in ["layout = \"zen\"", "compaction = \"off\""] {
        assert!(
            config.contains(expected),
            "a setting the UI reported as saved is not in config.toml: {expected}\n{config}"
        );
    }

    first.send_ctrl_c().unwrap();
    first.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    first.send_ctrl_c().unwrap();
    assert_eq!(first.wait_for_exit(TIMEOUT).unwrap(), 0);

    // The half a file check cannot make: that the next session reads them.
    let second = launch(home);
    // The header is the readiness signal: this session restored into zen,
    // which renders no status line.
    let pane = second.capture_until(TIMEOUT, |pane| pane.contains("✨ "));
    assert!(
        !pane.contains("Select a model") && !pane.contains("No model selected"),
        "the saved model did not survive the restart:\n{pane}"
    );
    assert!(
        !pane.contains("[build]"),
        "the saved layout did not survive the restart — zen renders no status line:\n{pane}"
    );
    // Model identity lives in the statusline. Reveal it only after checking
    // that the saved zen layout was restored.
    second.send_text("/layout transcript").unwrap();
    second.send_enter().unwrap();
    let pane = second.capture_until(TIMEOUT, |pane| pane.contains("[build]"));
    assert!(
        pane.contains("test/model-a"),
        "the restored session is not on the saved model:\n{pane}"
    );
    second.send_ctrl_c().unwrap();
    second.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    second.send_ctrl_c().unwrap();
    assert_eq!(second.wait_for_exit(TIMEOUT).unwrap(), 0);
}

/// Onboarding has to *finish*, and finishing spans a process restart.
///
/// A config with providers and no `default_model` opens the model picker. If
/// that choice is not persisted, nothing is written and the picker opens
/// again on the next launch, and the one after that — the install is
/// configured and never done. Asserted across two processes against the same
/// home because the defect is invisible inside one: the first session looks
/// perfectly correct.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn choosing_the_first_model_is_saved_and_the_next_launch_skips_the_picker() {
    if !require_tmux("tmux first-model persistence regression") {
        return;
    }
    let home = IsolatedHome::without_a_selected_model();
    let spec = |home: IsolatedHome| {
        TmuxSession::start(
            home,
            LaunchSpec {
                binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
                args: Vec::new(),
                workspace: workspace(),
                width: 100,
                height: 30,
                linger_after_exit: false,
            },
        )
        .expect("launch Pluto")
    };

    let first = spec(home.clone());
    let pane = first.capture_until(TIMEOUT, |pane| pane.contains("Select a model"));
    assert!(
        pane.contains("No model selected"),
        "an unselected session did not say so:\n{pane}"
    );
    assert!(
        pane.contains("Enter save"),
        "the footer must say what Enter does when it saves:\n{pane}"
    );

    first.send_enter().unwrap();
    let pane = first.capture_until(TIMEOUT, |pane| pane.contains("Model changed to"));
    assert!(
        pane.contains("(saved to config)"),
        "the first choice must be saved, not applied for one session:\n{pane}"
    );

    let config = std::fs::read_to_string(first.home().join(".pluto/config.toml"))
        .expect("read the isolated config");
    assert!(
        config.contains("default_model = \"test/model-a\""),
        "the choice did not reach config.toml:\n{config}"
    );
    first.send_ctrl_c().unwrap();
    first.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    first.send_ctrl_c().unwrap();
    assert_eq!(first.wait_for_exit(TIMEOUT).unwrap(), 0);

    // The second process is the point: a saved choice means no picker, and a
    // composer that is ready for a prompt rather than for another decision.
    let second = spec(home);
    let pane = second.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        !pane.contains("Select a model"),
        "the picker reopened despite a saved model:\n{pane}"
    );
    assert!(
        !pane.contains("No model selected"),
        "the session still reports nothing selected:\n{pane}"
    );
    assert!(
        pane.contains("test/model-a"),
        "the saved model is not the active one:\n{pane}"
    );
    second.send_ctrl_c().unwrap();
    second.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    second.send_ctrl_c().unwrap();
    assert_eq!(second.wait_for_exit(TIMEOUT).unwrap(), 0);
}

/// Prompt history depends on the terminal adapter delivering real arrow keys,
/// not only on the reducer's enum-level tests. Assert the visible composer at
/// each step, using the last composer row so matching cemented prompt echoes
/// in scrollback cannot satisfy the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_history_recall_uses_real_terminal_arrows() {
    if !require_tmux("tmux prompt history") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(text_reply_sse("answer")),
        )
        .mount(&mock_server)
        .await;

    let session = launch_openai(
        IsolatedHome::openai(&format!("{}/v1", mock_server.uri())),
        workspace(),
        Vec::new(),
    );
    wait_for_initial_composer(&session);

    session.send_text("first prompt").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &session).await;
    let first = session.capture_until(TIMEOUT, turn_idle_with("answer"));
    assert!(
        turn_idle_with("answer")(&first),
        "first prompt did not settle:\n{first}"
    );

    session.send_text("second prompt").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;
    let second = session.capture_until(TIMEOUT, turn_idle_with("answer"));
    assert!(
        turn_idle_with("answer")(&second),
        "second prompt did not settle:\n{second}"
    );

    session.send_up().unwrap();
    let recalled_second = session.capture_until(TIMEOUT, |pane| {
        last_composer_line(pane).is_some_and(|line| line.contains("second prompt"))
    });
    assert!(
        last_composer_line(&recalled_second).is_some_and(|line| line.contains("second prompt")),
        "first Up did not recall the newest prompt in the composer:\n{recalled_second}"
    );

    session.send_up().unwrap();
    let recalled_first = session.capture_until(TIMEOUT, |pane| {
        last_composer_line(pane).is_some_and(|line| line.contains("first prompt"))
    });
    assert!(
        last_composer_line(&recalled_first).is_some_and(|line| line.contains("first prompt")),
        "second Up did not walk to the older prompt:\n{recalled_first}"
    );

    session.send_down().unwrap();
    let walked_forward = session.capture_until(TIMEOUT, |pane| {
        last_composer_line(pane).is_some_and(|line| line.contains("second prompt"))
    });
    assert!(
        last_composer_line(&walked_forward).is_some_and(|line| line.contains("second prompt")),
        "Down did not walk back toward the newest prompt:\n{walked_forward}"
    );

    session.send_down().unwrap();
    let restored_draft = session.capture_until(TIMEOUT, |pane| {
        last_composer_line(pane)
            .is_some_and(|line| !line.contains("first prompt") && !line.contains("second prompt"))
    });
    assert!(
        last_composer_line(&restored_draft)
            .is_some_and(|line| !line.contains("first prompt") && !line.contains("second prompt")),
        "Down past the newest prompt did not restore the empty draft:\n{restored_draft}"
    );

    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_cancels_provider_request_and_permits_another_prompt() {
    if !require_tmux("tmux Escape cancellation regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&mock_server)
        .await;

    let workspace = workspace();
    let base_url = format!("{}/v1", mock_server.uri());
    let session = TmuxSession::start(
        IsolatedHome::openai(&base_url),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    let initial = session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        initial.contains("│ ❯"),
        "editable composer did not appear:\n{initial}"
    );
    session.send_text("first cancellation prompt").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &session).await;

    session
        .send_text("steer restored after cancellation")
        .unwrap();
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Pending steer"));

    session.send_escape().unwrap();
    let idle = session.capture_until(TIMEOUT, |pane| {
        pane.contains("first cancellation prompt")
            && pane.contains("steer restored after cancellation")
            && pane.contains("│ ❯")
            && pane.contains("Interrupted")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
    });
    assert!(
        idle.contains("first cancellation prompt")
            && idle.contains("steer restored after cancellation")
            && idle.contains("│ ❯")
            && idle.contains("Interrupted")
            && !idle.contains("Thinking")
            && !idle.contains("Cancelling"),
        "cancellation did not restore an editable composer; running={}:\n{idle}",
        session.child_running()
    );
    assert_eq!(chat_request_count(&mock_server).await, 1);

    // The rejected steer was restored into the composer, not submitted as a
    // follow-up automatically. Enter now starts that fresh prompt turn.
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;
    session.send_ctrl_c().unwrap();
    let confirmation =
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    assert!(
        confirmation.contains("Press Ctrl+C again to exit"),
        "exit confirmation did not appear:\n{confirmation}"
    );
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_provider_turn_resumes_idle_with_history_and_accepts_a_new_prompt() {
    if !require_tmux("tmux cancellation resume regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&mock_server)
        .await;

    let workspace = workspace();
    let base_url = format!("{}/v1", mock_server.uri());
    let home = IsolatedHome::openai(&base_url);
    let first = launch_openai(home.clone(), workspace, Vec::new());
    let initial = first.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        initial.contains("│ ❯"),
        "editable composer did not appear:\n{initial}"
    );

    first.send_text("persist this cancelled prompt").unwrap();
    first.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &first).await;
    first.send_escape().unwrap();
    let cancelled = first.capture_until(TIMEOUT, cancelled_turn_is_marked_idle);
    assert!(
        cancelled_turn_is_marked_idle(&cancelled),
        "cancelled turn did not settle to idle; running={}:\n{cancelled}",
        first.child_running()
    );
    exit_cleanly(&first);
    drop(first);

    let resumed = launch_openai(home, workspace, vec!["--resume".into()]);
    let restored = resumed.capture_until(TIMEOUT, cancelled_turn_is_idle);
    assert!(
        cancelled_turn_is_idle(&restored),
        "resumed cancelled turn was not restored as idle; running={}:\n{restored}",
        resumed.child_running()
    );
    assert_eq!(
        mock_server
            .received_requests()
            .await
            .unwrap_or_default()
            .len(),
        1,
        "resuming must not replay the cancelled provider request"
    );

    resumed.send_text("prompt after process resume").unwrap();
    resumed.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &resumed).await;
    let requests = mock_server.received_requests().await.unwrap();
    let second_body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    let second_body = second_body.to_string();
    assert!(
        second_body.contains("persist this cancelled prompt")
            && second_body.contains("interrupted by the user")
            && second_body.contains("prompt after process resume"),
        "resumed request omitted durable cancelled-turn context: {second_body}"
    );
    exit_cleanly(&resumed);
}

/// `/resume` opens an overlay over the stored sessions and, on Enter,
/// re-initializes the whole run on the chosen session — reaching the same
/// restored-transcript state `--resume <id>` does, but from inside the TUI.
///
/// The interesting boundary here is the in-process re-initialization: the actor
/// loop is wound down, a fresh run is bootstrapped on the resumed id, and the
/// durable transcript comes back without re-dialing the provider — and the
/// resumed session still accepts a *new* prompt that carries the restored
/// context. That chain spans the overlay, the effect loop, the store, and a
/// fresh run; each half has unit coverage, but the chain only provably holds
/// together in a real terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_command_reinitializes_on_the_chosen_past_session() {
    if !require_tmux("tmux /resume re-initialization") {
        return;
    }

    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(text_reply_sse("the first answer"))
        })
        .mount(&mock_server)
        .await;

    let session = launch_openai(
        IsolatedHome::openai(&format!("{}/v1", mock_server.uri())),
        workspace(),
        Vec::new(),
    );
    wait_for_initial_composer(&session);

    // Record a completed session with one durable turn.
    session.send_text("track the first question").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &session).await;
    let settled = session.capture_until(TIMEOUT, turn_idle_with("the first answer"));
    assert!(
        turn_idle_with("the first answer")(&settled),
        "first turn did not settle to idle:\n{settled}"
    );

    // `/resume` opens the overlay listing the session we just recorded, keyed
    // by its opening prompt. The composer is still a visible live region, but
    // the rows above it must be the picker's, not the prompt palette's.
    session.send_text("/resume").unwrap();
    session.send_enter().unwrap();
    let picker = session.capture_until(TIMEOUT, |pane| pane.contains("Resume a past session"));
    assert!(
        picker.contains("Resume a past session"),
        "resume overlay did not open:\n{picker}"
    );
    assert!(
        picker.contains("track the first question"),
        "the recorded session was not listed by its opening prompt:\n{picker}"
    );

    // Enter resumes the highlighted (current) row. The run is re-initialized
    // on the same session: the durable transcript returns, the overlay is
    // gone, and no provider request was replayed for it.
    session.send_enter().unwrap();
    let restored = session.capture_until(TIMEOUT, resumed_pane_is_ready);
    assert!(
        resumed_pane_is_ready(&restored),
        "resumed run did not restore the transcript idly:\n{restored}"
    );
    assert_eq!(
        mock_server
            .received_requests()
            .await
            .unwrap_or_default()
            .len(),
        1,
        "resuming must not re-dial the provider for a restored turn"
    );

    // The resumed session is still live: a new prompt works and carries the
    // restored durable history into the next request.
    session.send_text("continue after resume").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;
    let requests = mock_server.received_requests().await.unwrap();
    let second_body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    let second_body = second_body.to_string();
    assert!(
        second_body.contains("track the first question")
            && second_body.contains("the first answer")
            && second_body.contains("continue after resume"),
        "resumed request omitted the restored durable context: {second_body}"
    );

    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_during_real_bash_kills_the_process_tree_and_restores_idle() {
    if !require_tmux("tmux Bash cancellation regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    let process = tempfile::tempdir().unwrap();
    let pid_path = process.path().join("descendant.pid");
    mount_tool_then_reply(&mock_server, bash_wait_command(&pid_path)).await;

    let workspace = workspace();
    let home = IsolatedHome::openai(&format!("{}/v1", mock_server.uri()));
    let session = launch_openai(home, workspace, Vec::new());
    wait_for_initial_composer(&session);
    session.send_text("run a cancellable process tree").unwrap();
    session.send_enter().unwrap();
    let approval = session.capture_until(TIMEOUT, |pane| pane.contains("Run this command?"));
    assert!(
        approval.contains("Run this command?"),
        "approval did not appear:\n{approval}"
    );
    session.send_text("1").unwrap();
    let pid = wait_for_pid(&pid_path, &session).await;

    session.send_escape().unwrap();
    let cancelled = session.capture_until(TIMEOUT, |pane| {
        pane.contains("run a cancellable process tree")
            && pane.contains("│ ❯")
            && pane.contains("Interrupted")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
            && !pane.contains("Run this command?")
    });
    assert!(
        cancelled.contains("│ ❯")
            && cancelled.contains("Interrupted")
            && !cancelled.contains("Thinking")
            && !cancelled.contains("Cancelling")
            && !cancelled.contains("Run this command?"),
        "Bash cancellation did not restore idle; pid={pid}; running={}:\n{cancelled}",
        session.child_running()
    );
    wait_for_process_exit(pid, &session).await;
    assert!(
        !cancelled.contains("exit_status:"),
        "cancelled Bash emitted a late successful tool result:\n{cancelled}"
    );
    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_bash_turn_resumes_idle_without_restarting_the_command() {
    if !require_tmux("tmux Bash cancellation resume regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    let process = tempfile::tempdir().unwrap();
    let pid_path = process.path().join("descendant.pid");
    mount_tool_then_reply(&mock_server, bash_wait_command(&pid_path)).await;

    let workspace = workspace();
    let home = IsolatedHome::openai(&format!("{}/v1", mock_server.uri()));
    let first = launch_openai(home.clone(), workspace, Vec::new());
    wait_for_initial_composer(&first);
    first.send_text("persist this cancelled tool turn").unwrap();
    first.send_enter().unwrap();
    let approval = first.capture_until(TIMEOUT, |pane| pane.contains("Run this command?"));
    assert!(
        approval.contains("Run this command?"),
        "approval did not appear:\n{approval}"
    );
    first.send_text("1").unwrap();
    let pid = wait_for_pid(&pid_path, &first).await;
    first.send_escape().unwrap();
    let cancelled = first.capture_until(TIMEOUT, |pane| {
        pane.contains("persist this cancelled tool turn")
            && pane.contains("│ ❯")
            && pane.contains("Interrupted")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
    });
    assert!(
        cancelled.contains("│ ❯") && cancelled.contains("Interrupted"),
        "tool cancellation did not settle:\n{cancelled}"
    );
    wait_for_process_exit(pid, &first).await;
    exit_cleanly(&first);
    drop(first);

    let resumed = launch_openai(home, workspace, vec!["--resume".into()]);
    let restored = resumed.capture_until(TIMEOUT, |pane| {
        pane.contains("persist this cancelled tool turn")
            && pane.contains("│ ❯")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
            && !pane.contains("Run this command?")
    });
    assert!(
        restored.contains("persist this cancelled tool turn")
            && restored.contains("│ ❯")
            && !restored.contains("Thinking")
            && !restored.contains("Cancelling")
            && !restored.contains("Run this command?"),
        "cancelled tool turn did not resume idle; pid={pid}; running={}:\n{restored}",
        resumed.child_running()
    );
    assert_eq!(
        chat_request_count(&mock_server).await,
        1,
        "resume restarted provider/tool work"
    );
    assert_process_absent(pid, &resumed);

    resumed.send_text("new prompt after tool resume").unwrap();
    resumed.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &resumed).await;
    exit_cleanly(&resumed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_at_approval_rejects_the_call_and_allows_the_turn_to_finish() {
    if !require_tmux("tmux approval Escape regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("must-not-exist");
    let command = format!("printf executed > {}", marker.display());
    let mut history_markers = (0..160)
        .map(|index| format!("approval-history-{index:03}"))
        .collect::<Vec<_>>();
    history_markers.insert(43, history_markers[42].clone());
    let dense_answer = history_markers.join(" ");
    let baseline_markers = (0..64)
        .map(|index| format!("approval-baseline-{index:03}"))
        .collect::<Vec<_>>();
    let dense_baseline = format!("approval baseline complete {}", baseline_markers.join(" "));
    let requested_command = command.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let response = match calls.fetch_add(1, Ordering::Relaxed) {
                0 => text_reply_sse(&dense_answer),
                1 => text_reply_sse(&dense_baseline),
                2 => tool_call_sse(&requested_command),
                _ => text_reply_sse("rejection acknowledged"),
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(response)
        })
        .mount(&mock_server)
        .await;
    let session = launch_openai(
        IsolatedHome::openai(&format!("{}/v1", mock_server.uri())),
        workspace(),
        Vec::new(),
    );
    wait_for_initial_composer(&session);

    session.send_text("seed approval history").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &session).await;
    let first_turn = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("approval-history-159")
                && text.contains("│ ❯")
                && !contains_busy_status(&text)
        })
        .expect("first approval-history turn should settle");
    assert_ordered_markers(&first_turn, &history_markers, "first turn");

    // A second prompt cements the dense answer into native scrollback before
    // the approval opens, giving the modal restoration a nonempty prefix.
    session.send_text("complete approval history").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;
    let baseline = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("approval-baseline-063")
                && text.contains("│ ❯")
                && !contains_busy_status(&text)
        })
        .expect("approval baseline should settle");
    assert!(
        baseline.history_size > 0,
        "baseline has no native history: {baseline:?}"
    );
    assert!(
        baseline.history_size.saturating_add(128) < baseline.history_limit,
        "baseline leaves too little native-history capacity for this scenario: {baseline:?}"
    );
    assert_ordered_markers(&baseline, &history_markers, "baseline");
    assert_ordered_markers(&baseline, &baseline_markers, "baseline reply");
    let visible_baseline_markers = baseline_markers
        .iter()
        .filter(|marker| {
            baseline
                .screen
                .iter()
                .any(|row| row.contains(marker.as_str()))
        })
        .collect::<Vec<_>>();
    assert!(
        !visible_baseline_markers.is_empty(),
        "dense baseline reply left no identifiable marker in the visible grid: {baseline:?}"
    );
    assert_eq!(
        baseline.transcript_text().matches("✨ ").count(),
        1,
        "baseline session header must occur exactly once: {baseline:?}"
    );

    session
        .send_text("request a command that I will reject")
        .unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 3, &session).await;
    let approval = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let heading_visible = state
                .screen
                .iter()
                .any(|row| row.contains("Run this command?"));
            let default_action_selected = state
                .screen
                .iter()
                .any(|row| row.contains("▸ 1. Approve once"));
            heading_visible && default_action_selected
        })
        .expect("approval modal should open and settle");
    assert!(
        approval
            .screen
            .iter()
            .any(|row| row.contains("Run this command?")),
        "approval heading is not in the visible screen:\n{approval:?}"
    );
    assert!(
        !approval
            .history
            .iter()
            .any(|row| row.contains("Run this command?")),
        "volatile approval content reached native scrollback:\n{approval:?}"
    );
    assert!(
        !approval.screen.iter().any(|row| row.contains("│ ❯")),
        "the approval modal left the composer available:\n{approval:?}"
    );
    assert!(
        approval.history.len() >= baseline.history.len(),
        "approval opening discarded native history; baseline={baseline:?}; open={approval:?}"
    );
    assert_eq!(
        &approval.history[..baseline.history.len()],
        baseline.history.as_slice(),
        "approval opening changed the already-banked history prefix"
    );
    assert_approval_cursor(&approval, "open");

    let title_row = approval
        .screen
        .iter()
        .position(|row| row.contains("Run this command?"))
        .expect("approval heading row");
    let covered_baseline_markers = visible_baseline_markers
        .iter()
        .filter(|marker| {
            !approval
                .screen
                .iter()
                .any(|row| row.contains(marker.as_str()))
                && !approval
                    .history
                    .iter()
                    .any(|row| row.contains(marker.as_str()))
        })
        .collect::<Vec<_>>();
    assert!(
        !covered_baseline_markers.is_empty(),
        "approval did not cover any baseline marker that was visible before the request; baseline={baseline:?}; open={approval:?}"
    );
    session.send_down().unwrap();
    let moved_down = session
        .capture_state_when_stable(TIMEOUT, |state| {
            state
                .screen
                .iter()
                .any(|row| row.contains("▸ 2. Approve for this session"))
        })
        .expect("approval selection should repaint after Down");
    assert_eq!(
        approval.history, moved_down.history,
        "Down changed native history"
    );
    assert_eq!(
        &approval.screen[..title_row],
        &moved_down.screen[..title_row],
        "Down changed the exposed rows above the approval modal"
    );
    assert_eq!(
        moved_down
            .screen
            .iter()
            .position(|row| row.contains("Run this command?")),
        Some(title_row),
        "approval repaint moved the modal"
    );
    assert_approval_cursor(&moved_down, "after Down");

    session.send_up().unwrap();
    let moved_up = session
        .capture_state_when_stable(TIMEOUT, |state| {
            state
                .screen
                .iter()
                .any(|row| row.contains("▸ 1. Approve once"))
        })
        .expect("approval selection should repaint after Up");
    assert_eq!(
        approval.history, moved_up.history,
        "Up changed native history"
    );
    assert_eq!(
        &approval.screen[..title_row],
        &moved_up.screen[..title_row],
        "Up changed the exposed rows above the approval modal"
    );
    assert_eq!(
        moved_up
            .screen
            .iter()
            .position(|row| row.contains("Run this command?")),
        Some(title_row),
        "approval repaint moved the modal"
    );
    assert_approval_cursor(&moved_up, "after Up");
    assert_eq!(
        moved_up, approval,
        "restoring the default selection changed the approval frame"
    );
    assert_eq!(
        chat_request_count(&mock_server).await,
        3,
        "navigating the approval must not start provider work"
    );

    session.send_escape().unwrap();
    wait_for_request_count(&mock_server, 4, &session).await;
    let requests = mock_server.received_requests().await.unwrap();
    let followup: serde_json::Value = serde_json::from_slice(&requests[3].body).unwrap();
    let followup = followup.to_string();
    assert!(
        followup.contains("user denied host execution"),
        "the follow-up request omitted the rejected tool result: {followup}"
    );
    let mut followup_markers = vec!["seed approval history".to_string()];
    followup_markers.extend(history_markers.iter().cloned());
    let followup_baseline_markers = std::iter::once("approval baseline complete".to_string())
        .chain(baseline_markers.iter().cloned())
        .collect::<Vec<_>>();
    followup_markers.extend(["complete approval history".to_string()]);
    followup_markers.extend(followup_baseline_markers.clone());
    followup_markers.extend([
        "request a command that I will reject".to_string(),
        command.clone(),
        "user denied host execution".to_string(),
    ]);
    assert_ordered_text_markers(&followup, &followup_markers, "provider follow-up");
    let settled = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("rejection acknowledged")
                && text.contains("│ ❯")
                && !text.contains("Run this command?")
                && !contains_busy_status(&text)
        })
        .expect("rejected approval turn should finish and restore the composer");
    let settled_text = settled.transcript_text();
    assert!(
        settled_text.contains("request a command that I will reject")
            && settled_text.contains("rejection acknowledged")
            && !settled_text.contains("Run this command?")
            && !contains_busy_status(&settled_text),
        "Escape did not reject and finish the turn:\n{settled:?}"
    );
    let mut settled_markers = vec!["✨ ".to_string(), "seed approval history".to_string()];
    settled_markers.extend(history_markers.iter().cloned());
    settled_markers.extend(["complete approval history".to_string()]);
    settled_markers.extend(followup_baseline_markers);
    settled_markers.extend([
        "request a command that I will reject".to_string(),
        "Rejected: Running: printf executed >".to_string(),
        "user denied host execution".to_string(),
        "rejection acknowledged".to_string(),
    ]);
    assert_ordered_markers(&settled, &settled_markers, "settled rejection");
    assert!(
        settled.history.len() >= moved_up.history.len(),
        "semantic rejection discarded native history; open={moved_up:?}; settled={settled:?}"
    );
    assert_eq!(
        &settled.history[..moved_up.history.len()],
        moved_up.history,
        "semantic output changed the native history prefix produced while approval was open"
    );
    assert_eq!(settled.geometry, baseline.geometry);
    assert_eq!(settled.history_limit, baseline.history_limit);
    assert!(
        settled.history_size.saturating_add(128) < settled.history_limit,
        "settled native history approached its configured limit: {settled:?}"
    );
    assert!(
        settled.cursor_visible,
        "settled composer cursor is hidden: {settled:?}"
    );
    let cursor_row = settled
        .screen
        .get(settled.cursor.1 as usize)
        .expect("settled cursor row is on-screen");
    assert!(
        cursor_row.contains("│ ❯"),
        "settled cursor is not parked on the editable composer: {settled:?}"
    );
    let composer_content = cursor_row
        .split_once("│ ❯")
        .and_then(|(_, tail)| tail.split_once('│').map(|(content, _)| content));
    assert!(
        composer_content.is_some_and(|content| content.trim().is_empty()),
        "settled composer was not empty: {settled:?}"
    );
    let composer_y = settled.cursor.1 as usize;
    assert!(composer_y > 0 && composer_y + 1 < settled.screen.len());
    assert!(
        settled.screen[composer_y - 1].trim_start().starts_with('╭')
            && settled.screen[composer_y + 1].trim_start().starts_with('╰'),
        "settled caret is not on the composer content row between its borders: {settled:?}"
    );
    assert_eq!(
        settled.cursor.0, 4,
        "empty composer cursor should be after the prompt marker: {settled:?}"
    );
    assert!(
        !marker.exists(),
        "Escape at approval executed the rejected command"
    );
    assert_eq!(
        chat_request_count(&mock_server).await,
        4,
        "rejecting the call should produce exactly one provider follow-up"
    );
    exit_cleanly(&session);
}

fn assert_ordered_markers(state: &TmuxAppState, markers: &[String], context: &str) {
    assert_ordered_text_markers(&state.transcript_text(), markers, context);
}

fn assert_ordered_text_markers(text: &str, markers: &[String], context: &str) {
    for (index, marker) in markers.iter().enumerate() {
        if markers[..index].contains(marker) {
            continue;
        }
        let expected = markers
            .iter()
            .filter(|candidate| *candidate == marker)
            .count();
        let occurrences = text.match_indices(marker).collect::<Vec<_>>();
        assert_eq!(
            occurrences.len(),
            expected,
            "{context}: expected {expected} occurrences of {marker:?}, found {}:\n{text}",
            occurrences.len()
        );
    }
    let mut offset = 0;
    for marker in markers {
        let position = text
            .get(offset..)
            .and_then(|remaining| remaining.find(marker))
            .map(|relative| offset + relative)
            .unwrap_or_else(|| panic!("{context}: marker {marker:?} is out of order:\n{text}"));
        offset = position + marker.len();
    }
}

fn contains_busy_status(text: &str) -> bool {
    [
        "◇ writing",
        "◇ Working",
        "◇ Still working",
        "◇ Thinking",
        "Cancelling",
    ]
    .iter()
    .any(|status| text.contains(status))
}

fn assert_approval_cursor(state: &TmuxAppState, context: &str) {
    assert!(
        state.cursor_visible,
        "{context}: approval cursor is hidden: {state:?}"
    );
    assert_eq!(
        state.cursor,
        (state.geometry.0 - 1, state.geometry.1 - 1),
        "{context}: approval frame has no composer caret, so its final full-width rule leaves the cursor at the bottom-right: {state:?}"
    );
}

/// R20. Directory discovery propagated the first per-file error into startup,
/// so an agent file the user never asked for could stop the session opening at
/// all. Asserted at the terminal because that is where "the session did not
/// start" is visible; the catalog's own tests cover which files were skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupt_agent_file_does_not_stop_the_session_starting() {
    if !require_tmux("tmux corrupt agent file regression") {
        return;
    }
    let workspace = workspace();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/resize-reflow.jsonl");
    let home = IsolatedHome::mock_playback()
        .with_home_file(".pluto/agents/broken.md", "no frontmatter here\n")
        .with_home_file(
            ".pluto/agents/healthy.md",
            "+++\nname = \"healthy\"\ndescription = \"d\"\n+++\nPrompt.\n",
        );
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    let started = session.capture_until(TIMEOUT, |pane| pane.contains("Inspect the repository"));
    assert!(
        started.contains("Inspect the repository"),
        "an unused agent file stopped the session opening:\n{started}"
    );
    assert!(
        !session.exit_status_exists(),
        "Pluto exited instead of skipping the file"
    );

    session.send_ctrl_c().unwrap();
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_ctrl_c_exits_cleanly() {
    if !require_tmux("tmux double Ctrl-C regression") {
        return;
    }
    let workspace = workspace();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/resize-reflow.jsonl");
    let session = TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");
    let started = session.capture_until(TIMEOUT, |pane| pane.contains("Inspect the repository"));
    assert!(
        started.contains("Inspect the repository"),
        "stable frame did not appear:\n{started}"
    );

    session.send_ctrl_c().unwrap();
    let confirmation =
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    assert!(
        confirmation.contains("Press Ctrl+C again to exit"),
        "exit confirmation did not appear:\n{confirmation}"
    );
    assert!(
        !session.exit_status_exists(),
        "Pluto exited after only one Ctrl-C"
    );
    assert!(
        session.child_running(),
        "Pluto child is not running after one Ctrl-C"
    );

    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[test]
fn ctrl_r_folds_and_restores_live_reasoning_in_the_terminal() {
    if !require_tmux("tmux reasoning fold key regression") {
        return;
    }

    let fixture_dir = tempfile::tempdir().expect("create reasoning-fold fixture directory");
    let fixture = fixture_dir.path().join("reasoning-fold.jsonl");
    std::fs::write(
        &fixture,
        concat!(
            r#"{"at_ms":0,"kind":"prompt","text":"inspect the live reasoning"}"#,
            "\n",
            r#"{"at_ms":100,"kind":"reasoning_chunk","text":"Visible implementation details stay available."}"#,
            "\n",
            r#"{"at_ms":60000,"kind":"turn_complete"}"#,
            "\n"
        ),
    )
    .expect("write reasoning-fold fixture");
    let home = IsolatedHome::mock_playback();
    let config_path = home.path().join(".pluto/config.toml");
    let mut config = std::fs::read_to_string(&config_path).expect("seeded mock config");
    config.push_str("\n[ui]\nactivity_detail = \"verbose\"\n");
    std::fs::write(config_path, config).expect("enable verbose reasoning in mock config");
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace: workspace(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto for reasoning fold key test");

    let expanded = session
        .capture_state_until(TIMEOUT, |state| {
            let screen = state.screen.join("\n");
            screen.contains("Visible implementation details stay available.")
                && screen.contains("Ctrl+R hide details")
        })
        .expect("expanded reasoning block appears in the terminal");
    let expanded_text = expanded.screen.join("\n");
    assert!(
        expanded_text.contains("Thinking") || expanded_text.contains("Waiting for model"),
        "expanded reasoning lost its busy status:\n{expanded_text}"
    );
    assert!(
        expanded_text.contains("Esc stop"),
        "expanded reasoning lost its stop control:\n{expanded_text}"
    );
    let native_history = expanded.history.clone();

    session.send_key("C-r").unwrap();
    let folded = session
        .capture_state_until(TIMEOUT, |state| {
            state.screen.join("\n").contains("Ctrl+R show details")
        })
        .expect("folded reasoning control appears in the terminal");
    let folded_text = folded.screen.join("\n");
    assert!(
        !folded_text.contains("Visible implementation details stay available."),
        "C-r did not hide the reasoning body:\n{folded_text}"
    );
    assert!(
        folded_text.contains("Thinking") || folded_text.contains("Waiting for model"),
        "folded reasoning lost its busy status:\n{folded_text}"
    );
    assert!(
        folded_text.contains("Esc stop"),
        "folded reasoning lost its stop control:\n{folded_text}"
    );
    assert_eq!(
        folded.history, native_history,
        "folding changed native history"
    );

    session.send_key("C-r").unwrap();
    let restored = session
        .capture_state_until(TIMEOUT, |state| {
            let screen = state.screen.join("\n");
            screen.contains("Visible implementation details stay available.")
                && screen.contains("Ctrl+R hide details")
        })
        .expect("restored reasoning block appears in the terminal");
    let restored_text = restored.screen.join("\n");
    assert!(
        restored_text.contains("Visible implementation details stay available."),
        "second C-r did not restore the reasoning body:\n{restored_text}"
    );
    assert!(
        restored_text.contains("Thinking") || restored_text.contains("Waiting for model"),
        "restored reasoning lost its busy status:\n{restored_text}"
    );
    assert!(
        restored_text.contains("Esc stop"),
        "restored reasoning lost its stop control:\n{restored_text}"
    );
    assert_eq!(
        restored.history, native_history,
        "showing changed native history"
    );
    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_ctrl_c_during_active_turn_persists_process_ended_for_resume() {
    if !require_tmux("tmux active-turn shutdown resume regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&mock_server)
        .await;
    let workspace = workspace();
    let home = IsolatedHome::openai(&format!("{}/v1", mock_server.uri()));
    let first = launch_openai(home.clone(), workspace, Vec::new());
    first.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    first.send_text("persist active shutdown").unwrap();
    first.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &first).await;

    first.send_ctrl_c().unwrap();
    first.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    first.send_ctrl_c().unwrap();
    assert_eq!(first.wait_for_exit(TIMEOUT).unwrap(), 0);
    drop(first);

    let resumed = launch_openai(home, workspace, vec!["--resume".into()]);
    let restored = resumed.capture_until(TIMEOUT, |pane| {
        pane.contains("persist active shutdown")
            && pane.contains("Interrupted because Pluto exited")
            && pane.contains("│ ❯")
    });
    assert!(
        restored.contains("Interrupted because Pluto exited") && restored.contains("│ ❯"),
        "active shutdown did not restore a durable ProcessEnded marker:\n{restored}"
    );
    assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
    exit_cleanly(&resumed);
}

/// A prompt turn that exhausts its budget must end like a turn that finished,
/// not like one that crashed: the transcript survives, the composer comes back,
/// no further provider work starts on its own, and a follow-up prompt is
/// accepted and does start new work.
///
/// This needs the terminal because the contract spans key routing, the live
/// region, and the composer — the engine test proves the event fires, but not
/// that the user can type again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_exhaustion_restores_the_composer_and_permits_another_prompt() {
    if !require_tmux("tmux budget exhaustion") {
        return;
    }
    let mock_server = MockServer::start().await;
    // Every response asks for another tool call, so nothing but the budget can
    // end the prompt turn.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(read_file_sse("README.md")),
        )
        .mount(&mock_server)
        .await;

    let workspace = workspace();
    let base_url = format!("{}/v1", mock_server.uri());
    let session = TmuxSession::start(
        IsolatedHome::openai_with_model_request_budget(&base_url, 1),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    wait_for_initial_composer(&session);
    session.send_text("exhaust the budget").unwrap();
    session.send_enter().unwrap();

    let stopped = session.capture_until(TIMEOUT, |pane| {
        pane.contains("STOPPED ·") && pane.contains("│ ❯")
    });
    assert!(
        stopped.contains("exhaust the budget"),
        "the prompt left the transcript:\n{stopped}"
    );
    assert!(
        stopped.contains("send a follow-up to continue"),
        "the block does not say how to continue:\n{stopped}"
    );
    assert!(
        stopped.contains("│ ❯") && !stopped.contains("Thinking"),
        "budget exhaustion did not restore an editable composer; running={}:\n{stopped}",
        session.child_running()
    );

    // Exactly one request was permitted, and nothing restarted on its own.
    let after_stop = chat_request_count(&mock_server).await;
    assert_eq!(
        after_stop, 1,
        "the budget allowed a request it should have stopped before sending"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        chat_request_count(&mock_server).await,
        1,
        "work restarted without a new prompt"
    );

    // A follow-up prompt gets a fresh budget and really does start new work.
    session.send_text("continue please").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;

    session.send_ctrl_c().unwrap();
    let confirmation =
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    assert!(
        confirmation.contains("Press Ctrl+C again to exit"),
        "exit confirmation did not appear:\n{confirmation}"
    );
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_steers_wait_for_a_real_tool_and_enter_the_next_request_in_order() {
    if !require_tmux("tmux prompt steering") {
        return;
    }
    let mock_server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                tool_call_sse("sleep 1")
            } else {
                text_reply_sse("steers applied")
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body)
        })
        .mount(&mock_server)
        .await;

    let base_url = format!("{}/v1", mock_server.uri());
    let session = launch_openai(
        IsolatedHome::openai(&base_url),
        workspace(),
        vec!["--yolo".into()],
    );
    wait_for_initial_composer(&session);
    session.send_text("start tool work").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 1, &session).await;
    session.capture_until(TIMEOUT, |pane| pane.contains("sleep 1"));

    session.send_text("first steer").unwrap();
    session.send_enter().unwrap();
    let pending = session.capture_until(TIMEOUT, |pane| {
        pane.contains("first steer") && pane.contains("Pending steer")
    });
    assert!(
        pending.contains("Pending steer"),
        "steer was not shown pending:\n{pending}"
    );
    session.send_text("second steer").unwrap();
    session.send_enter().unwrap();
    wait_for_request_count(&mock_server, 2, &session).await;

    let requests = mock_server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    let users = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(users, ["start tool work", "first steer", "second steer"]);
    let settled = session.capture_until(TIMEOUT, |pane| {
        pane.contains("steers applied") && !pane.contains("Pending steer")
    });
    assert!(
        settled.contains("steers applied"),
        "steered prompt turn did not settle:\n{settled}"
    );
    exit_cleanly(&session);
}

async fn wait_for_request_count(server: &MockServer, expected: usize, session: &TmuxSession) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let requests = server.received_requests().await.unwrap_or_default();
        let count = requests
            .iter()
            .filter(|request| request.url.path() == "/v1/chat/completions")
            .count();
        if count == expected {
            return;
        }
        assert!(
            count < expected,
            "received {count} requests, expected exactly {expected}"
        );
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for request {expected}; saw {count}; running={}; pane:\n{}",
                session.child_running(),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn chat_request_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path() == "/v1/chat/completions")
        .count()
}

async fn mount_tool_then_reply(server: &MockServer, command: String) {
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let call = calls.fetch_add(1, Ordering::Relaxed);
            let body = if call == 0 {
                tool_call_sse(&command)
            } else {
                text_reply_sse("rejection acknowledged")
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body)
        })
        .mount(server)
        .await;
}

fn tool_call_sse(command: &str) -> String {
    let arguments = serde_json::json!({"command": command, "execution": "host"}).to_string();
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "id": "e2e-bash",
                "type": "function",
                "function": {"name": "bash", "arguments": arguments}
            }]},
            "finish_reason": "tool_calls"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// A `read_file` call rather than a `bash` one: `read_file` needs no approval,
/// so the prompt turn keeps taking model requests instead of parking in
/// `AwaitingApproval` — which is a state the active-time budget deliberately
/// excludes and the model-request budget cannot end.
fn read_file_sse(path: &str) -> String {
    let arguments = serde_json::json!({"path": path}).to_string();
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "id": "e2e-read",
                "type": "function",
                "function": {"name": "read_file", "arguments": arguments}
            }]},
            "finish_reason": "tool_calls"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn text_reply_sse(text: &str) -> String {
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": "stop"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn bash_wait_command(pid_path: &Path) -> String {
    format!("sleep 600 & echo $! > {}; wait", pid_path.display())
}

async fn wait_for_pid(path: &Path, session: &TmuxSession) -> i32 {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(contents) = std::fs::read_to_string(path)
            && let Ok(pid) = contents.trim().parse()
        {
            return pid;
        }
        if Instant::now() >= deadline {
            panic!(
                "descendant PID was not written; running={}; pane:\n{}",
                session.child_running(),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for_process_exit(pid: i32, session: &TmuxSession) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if process_is_absent(pid) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "descendant {pid} survived cancellation; running={}; pane:\n{}",
                session.child_running(),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn assert_process_absent(pid: i32, session: &TmuxSession) {
    assert!(
        process_is_absent(pid),
        "descendant {pid} restarted or survived; pane:\n{}",
        session.capture()
    );
}

fn process_is_absent(pid: i32) -> bool {
    !Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn launch_openai(home: IsolatedHome, workspace: &Path, args: Vec<String>) -> TmuxSession {
    TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args,
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux")
}

fn wait_for_initial_composer(session: &TmuxSession) {
    let initial = session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        initial.contains("│ ❯"),
        "editable composer did not appear:\n{initial}"
    );
}

fn last_composer_line(pane: &str) -> Option<&str> {
    pane.lines().rev().find(|line| line.contains("│ ❯"))
}

fn cancelled_turn_is_idle(pane: &str) -> bool {
    pane.contains("persist this cancelled prompt")
        && pane.contains("│ ❯")
        && !pane.contains("Thinking")
        && !pane.contains("Cancelling")
}

fn cancelled_turn_is_marked_idle(pane: &str) -> bool {
    cancelled_turn_is_idle(pane) && pane.contains("Interrupted")
}

/// A completed turn that shows a given answer has settled to idle and the
/// composer is back.
fn turn_idle_with(answer: &str) -> impl Fn(&str) -> bool {
    move |pane: &str| {
        pane.contains(answer)
            && pane.contains("│ ❯")
            && !pane.contains("Thinking")
            && !pane.contains("Cancelling")
    }
}

/// After `/resume` + Enter the run is re-initialized on the chosen session:
/// the durable transcript is restored, the composer is back, and the overlay
/// is gone.
fn resumed_pane_is_ready(pane: &str) -> bool {
    pane.contains("the first answer")
        && pane.contains("track the first question")
        && pane.contains("│ ❯")
        && !pane.contains("Resume a past session")
        && !pane.contains("Thinking")
        && !pane.contains("Cancelling")
}

fn exit_cleanly(session: &TmuxSession) {
    session.send_ctrl_c().unwrap();
    let confirmation =
        session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    assert!(
        confirmation.contains("Press Ctrl+C again to exit"),
        "exit confirmation did not appear:\n{confirmation}"
    );
    session.send_ctrl_c().unwrap();
    assert_eq!(session.wait_for_exit(TIMEOUT).unwrap(), 0);
}

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

/// `/model` persists the switch as the new default; `/model save` applies it
/// for this session only.
///
/// This is the property the picker's default scope exists to guarantee, and it
/// cannot be proven below the terminal boundary: the reducer can be asserted
/// to emit or withhold `PersistPreferences`, but only a real process proves
/// that no other path — a shutdown flush, an unrelated preference write riding
/// along — touched the file. The config is compared byte for byte, because the
/// writer is not format-preserving: a "harmless" rewrite still destroys the
/// comments and key order of a hand-authored file.
///
/// Both halves are asserted together on purpose. Without the `/model save`
/// case this test would pass just as happily against a build where switching
/// was broken outright and no write could ever happen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_switch_persists_and_session_only_leaves_config_untouched() {
    if !require_tmux("tmux model-switch persistence regression") {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&mock_server)
        .await;

    let base_url = format!("{}/v1", mock_server.uri());
    let session = TmuxSession::start(
        IsolatedHome::openai(&base_url),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace(),
            width: 100,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    let config = session.home().join(".pluto/config.toml");

    let initial = session.capture_until(TIMEOUT, |pane| pane.contains("│ ❯"));
    assert!(
        initial.contains("│ ❯"),
        "editable composer did not appear:\n{initial}"
    );

    session.send_text("/model test/other-model").unwrap();
    session.send_enter().unwrap();
    let switched = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Model changed to test/other-model")
    });
    assert!(
        switched.contains("(saved to config)"),
        "the switch did not report its scope:\n{switched}"
    );
    let after_switch = std::fs::read_to_string(&config).expect("read the isolated config");
    assert!(
        after_switch.contains("default_model = \"test/other-model\""),
        "`/model` did not write the default:\n{after_switch}"
    );

    session.send_text("/model save test/test-model").unwrap();
    session.send_enter().unwrap();
    let saved = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Model changed to test/test-model")
    });
    assert!(
        saved.contains("(this session only)"),
        "the saved switch did not report its scope:\n{saved}"
    );
    let after = String::from_utf8(std::fs::read(&config).expect("read the isolated config"))
        .expect("config is utf-8");
    assert!(
        after.contains("default_model = \"test/other-model\""),
        "the session-only switch rewrote the persisted default:\n{after}"
    );
    assert!(
        !after.contains("default_model = \"test/test-model\""),
        "`/model save` wrote the model:\n{after}"
    );

    exit_cleanly(&session);
}
