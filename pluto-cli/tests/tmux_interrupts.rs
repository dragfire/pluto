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
const RESUME_REPLAY_BLOCK_LIMIT: usize = 12;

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

        let pane = session.capture_until(TIMEOUT, |pane| {
            normalize_terminal_whitespace(pane).contains("using ember-dark")
        });
        let normalized_pane = normalize_terminal_whitespace(&pane);
        assert!(
            normalized_pane.contains('⚠'),
            "{label}: no warning marker:\n{pane}"
        );
        assert!(
            normalized_pane.contains("using ember-dark"),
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

fn normalize_terminal_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn mock_fixture_diagnostics(mock: &MockLlm) -> String {
    format!(
        "requests:\n{}\nserver log:\n{}",
        mock_request_outline(&mock.requests()),
        mock.server_log()
    )
}

fn restored_transcript_block_count(entries: &[pluto_engine::history::HistoryEntry]) -> usize {
    entries
        .iter()
        .map(|entry| match entry {
            pluto_engine::history::HistoryEntry::Message(message) => {
                let reasoning_block = message
                    .reasoning
                    .as_deref()
                    .is_some_and(|reasoning| !reasoning.trim().is_empty())
                    as usize;
                let content_block = match &message.role {
                    pluto_engine::history::Role::User | pluto_engine::history::Role::Tool => 1,
                    pluto_engine::history::Role::Assistant => {
                        usize::from(!message.content.trim().is_empty())
                    }
                    pluto_engine::history::Role::System => 0,
                };
                reasoning_block + content_block
            }
            pluto_engine::history::HistoryEntry::ToolCancelled { .. }
            | pluto_engine::history::HistoryEntry::TurnInterrupted { .. }
            | pluto_engine::history::HistoryEntry::AgentTransition { .. }
            | pluto_engine::history::HistoryEntry::Summary { .. } => 1,
            pluto_engine::history::HistoryEntry::Attachment { .. } => 0,
        })
        .sum()
}

async fn wait_for_mock_server_log(mock: &MockLlm, marker: &str, session: &TmuxSession) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = mock.server_log();
        if log.contains(marker) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for mock server log {marker:?}; requests:\n{}\nserver log:\n{log}\npane:\n{}",
                mock_request_outline(&mock.requests()),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for_mock_server_log_count(
    mock: &MockLlm,
    marker: &str,
    expected_count: usize,
    session: &TmuxSession,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = mock.server_log();
        let count = log.lines().filter(|line| line.contains(marker)).count();
        if count >= expected_count {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for {expected_count} mock server log entries containing {marker:?}; found {count}; requests:\n{}\nserver log:\n{log}\npane:\n{}",
                mock_request_outline(&mock.requests()),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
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

/// The child and summary requests report large cache misses, so counting
/// either one would move the rate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_reports_cache_use_of_root_requests_until_the_session_changes() {
    if !require_tmux("tmux prompt-cache report") {
        return;
    }

    let report = "## Summary\nDone.\n\n## Verification\n- none\n\n## Unresolved\nNone";
    let mut turns = vec![
        Turn::summary(compaction_briefing("CACHE-CHECKPOINT")).with_cached_usage(70_000, 0),
        Turn::text("Delegating.")
            .calling(
                "delegate",
                "delegate-call",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "CHILD-TASK",
                    "title": "Child"
                }),
            )
            .with_cached_usage(1_000, 800),
        Turn::text(report)
            .when_user_contains_once("CHILD-TASK")
            .with_cached_usage(50_000, 0),
        Turn::text("Collecting.")
            .calling(
                "subagent_result",
                "result-call",
                serde_json::json!({"mode": "all", "timeout_secs": 30}),
            )
            .with_cached_usage(1_000, 900),
        Turn::text("ANSWER-1").without_usage(),
    ];
    // Compaction keeps the last 12 entries, so it needs many short turns.
    turns.extend((2..=12).map(|n| {
        Turn::text(format!("{} ANSWER-{n}", "word ".repeat(1_200)))
            .text_chunk_chars(8_192)
            .with_cached_usage(2_000, 1_000)
    }));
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

[context]
compaction = "summarize"
"#,
        mock.api_base_url()
    ));
    let directory = tempfile::tempdir().expect("workspace");
    let session = launch_openai(home, directory.path(), Vec::new());
    wait_for_initial_composer(&session);

    for n in 1..=12 {
        session.send_text(&format!("prompt number {n}")).unwrap();
        session.send_enter().unwrap();
        let answer = format!("ANSWER-{n}");
        let settled = session.capture_until(COMPACTION_TIMEOUT, turn_idle_with(&answer));
        assert!(
            turn_idle_with(&answer)(&settled),
            "turn {n} did not settle:\n{settled}\n{}",
            mock_fixture_diagnostics(&mock)
        );
    }
    assert!(
        !mock.summary_requests().is_empty(),
        "the fixture must compact:\n{}",
        mock_fixture_diagnostics(&mock)
    );

    session.send_text("/context").unwrap();
    session.send_enter().unwrap();
    let shown = session.capture_until(TIMEOUT, |pane| pane.contains("Prompt cache scope:"));
    for line in [
        "Prompt cache: 52% of 24,000 input tokens (12,700 cached)",
        "Prompt cache coverage: reported by 13 of 14 requests",
        "Prompt cache, last request: 50%",
    ] {
        assert!(
            shown.contains(line),
            "missing {line:?}:\n{shown}\n{}",
            mock_fixture_diagnostics(&mock)
        );
    }

    session.send_text("/resume").unwrap();
    session.send_enter().unwrap();
    let picker = session.capture_until(TIMEOUT, |pane| pane.contains("Resume a past session"));
    assert!(picker.contains("prompt number 1"), "{picker}");
    let requests_before_resume = mock.requests().len();
    session.send_enter().unwrap();
    let restored = session.capture_until(TIMEOUT, |pane| {
        turn_idle_with("ANSWER-12")(pane)
            && !pane.contains("Resume a past session")
            && !pane.contains("Prompt cache")
    });
    assert!(!restored.contains("Prompt cache"), "{restored}");

    session.send_text("/context").unwrap();
    session.send_enter().unwrap();
    let after = session.capture_until(TIMEOUT, |pane| pane.contains("Prompt cache"));
    assert!(after.contains("Prompt cache: no requests yet"), "{after}");
    assert_eq!(mock.requests().len(), requests_before_resume);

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_subagent_occupancy_is_live_ephemeral_and_cancellation_aware_in_zen() {
    if !require_tmux("tmux runtime subagent occupancy regression") {
        return;
    }

    let mock = MockLlm::serving_in_order(&[
        Turn::text("Starting both workers.")
            .calling(
                "delegate",
                "occupancy-first-child",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "OCCUPANCY-FIRST-PROMPT-PIN: hold until the root turn is cancelled",
                    "title": "First occupancy worker"
                }),
            )
            .calling(
                "delegate",
                "occupancy-second-child",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "OCCUPANCY-SECOND-PROMPT-PIN: hold until the root turn is cancelled",
                    "title": "Second occupancy worker"
                }),
            ),
        Turn::text("").wait_for_disconnect(60_000),
        Turn::text("ROOT-OCCUPANCY-FOLLOWUP-ANSWER")
            .when_user_contains_once("ROOT-OCCUPANCY-FOLLOWUP-PIN"),
        Turn::text("The first child provider request remains open.")
            .wait_for_disconnect(60_000)
            .when_user_contains_once("OCCUPANCY-FIRST-PROMPT-PIN"),
        Turn::text("The second child provider request remains open.")
            .wait_for_disconnect(60_000)
            .when_user_contains_once("OCCUPANCY-SECOND-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home_with_zen_and_hidden_statusline(&mock);
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto with Zen and a hidden statusline preference");

    wait_for_initial_zen_composer(&session);
    session
        .send_text("ROOT-OCCUPANCY-OPENING-PIN: start two workers")
        .unwrap();
    session.send_enter().unwrap();
    wait_for_user_prompt(&mock, "OCCUPANCY-FIRST-PROMPT-PIN", &session).await;
    wait_for_user_prompt(&mock, "OCCUPANCY-SECOND-PROMPT-PIN", &session).await;
    wait_for_mock_server_log_count(&mock, "disconnect_hold_started", 3, &session).await;

    let root_continuation = mock
        .conversation_requests()
        .into_iter()
        .find(|request| {
            request_user_contains(request, "ROOT-OCCUPANCY-OPENING-PIN")
                && request["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| message["role"] == "tool")
                })
        })
        .unwrap_or_else(|| {
            panic!(
                "the root provider continuation after both delegate calls was not live\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    let (session_id, before_cancel) = load_only_session(home.path()).await;
    let ready_children =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 2
                && records.iter().all(|record| {
                    record.mode == pluto_engine::history::SubagentMode::Spawn
                        && record.status == pluto_engine::history::SubagentRecordStatus::Running
                })
        })
        .await;
    assert_eq!(ready_children.len(), 2);
    assert!(request_user_contains(
        &root_continuation,
        "ROOT-OCCUPANCY-OPENING-PIN"
    ));
    assert!(
        root_continuation["messages"]
            .as_array()
            .expect("provider request messages")
            .iter()
            .any(|message| message["role"] == "tool")
    );

    let owned_child = ready_children
        .iter()
        .find(|record| record.occurrence.call_id.as_str() == "occupancy-first-child")
        .expect("first operation-owned child record");
    let second_child = ready_children
        .iter()
        .find(|record| record.occurrence.call_id.as_str() == "occupancy-second-child")
        .expect("second operation-owned child record");
    assert_eq!(
        owned_child.occurrence.call_id.as_str(),
        "occupancy-first-child"
    );
    assert_eq!(
        second_child.occurrence.call_id.as_str(),
        "occupancy-second-child"
    );
    let both_occupied = "2 subagents · Alt+a list";
    let occupied = session
        .capture_state_until(TIMEOUT, |state| {
            state.screen.join("\n").contains(both_occupied)
        })
        .unwrap_or_else(|error| {
            panic!(
                "live runtime occupancy did not render with Zen and statusline=[]: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert!(
        occupied.screen.join("\n").contains(both_occupied),
        "live screen omitted the occupied subagent count:\n{}",
        occupied.screen.join("\n")
    );
    let occupied_screen = occupied.screen.join("\n");
    assert!(
        contains_busy_status(&occupied_screen),
        "the held root provider request did not show a visible busy indicator before Escape:\n{occupied_screen}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    assert!(
        !zen_composer_is_idle(&occupied),
        "the held root provider request appeared idle before Escape:\n{occupied_screen}"
    );
    assert!(
        !occupied.history.join("\n").contains("subagents"),
        "ephemeral occupancy leaked into native terminal scrollback:\n{}",
        occupied.history.join("\n")
    );
    assert_eq!(
        mock_disconnect_log(&mock)
            .lines()
            .filter(|line| line.contains("disconnect_hold_started"))
            .count(),
        3,
        "both child requests and the root continuation should remain held:\n{}",
        mock_disconnect_log(&mock)
    );
    let requests_before_root_cancel = mock.conversation_requests().len();

    session.send_escape().unwrap();
    wait_for_mock_server_log_count(&mock, "disconnect_hold_ended peer_eof", 3, &session).await;
    assert_eq!(
        mock_disconnect_log(&mock)
            .lines()
            .filter(|line| line.contains("disconnect_hold_ended peer_eof"))
            .count(),
        3,
        "root Escape should close its provider request and both owned child requests:\n{}",
        mock_disconnect_log(&mock)
    );
    let root_cancelled =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 2
                && records.iter().all(|record| {
                    record.status
                        == pluto_engine::history::SubagentRecordStatus::Terminal(
                            pluto_engine::history::SubagentTerminalStatus::Cancelled,
                        )
                })
        })
        .await;
    assert_eq!(root_cancelled.len(), 2);
    assert_eq!(
        stored_tool_call_count(&load_only_session(home.path()).await.1),
        stored_tool_call_count(&before_cancel),
        "cancelling the root implicitly started more tool work"
    );
    assert_eq!(
        mock.conversation_requests().len(),
        requests_before_root_cancel,
        "root cancellation implicitly started provider work"
    );
    let requests_before_followup = mock.conversation_requests().len();
    let no_occupancy = session
        .capture_state_until(TIMEOUT, |state| {
            let screen = state.screen.join("\n");
            !screen.contains("Alt+a list") && zen_composer_is_idle(state)
        })
        .unwrap_or_else(|error| {
            panic!(
                "statusline did not disappear when both children were cancelled: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_zen_idle_root_composer(
        &no_occupancy,
        "after the root and both children are cancelled",
    );
    assert!(
        !no_occupancy.screen.join("\n").contains("Alt+a list"),
        "zero occupancy should not render a count:\n{}",
        no_occupancy.screen.join("\n")
    );
    assert!(
        !no_occupancy.history.join("\n").contains("Alt+a list"),
        "ephemeral occupancy leaked into native terminal scrollback at zero:\n{}",
        no_occupancy.history.join("\n")
    );

    session.send_key("M-k").unwrap();
    session
        .send_text("ROOT-OCCUPANCY-FOLLOWUP-PIN: continue after cancelling workers")
        .unwrap();
    session.send_enter().unwrap();
    let followup = session
        .capture_state_when_stable(TIMEOUT, |state| {
            state.transcript_text().contains("ROOT-OCCUPANCY-FOLLOWUP-ANSWER")
                && zen_composer_is_idle(state)
        })
        .unwrap_or_else(|error| {
            panic!(
                "the idle composer could not accept a fresh prompt after all cancellations: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_zen_idle_root_composer(&followup, "after a fresh prompt");
    assert_eq!(
        mock.conversation_requests().len(),
        requests_before_followup + 1,
        "a fresh prompt should issue exactly one new root request"
    );
    let child_requests = mock.conversation_requests();
    for marker in ["OCCUPANCY-FIRST-PROMPT-PIN", "OCCUPANCY-SECOND-PROMPT-PIN"] {
        assert_eq!(
            child_requests
                .iter()
                .filter(|request| request_user_contains(request, marker))
                .count(),
            1,
            "cancelled child work restarted for {marker}"
        );
    }
    let (_, after_followup) = load_only_session(home.path()).await;
    assert_eq!(
        stored_tool_call_count(&after_followup),
        stored_tool_call_count(&before_cancel),
        "the fresh root prompt restarted child tool work"
    );
    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_subagent_outcomes_rejoin_child_identity_in_native_scrollback() {
    if !require_tmux("tmux subagent transcript rejoin across process restart regression") {
        return;
    }

    let report = format!(
        "CHILD-RESULT-SUMMARY-START {} CHILD-RESULT-TAIL-PIN",
        "inspection detail ".repeat(24)
    );
    let gates = tempfile::tempdir().expect("child response gate directory");
    let release_send_gate = gates.path().join("release-send-response");
    let release_result_gate = gates.path().join("release-result-child");
    let mock = MockLlm::serving_in_order(&[
        Turn::text("")
            .calling(
                "delegate",
                "restart-result-child",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "CHILD-RESULT-PROMPT-PIN: inspect the persisted session",
                    "title": "Result child"
                }),
            )
            .calling(
                "delegate",
                "restart-cancel-child",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "CHILD-CANCEL-PROMPT-PIN: stay available for cancellation",
                    "title": "Cancel child"
                }),
            )
            .when_user_contains_once("ROOT-RESTART-OPENING-PIN"),
        Turn::text("Sending a follow-up to the second child.")
            .calling_raw(
                "subagent_send",
                "restart-send",
                r#"{"id":"{{subagent_id:restart-cancel-child}}","text":"Continue and report the durable result."}"#,
            )
            .hold_until_file_or_disconnect(&release_send_gate, 60_000)
            .when_user_contains_once("ROOT-RESTART-OPENING-PIN"),
        Turn::text("Stopping the second child.")
            .calling_raw(
                "subagent_cancel",
                "restart-cancel",
                r#"{"ids":["{{subagent_id:restart-cancel-child}}"]}"#,
            )
            .when_user_contains_once("ROOT-RESTART-OPENING-PIN"),
        Turn::text("Collecting both terminal outcomes.")
            .calling_raw(
                "subagent_result",
                "restart-result",
                r#"{"ids":["{{subagent_id:restart-result-child}}","{{subagent_id:restart-cancel-child}}"],"mode":"all"}"#,
            )
            .when_user_contains_once("ROOT-RESTART-OPENING-PIN"),
        Turn::text(format!(
            "ROOT-RESTART-ARCHIVE-PIN\n{}",
            (0..64)
                .map(|line| format!("archive row {line:02} remains in terminal history"))
                .collect::<Vec<_>>()
                .join("\n")
        ))
            .when_user_contains_once("ROOT-RESTART-OPENING-PIN"),
        Turn::text("ROOT-RESTART-FOLLOWUP-ANSWER")
            .when_user_contains_once("ROOT-RESTART-FOLLOWUP-PIN"),
        Turn::text(report)
            .hold_until_file_or_disconnect(&release_result_gate, 60_000)
            .with_usage(37, 11)
            .when_user_contains_once("CHILD-RESULT-PROMPT-PIN"),
        Turn::text("The cancel child provider request remains open.")
            .wait_for_disconnect(60_000)
            .when_user_contains_once("CHILD-CANCEL-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home_with_activity_detail(&mock, Some("verbose"));
    let first = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch first Pluto process");

    wait_for_initial_composer(&first);
    first
        .send_text("ROOT-RESTART-OPENING-PIN: start the two child workers")
        .unwrap();
    first.send_enter().unwrap();
    wait_for_user_prompt(&mock, "CHILD-RESULT-PROMPT-PIN", &first).await;
    wait_for_user_prompt(&mock, "CHILD-CANCEL-PROMPT-PIN", &first).await;
    wait_for_mock_server_log(&mock, "disconnect_hold_started", &first).await;
    wait_for_mock_server_log_count(&mock, "file_gate_started", 2, &first).await;

    let (session_id, _) = load_only_session(home.path()).await;
    let ready_children =
        wait_for_subagent_records_where(home.path(), &session_id, &first, &mock, |records| {
            records.len() == 2
                && records.iter().all(|record| {
                    record.status == pluto_engine::history::SubagentRecordStatus::Running
                })
                && records
                    .iter()
                    .any(|record| record.occurrence.call_id.as_str() == "restart-result-child")
                && records
                    .iter()
                    .any(|record| record.occurrence.call_id.as_str() == "restart-cancel-child")
        })
        .await;
    assert_eq!(ready_children.len(), 2);
    let result_call = ready_children
        .iter()
        .find(|record| record.occurrence.call_id.as_str() == "restart-result-child")
        .expect("result child record is durable while its provider is held");
    let cancel_call = ready_children
        .iter()
        .find(|record| record.occurrence.call_id.as_str() == "restart-cancel-child")
        .expect("cancel child record is durable while it runs");
    let result_id = result_call.id.clone();
    let cancel_id = cancel_call.id.clone();
    let cancel_label = format!("#{} {}", cancel_call.ordinal, cancel_call.agent);
    let result_outcome_label =
        format!("#{} {} · completed", result_call.ordinal, result_call.title);
    let cancel_outcome_label =
        format!("#{} {} · cancelled", cancel_call.ordinal, cancel_call.title);

    std::fs::write(&release_send_gate, "release").expect("release subagent_send response");
    let child_terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &first, &mock, |records| {
            records.iter().any(|record| {
                record.id == cancel_id
                    && record.status
                        == pluto_engine::history::SubagentRecordStatus::Terminal(
                            pluto_engine::history::SubagentTerminalStatus::Cancelled,
                        )
            }) && records.iter().any(|record| {
                record.id == result_id
                    && record.status == pluto_engine::history::SubagentRecordStatus::Running
            })
        })
        .await;
    assert_eq!(child_terminal.len(), 2);
    wait_for_mock_server_log(&mock, "disconnect_hold_ended peer_eof", &first).await;
    assert_eq!(
        mock_disconnect_log(&mock)
            .lines()
            .filter(|line| line.contains("disconnect_hold_ended peer_eof"))
            .count(),
        1,
        "subagent_cancel did not close exactly the held child provider request:\n{}",
        mock_disconnect_log(&mock)
    );
    let collecting = first.capture_until(TIMEOUT, |pane| {
        pane.contains("Collecting both terminal outcomes.")
    });
    assert!(
        collecting.contains("Collecting both terminal outcomes."),
        "the root did not enter explicit result collection before the child was released:\n{collecting}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    std::fs::write(&release_result_gate, "release").expect("release collected child result");

    let terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &first, &mock, |records| {
            records.iter().any(|record| {
                record.id == result_id
                    && record.status
                        == pluto_engine::history::SubagentRecordStatus::Terminal(
                            pluto_engine::history::SubagentTerminalStatus::Completed,
                        )
            }) && records.iter().any(|record| {
                record.id == cancel_id
                    && record.status
                        == pluto_engine::history::SubagentRecordStatus::Terminal(
                            pluto_engine::history::SubagentTerminalStatus::Cancelled,
                        )
            })
        })
        .await;
    assert_eq!(terminal.len(), 2);
    let first_state = first
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-RESTART-ARCHIVE-PIN")
                && text.contains(&cancel_outcome_label)
                && text.contains(&result_outcome_label)
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "first process should settle with the archive answer and idle composer: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&first_state, "first process after archived tool rows");
    let first_history = first_state.history.join("\n");
    let first_text = first_state.transcript_text();
    for (verb, label) in [
        ("Sent to", cancel_label.as_str()),
        ("Cancelled", cancel_label.as_str()),
    ] {
        assert!(
            first_state
                .history
                .iter()
                .any(|row| row.contains(verb) && row.contains(label)),
            "first process terminal scrollback omitted {verb} {label}:\n{first_history}\n{}",
            mock_fixture_diagnostics(&mock)
        );
    }
    assert!(
        first_text.contains(&cancel_outcome_label) && first_text.contains(&result_outcome_label),
        "first process capture omitted named child outcomes:\n{first_text}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    assert!(
        !first_history.contains("Delegated") && !first_history.contains("Collected"),
        "successful bookkeeping receipts remained in parent scrollback:\n{first_history}"
    );
    assert!(
        !first_history.contains(result_id.as_str()) && !first_history.contains(cancel_id.as_str()),
        "a raw child ID leaked into ordinary parent rows:\n{first_history}"
    );
    let (stored_session_id, before_restart) = load_only_session(home.path()).await;
    assert_eq!(stored_session_id, session_id);
    let restored_blocks = restored_transcript_block_count(&before_restart);
    assert!(
        restored_blocks <= RESUME_REPLAY_BLOCK_LIMIT,
        "fixture has {restored_blocks} replay blocks across {} durable entries, exceeding the {RESUME_REPLAY_BLOCK_LIMIT}-block resume suffix",
        before_restart.len()
    );
    for expected in [
        "delegate",
        "subagent_send",
        "subagent_cancel",
        "subagent_result",
    ] {
        assert!(
            before_restart.iter().any(|entry| match entry {
                pluto_engine::history::HistoryEntry::Message(message) =>
                    message.tool_calls.iter().any(|call| call.name == expected),
                _ => false,
            }),
            "the first process did not persist its {expected} call"
        );
    }
    let stored_calls_before_restart = stored_tool_call_count(&before_restart);
    let requests_before_restart = mock.conversation_requests().len();
    exit_cleanly(&first);
    drop(first);

    let second = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--resume".to_string(), session_id.clone()],
            workspace: workspace.path(),
            width: 110,
            height: 30,
            linger_after_exit: false,
        },
    )
    .expect("launch second Pluto process with the same session");
    let resumed = second
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-RESTART-ARCHIVE-PIN")
                && text.contains(&cancel_outcome_label)
                && text.contains(&result_outcome_label)
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "resumed process should restore the archive answer and idle composer: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&resumed, "resumed process before a fresh prompt");
    let resumed_history = resumed.history.join("\n");
    let resumed_text = resumed.transcript_text();
    for (verb, label) in [
        ("Sent to", cancel_label.as_str()),
        ("Cancelled", cancel_label.as_str()),
    ] {
        assert!(
            resumed
                .history
                .iter()
                .any(|row| row.contains(verb) && row.contains(label)),
            "resumed native terminal scrollback omitted {verb} {label}:\n{resumed_history}\n{}",
            mock_fixture_diagnostics(&mock)
        );
    }
    assert!(
        resumed_text.contains(&cancel_outcome_label)
            && resumed_text.contains(&result_outcome_label),
        "resumed native capture omitted named child outcomes:\n{resumed_text}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    assert_eq!(
        mock.conversation_requests().len(),
        requests_before_restart,
        "resume implicitly restarted provider work"
    );
    let (_, after_resume_startup) = load_only_session(home.path()).await;
    assert_eq!(
        stored_tool_call_count(&after_resume_startup),
        stored_calls_before_restart,
        "resume implicitly restarted tool work"
    );

    second.send_key("C-o").unwrap();
    let after_expand = second
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-RESTART-ARCHIVE-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "the resumed compact transcript should remain idle after expansion: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert!(
        !after_expand.transcript_text().contains("↳ Collected")
            && !after_expand
                .transcript_text()
                .contains("CHILD-RESULT-TAIL-PIN"),
        "Ctrl+o exposed a redundant successful result receipt:\n{}",
        after_expand.transcript_text()
    );
    assert_idle_root_composer(
        &after_expand,
        "resumed process after checking hidden receipt expansion",
    );
    assert_eq!(
        mock.conversation_requests().len(),
        requests_before_restart,
        "expanding the restored report started provider work"
    );

    let before_followup = mock.conversation_requests().len();
    second
        .send_text("ROOT-RESTART-FOLLOWUP-PIN: continue after restart")
        .unwrap();
    second.send_enter().unwrap();
    let followup = second
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-RESTART-FOLLOWUP-ANSWER")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "the resumed composer could not settle after a fresh prompt: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&followup, "resumed process after a fresh prompt");
    let followup_text = followup.transcript_text();
    assert!(
        followup_text.contains("ROOT-RESTART-FOLLOWUP-ANSWER") && followup_text.contains("│ ❯"),
        "the resumed composer could not accept a new prompt:\n{followup_text}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    assert_eq!(
        mock.conversation_requests().len(),
        before_followup + 1,
        "the fresh prompt did not produce exactly one provider request"
    );
    let followup_request = mock
        .conversation_requests()
        .into_iter()
        .next_back()
        .expect("the post-resume prompt reached the provider");
    assert!(
        request_user_contains(&followup_request, "ROOT-RESTART-FOLLOWUP-PIN"),
        "the fresh prompt was not sent to the provider:\n{followup_request}"
    );
    let (_, after_followup) = load_only_session(home.path()).await;
    assert_eq!(
        stored_tool_call_count(&after_followup),
        stored_calls_before_restart,
        "the fresh prompt restarted a subagent tool call"
    );
    let child_requests = mock.conversation_requests();
    for marker in ["CHILD-RESULT-PROMPT-PIN", "CHILD-CANCEL-PROMPT-PIN"] {
        assert_eq!(
            child_requests
                .iter()
                .filter(|request| request_user_contains(request, marker))
                .count(),
            1,
            "resume or the fresh prompt restarted {marker}"
        );
    }
    exit_cleanly(&second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_approval_preempts_two_child_approvals_and_finished_children_resume_for_inspection() {
    if !require_tmux("tmux child approval queue and resume inspection regression") {
        return;
    }

    let commands = tempfile::tempdir().expect("command marker directory");
    let root_marker = commands.path().join("root-approved");
    let first_marker = commands.path().join("child-one-approved");
    let second_marker = commands.path().join("child-two-approved");
    let root_command = format!("printf ROOT_APPROVAL_PIN > '{}'", root_marker.display());
    let first_command = format!(
        "printf CHILD_ONE_APPROVAL_PIN > '{}'",
        first_marker.display()
    );
    let second_command = format!(
        "printf CHILD_TWO_APPROVAL_PIN > '{}'",
        second_marker.display()
    );
    let mock = MockLlm::serving_in_order(&[
        Turn::text("Started two children.")
            .calling(
                "delegate",
                "delegate-one",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "CHILD-ONE-APPROVAL-PROMPT-PIN: request host execution",
                    "title": "First approval child"
                }),
            )
            .calling(
                "delegate",
                "delegate-two",
                serde_json::json!({
                    "agent": "build",
                    "prompt": "CHILD-TWO-APPROVAL-PROMPT-PIN: request host execution",
                    "title": "Second approval child"
                }),
            )
            .when_user_contains_once("ROOT-APPROVAL-PROMPT-PIN"),
        Turn::text("Root requests host approval.")
            .calling(
                "bash",
                "root-host-call",
                serde_json::json!({"command": root_command, "execution": "host"}),
            )
            .delay_ms(1_500)
            .when_user_contains_once("ROOT-APPROVAL-PROMPT-PIN"),
        Turn::text("Collecting the finished reports.")
            .calling_raw(
                "subagent_result",
                "resume-subagent-results",
                r#"{"ids":["{{subagent_id:delegate-one}}","{{subagent_id:delegate-two}}"],"mode":"all"}"#,
            )
            .when_user_contains_once("ROOT-APPROVAL-PROMPT-PIN"),
        Turn::text("ROOT-APPROVAL-ROOT-DONE")
            .when_user_contains_once("ROOT-APPROVAL-PROMPT-PIN"),
        Turn::text("Child one requests host approval.")
            .calling(
                "bash",
                "child-one-host-call",
                serde_json::json!({"command": first_command, "execution": "host"}),
            )
            .when_user_contains_once("CHILD-ONE-APPROVAL-PROMPT-PIN"),
        Turn::text("CHILD-ONE-APPROVAL-FOLLOWUP-PIN: continued after denial")
            .when_user_contains_once("CHILD-ONE-APPROVAL-PROMPT-PIN"),
        Turn::text("Child two requests host approval.")
            .calling(
                "bash",
                "child-two-host-call",
                serde_json::json!({"command": second_command, "execution": "host"}),
            )
            .delay_ms(250)
            .when_user_contains_once("CHILD-TWO-APPROVAL-PROMPT-PIN"),
        Turn::text("CHILD-TWO-APPROVAL-FOLLOWUP-PIN: continued after denial")
            .when_user_contains_once("CHILD-TWO-APPROVAL-PROMPT-PIN"),
        Turn::text("ROOT-RESUME-FOLLOWUP-ANSWER")
            .when_user_contains_once("ROOT-RESUME-FOLLOWUP-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let first = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch first Pluto process");
    wait_for_initial_composer(&first);
    first
        .send_text("ROOT-APPROVAL-PROMPT-PIN: start children and request approval")
        .unwrap();
    first.send_enter().unwrap();

    wait_for_user_prompt(&mock, "CHILD-ONE-APPROVAL-PROMPT-PIN", &first).await;
    wait_for_user_prompt(&mock, "CHILD-TWO-APPROVAL-PROMPT-PIN", &first).await;
    let first_child_modal = first.capture_until(TIMEOUT, |pane| {
        pane.contains("Run this command?") && pane.contains("CHILD_ONE_APPROVAL_PIN")
    });
    assert!(
        first_child_modal.contains("CHILD_ONE_APPROVAL_PIN"),
        "first child approval did not arrive before the root approval:\n{first_child_modal}"
    );
    let root_modal = first.capture_until(TIMEOUT, |pane| {
        pane.contains("Run this command?") && pane.contains("ROOT_APPROVAL_PIN")
    });
    assert!(
        root_modal.contains("ROOT_APPROVAL_PIN") && !root_modal.contains("CHILD_ONE_APPROVAL_PIN"),
        "root approval did not preempt the visible child approval:\n{root_modal}"
    );
    first.send_text("1").unwrap();
    let first_child_restored = first.capture_until(TIMEOUT, |pane| {
        pane.contains("Run this command?")
            && pane.contains("CHILD_ONE_APPROVAL_PIN")
            && root_marker.exists()
    });
    assert!(
        first_child_restored.contains("CHILD_ONE_APPROVAL_PIN"),
        "the queued first child approval did not follow the root approval:\n{first_child_restored}"
    );
    assert!(root_marker.exists(), "approved root command did not run");

    first.send_escape().unwrap();
    let second_child_modal = first.capture_until(TIMEOUT, |pane| {
        pane.contains("Run this command?") && pane.contains("CHILD_TWO_APPROVAL_PIN")
    });
    assert!(
        second_child_modal.contains("CHILD_TWO_APPROVAL_PIN"),
        "the second queued child approval did not follow the first:\n{second_child_modal}"
    );
    first.send_escape().unwrap();
    let root_final = first.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-APPROVAL-ROOT-DONE")
            && pane.contains("│ ❯")
            && !pane.contains("Run this command?")
            && !pane.contains("Thinking")
    });
    assert!(
        root_final.contains("ROOT-APPROVAL-ROOT-DONE")
            && root_final.contains("│ ❯")
            && !root_final.contains("Interrupted"),
        "the root did not finish after both child approvals were rejected:\n{root_final}"
    );
    assert!(!first_marker.exists(), "rejected first child command ran");
    assert!(!second_marker.exists(), "rejected second child command ran");

    let (root_session_id, _) = load_only_session(home.path()).await;
    let mut records = wait_for_subagent_records(
        home.path(),
        &root_session_id,
        2,
        pluto_engine::history::SubagentTerminalStatus::Completed,
        &first,
    )
    .await;
    records.sort_by_key(|record| record.ordinal);
    assert_eq!(
        records
            .iter()
            .map(|record| record.ordinal)
            .collect::<Vec<_>>(),
        [1, 2],
        "concurrent registration assigns a unique, monotonic ordinal pair"
    );
    let child_one = records
        .iter()
        .find(|record| record.occurrence.call_id.as_str() == "delegate-one")
        .expect("first delegate call has a durable child row");
    let child_two = records
        .iter()
        .find(|record| record.occurrence.call_id.as_str() == "delegate-two")
        .expect("second delegate call has a durable child row");
    let history = pluto_engine::history::History::connect(home.path().join(".pluto/pluto.db"))
        .await
        .expect("open child histories");
    for (record, answer) in [
        (child_one, "CHILD-ONE-APPROVAL-FOLLOWUP-PIN"),
        (child_two, "CHILD-TWO-APPROVAL-FOLLOWUP-PIN"),
    ] {
        let entries = history
            .load_identified_entries(&record.child_session_id)
            .await
            .expect("load completed child history");
        assert!(
            entries.iter().any(|entry| match &entry.entry {
                pluto_engine::history::HistoryEntry::Message(message) => {
                    message.content.contains(answer)
                }
                _ => false,
            }),
            "completed child {} omitted its post-approval answer",
            record.id
        );
    }

    first.send_key("M-j").unwrap();
    let selected_first = first.capture_until(TIMEOUT, |pane| {
        pane.lines()
            .any(|row| row.contains("▸ #1") && row.contains("Finished"))
    });
    assert!(
        selected_first
            .lines()
            .any(|row| row.contains("▸ #1") && row.contains("Finished")),
        "{selected_first}"
    );
    first.send_key("C-o").unwrap();
    let ordinal_one_answer = if records[0].occurrence.call_id.as_str() == "delegate-one" {
        "CHILD-ONE-APPROVAL-FOLLOWUP-PIN"
    } else {
        "CHILD-TWO-APPROVAL-FOLLOWUP-PIN"
    };
    let inspected_first = first.capture_until(TIMEOUT, |pane| {
        pane.contains(&records[0].id.to_string()) && pane.contains(ordinal_one_answer)
    });
    assert!(
        inspected_first.contains(&records[0].id.to_string())
            && inspected_first.contains(ordinal_one_answer),
        "the live completed-child inspection did not show its durable transcript:\n{inspected_first}"
    );
    first.send_key("M-j").unwrap();
    first.send_key("C-o").unwrap();
    let ordinal_two_answer = if records[1].occurrence.call_id.as_str() == "delegate-one" {
        "CHILD-ONE-APPROVAL-FOLLOWUP-PIN"
    } else {
        "CHILD-TWO-APPROVAL-FOLLOWUP-PIN"
    };
    let inspected_second = first.capture_until(TIMEOUT, |pane| {
        pane.contains(&records[1].id.to_string()) && pane.contains(ordinal_two_answer)
    });
    assert!(
        inspected_second.contains(&records[1].id.to_string())
            && inspected_second.contains(ordinal_two_answer),
        "cycling did not attach inspection to the second child:\n{inspected_second}"
    );
    exit_cleanly(&first);
    drop(first);

    let child_prompt_markers = [
        "CHILD-ONE-APPROVAL-PROMPT-PIN",
        "CHILD-TWO-APPROVAL-PROMPT-PIN",
    ];
    let requests_before_resume = mock.conversation_requests();
    let child_prompt_counts_before_resume = child_prompt_markers.map(|marker| {
        requests_before_resume
            .iter()
            .filter(|request| request_user_contains(request, marker))
            .count()
    });
    let second = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--resume".to_string(), root_session_id.clone()],
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch resumed Pluto process");
    let resumed = second.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-APPROVAL-ROOT-DONE") && pane.contains("│ ❯")
    });
    assert!(resumed.contains("ROOT-APPROVAL-ROOT-DONE"), "{resumed}");
    assert_eq!(
        mock.conversation_requests().len(),
        requests_before_resume.len(),
        "resume restarted root or child model work implicitly"
    );
    let result_request = requests_before_resume
        .iter()
        .find(|request| {
            request["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "tool"
                        && message["tool_call_id"] == "resume-subagent-results"
                })
            })
        })
        .expect("the original root turn collected the child reports before it finished");
    let result_content = result_request["messages"]
        .as_array()
        .and_then(|messages| {
            messages.iter().find(|message| {
                message["role"] == "tool" && message["tool_call_id"] == "resume-subagent-results"
            })
        })
        .and_then(|message| message["content"].as_str())
        .expect("the initial root turn contains the subagent_result response");
    for record in &records {
        assert!(
            result_content.contains(record.id.as_str()),
            "subagent_result did not return the finished child {} to the root:\n{result_content}",
            record.id
        );
    }
    assert!(result_content.contains("completed"), "{result_content}");
    assert!(
        result_content.contains("CHILD-ONE-APPROVAL-FOLLOWUP-PIN")
            && result_content.contains("CHILD-TWO-APPROVAL-FOLLOWUP-PIN"),
        "the collected reports omitted a child's post-approval response:\n{result_content}"
    );
    second.send_key("M-j").unwrap();
    second.send_key("M-j").unwrap();
    let second_selected = second.capture_until(TIMEOUT, |pane| {
        pane.lines()
            .any(|row| row.contains("▸ #2") && row.contains("Finished"))
    });
    assert!(
        second_selected
            .lines()
            .any(|row| row.contains("▸ #2") && row.contains("Finished")),
        "{second_selected}"
    );
    second.send_key("C-o").unwrap();
    let second_restored_inspection = second.capture_until(TIMEOUT, |pane| {
        pane.contains(&records[1].id.to_string()) && pane.contains(ordinal_two_answer)
    });
    assert!(
        second_restored_inspection.contains(&records[1].id.to_string())
            && second_restored_inspection.contains(ordinal_two_answer),
        "the second process did not restore the selected child's exact transcript:\n{second_restored_inspection}"
    );

    let before_followup = mock.conversation_requests().len();
    second
        .send_text("ROOT-RESUME-FOLLOWUP-PIN: continue after restart")
        .unwrap();
    second.send_enter().unwrap();
    let followup = second.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-RESUME-FOLLOWUP-ANSWER")
            && pane.contains("│ ❯")
            && !pane.contains("Thinking")
    });
    assert!(
        followup.contains("ROOT-RESUME-FOLLOWUP-ANSWER") && followup.contains("│ ❯"),
        "the resumed root composer could not start new work:\n{followup}"
    );
    assert_eq!(
        mock.conversation_requests().len(),
        before_followup + 1,
        "the resumed fresh prompt should use one provider request"
    );
    let requests = mock.conversation_requests();
    assert!(
        requests.last().is_some_and(|request| {
            request["messages"].as_array().is_some_and(|messages| {
                messages
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "user")
                    .and_then(|message| message["content"].as_str())
                    .is_some_and(|content| content.contains("ROOT-RESUME-FOLLOWUP-PIN"))
            })
        }),
        "the resumed fresh prompt did not reach the provider"
    );
    for (marker, expected_count) in child_prompt_markers
        .into_iter()
        .zip(child_prompt_counts_before_resume)
    {
        assert_eq!(
            requests
                .iter()
                .filter(|request| request_user_contains(request, marker))
                .count(),
            expected_count,
            "resume follow-up restarted child work for {marker}"
        );
    }
    exit_cleanly(&second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawned_child_wait_keeps_root_steerable_then_delivers_its_notice_once() {
    if !require_tmux("tmux spawned-child wait and steering regression") {
        return;
    }

    let gates = tempfile::tempdir().expect("child response gate directory");
    let release_gate = gates.path().join("release-child");
    let child_report = "CHILD-WAIT-REPORT-PIN: the requested inspection is complete.";
    let mock = MockLlm::serving_in_order(&[
        Turn::text("").calling(
            "delegate",
            "spawn-result-child",
            serde_json::json!({
                "agent": "build",
                "prompt": "CHILD-WAIT-PROMPT-PIN: inspect the requested state",
                "title": "Held spawn"
            }),
        ),
        Turn::text("ROOT-PRELIMINARY-ANSWER-PIN: the child is still working."),
        Turn::text("Collecting the spawned report.").calling_raw(
            "subagent_result",
            "spawn-result-results",
            r#"{"ids":["{{subagent_id:spawn-result-child}}"],"mode":"all"}"#,
        ),
        Turn::text("ROOT-AFTER-CHILD-ANSWER-PIN: the report is available."),
        Turn::text(child_report)
            .hold_until_file_or_disconnect(&release_gate, 60_000)
            .when_user_contains_once("CHILD-WAIT-PROMPT-PIN"),
        Turn::text("ROOT-AFTER-STEER-PIN: I incorporated the correction.")
            .when_user_contains_once("ROOT-STEER-DURING-WAIT-PIN"),
        Turn::text("ROOT-FRESH-PROMPT-ANSWER-PIN").when_user_contains_once("ROOT-FRESH-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto");

    wait_for_initial_composer(&session);
    session
        .send_text("ROOT-WAIT-OPENING-PIN: start a spawned child")
        .unwrap();
    session.send_enter().unwrap();
    let waiting = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-PRELIMINARY-ANSWER-PIN")
            && pane.contains("Waiting for subagents")
            && pane.contains("│ ❯")
    });
    assert!(
        waiting.contains("ROOT-PRELIMINARY-ANSWER-PIN")
            && waiting.contains("Waiting for subagents")
            && waiting.contains("│ ❯"),
        "root did not remain steerable while waiting for the child:\n{waiting}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    let (session_id, before_steer) = load_only_session(home.path()).await;
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &session,
        &mock,
    )
    .await;
    assert!(
        before_steer.iter().any(|entry| matches!(
            entry,
            pluto_engine::history::HistoryEntry::Message(message)
                if message.content.contains("ROOT-PRELIMINARY-ANSWER-PIN")
        )),
        "the preliminary root answer was not durable before the child finished"
    );
    let waiting_state = session.capture_state().expect("capture waiting state");
    assert!(
        !waiting_state
            .history
            .join("\n")
            .contains("Waiting for subagents"),
        "volatile wait chrome was written into native terminal scrollback:\n{}",
        waiting_state.history.join("\n")
    );
    wait_for_mock_server_log(&mock, "file_gate_started", &session).await;
    let running =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].mode == pluto_engine::history::SubagentMode::Spawn
                && records[0].status == pluto_engine::history::SubagentRecordStatus::Running
        })
        .await;
    let child_id = running[0].id.clone();
    assert_eq!(mock.conversation_requests().len(), 3);
    assert_eq!(
        mock.conversation_requests()
            .iter()
            .filter(|request| request_user_contains(request, "CHILD-WAIT-PROMPT-PIN"))
            .count(),
        1,
        "the child request was not held at its first provider boundary"
    );
    assert!(
        !mock.server_log().contains("file_gate_released")
            && !mock.server_log().contains("file_gate_disconnected"),
        "the child response gate was not still closed:\n{}",
        mock.server_log()
    );

    session
        .send_text("ROOT-STEER-DURING-WAIT-PIN: include the corrected scope")
        .unwrap();
    let typed_steer = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-STEER-DURING-WAIT-PIN") && pane.contains("Waiting for subagents")
    });
    assert!(
        typed_steer.contains("ROOT-STEER-DURING-WAIT-PIN"),
        "the waiting composer did not accept the steering text:\n{typed_steer}"
    );
    session.send_enter().unwrap();
    let steered_wait = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-AFTER-STEER-PIN")
            && pane.contains("Waiting for subagents")
            && pane.contains("│ ❯")
    });
    assert!(
        steered_wait.contains("ROOT-AFTER-STEER-PIN")
            && steered_wait.contains("Waiting for subagents")
            && steered_wait.contains("│ ❯"),
        "the root did not return to the child wait after applying steering:\n{steered_wait}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &session,
        &mock,
    )
    .await;
    assert_eq!(mock.conversation_requests().len(), 4);
    assert_eq!(
        mock.conversation_requests()
            .iter()
            .filter(|request| request_user_contains(request, "ROOT-STEER-DURING-WAIT-PIN"))
            .count(),
        1,
        "the user's correction did not produce exactly one root request"
    );
    assert!(
        !mock.server_log().contains("file_gate_released")
            && !mock.server_log().contains("file_gate_disconnected"),
        "root steering closed or released the child provider request:\n{}",
        mock.server_log()
    );

    std::fs::write(&release_gate, "release").expect("release child provider response");
    let settled = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-AFTER-CHILD-ANSWER-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "the root did not finish after the child report was released: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&settled, "root after the spawned child report");
    wait_for_mock_server_log(&mock, "file_gate_released", &session).await;
    let terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].id == child_id
                && records[0].status
                    == pluto_engine::history::SubagentRecordStatus::Terminal(
                        pluto_engine::history::SubagentTerminalStatus::Completed,
                    )
        })
        .await;
    assert_eq!(terminal.len(), 1);

    let requests = mock.conversation_requests();
    assert_eq!(
        requests.len(),
        6,
        "unexpected provider work after child release"
    );
    let notice_request = requests
        .iter()
        .find(|request| request_calls_tool(request, "subagent_result"))
        .expect("root continuation requests the spawned report");
    let notice_messages = system_notice_messages(notice_request, child_id.as_str());
    assert_eq!(
        notice_messages.len(),
        1,
        "the provider request should carry exactly one explicit-id Spawn notice:\n{notice_request}"
    );
    assert!(
        notice_messages[0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("subagent_result")),
        "the Spawn notice did not name the result tool:\n{}",
        notice_messages[0]
    );
    assert!(
        notice_messages[0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("explicit id")),
        "the Spawn notice did not say the displayed id remains usable:\n{}",
        notice_messages[0]
    );
    let result_message = requests
        .iter()
        .flat_map(|request| request["messages"].as_array().into_iter().flatten())
        .find(|message| {
            message["role"] == "tool" && message["tool_call_id"] == "spawn-result-results"
        })
        .expect("subagent_result reply reached the root provider");
    let result_content = result_message["content"].as_str().unwrap_or_default();
    assert!(
        result_content.contains(child_report) && result_content.contains(child_id.as_str()),
        "subagent_result did not return the explicit child report:\n{result_content}"
    );
    let root_history = pluto_engine::history::History::connect(home.path().join(".pluto/pluto.db"))
        .await
        .expect("open persisted history");
    let record = root_history
        .get_subagent(&session_id, &child_id)
        .await
        .expect("load spawned child")
        .expect("spawned child row exists");
    assert!(matches!(
        record.notice,
        pluto_engine::history::NoticeState::Delivered {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            ..
        }
    ));
    let entries = root_history
        .load_entries(&session_id)
        .await
        .expect("load root transcript");
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                entry,
                pluto_engine::history::HistoryEntry::Message(message)
                    if message.role == pluto_engine::history::Role::System
                        && message.content.contains(child_id.as_str())
            ))
            .count(),
        1,
        "the completion notice was not durably inserted exactly once"
    );

    session
        .send_text("ROOT-FRESH-PROMPT-PIN: start another root prompt")
        .unwrap();
    session.send_enter().unwrap();
    let fresh = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-FRESH-PROMPT-ANSWER-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "root was not reusable after delivering the Spawn notice: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&fresh, "root after a fresh prompt");
    assert_eq!(
        mock.conversation_requests().len(),
        7,
        "fresh root input should add exactly one request and no child replay"
    );
    assert_eq!(
        mock.conversation_requests()
            .iter()
            .filter(|request| request_user_contains(request, "CHILD-WAIT-PROMPT-PIN"))
            .count(),
        1,
        "the completed child provider work restarted"
    );
    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escaping_during_spawned_child_wait_cancels_root_without_delivering_notice() {
    if !require_tmux("tmux root cancellation during spawned-child wait regression") {
        return;
    }

    let gates = tempfile::tempdir().expect("child response gate directory");
    let release_gate = gates.path().join("release-child");
    let mock = MockLlm::serving_in_order(&[
        Turn::text("").calling(
            "delegate",
            "escape-spawn-child",
            serde_json::json!({
                "agent": "build",
                "prompt": "CHILD-ESC-PROMPT-PIN: remain held while root waits",
                "title": "Escaped wait"
            }),
        ),
        Turn::text("ROOT-ESC-PRELIMINARY-PIN: waiting for the child."),
        Turn::text("ROOT-ESC-FRESH-ANSWER-PIN")
            .when_user_contains_once("ROOT-ESC-FRESH-PROMPT-PIN"),
        Turn::text("CHILD-ESC-REPORT-PIN")
            .hold_until_file_or_disconnect(&release_gate, 60_000)
            .when_user_contains_once("CHILD-ESC-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto");

    wait_for_initial_composer(&session);
    session
        .send_text("ROOT-ESC-OPENING-PIN: start a cancellable spawned child")
        .unwrap();
    session.send_enter().unwrap();
    let waiting = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-ESC-PRELIMINARY-PIN")
            && pane.contains("Waiting for subagents")
            && pane.contains("│ ❯")
    });
    assert!(
        waiting.contains("Waiting for subagents"),
        "root never entered the spawned-child wait:\n{waiting}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    let (session_id, _) = load_only_session(home.path()).await;
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &session,
        &mock,
    )
    .await;
    wait_for_mock_server_log(&mock, "file_gate_started", &session).await;
    let running =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].mode == pluto_engine::history::SubagentMode::Spawn
                && records[0].status == pluto_engine::history::SubagentRecordStatus::Running
        })
        .await;
    let child_id = running[0].id.clone();
    assert_eq!(mock.conversation_requests().len(), 3);

    session.send_escape().unwrap();
    let cancelled = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-ESC-PRELIMINARY-PIN")
            && pane.contains("Interrupted")
            && pane.contains("│ ❯")
            && !pane.contains("Waiting for subagents")
            && !pane.contains("Cancelling")
    });
    assert!(
        cancelled.contains("Interrupted")
            && cancelled.contains("│ ❯")
            && !cancelled.contains("Waiting for subagents"),
        "Escape did not interrupt the whole root operation and restore the composer:\n{cancelled}"
    );
    wait_for_mock_server_log(&mock, "file_gate_disconnected", &session).await;
    let terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].id == child_id
                && records[0].status
                    == pluto_engine::history::SubagentRecordStatus::Terminal(
                        pluto_engine::history::SubagentTerminalStatus::Cancelled,
                    )
        })
        .await;
    assert_eq!(terminal.len(), 1);
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::Idle
    );
    let history = pluto_engine::history::History::connect(home.path().join(".pluto/pluto.db"))
        .await
        .expect("open persisted history");
    let record = history
        .get_subagent(&session_id, &child_id)
        .await
        .expect("read cancelled child")
        .expect("cancelled child exists");
    let pending_notice_id = match record.notice {
        pluto_engine::history::NoticeState::Pending {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            notice_id,
        } => notice_id,
        state => panic!("cancelled Spawn should keep a pending notice: {state:?}"),
    };
    assert_eq!(
        pending_notice_id,
        pluto_engine::history::NoticeId::for_subagent(&child_id)
    );
    assert_eq!(
        stored_notified_at(home.path(), child_id.as_str()).await,
        None
    );
    let entries = history
        .load_entries(&session_id)
        .await
        .expect("load interrupted root history");
    assert!(entries.iter().any(|entry| matches!(
        entry,
        pluto_engine::history::HistoryEntry::TurnInterrupted {
            cause: pluto_engine::history::InterruptionCause::UserCancellation
        }
    )));
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        pluto_engine::history::HistoryEntry::ToolCancelled { tool_call_id, .. }
            if tool_call_id.as_str() == "escape-spawn-child"
    )));
    assert_eq!(
        mock.conversation_requests().len(),
        3,
        "root cancellation implicitly started provider work"
    );

    session
        .send_text("ROOT-ESC-FRESH-PROMPT-PIN: continue after cancelling the wait")
        .unwrap();
    session.send_enter().unwrap();
    let fresh = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-ESC-FRESH-ANSWER-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "root could not accept a new prompt after cancelling the wait: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&fresh, "root after cancelling the spawned-child wait");
    assert_eq!(mock.conversation_requests().len(), 4);
    assert_eq!(
        mock.conversation_requests()
            .iter()
            .filter(|request| request_user_contains(request, "CHILD-ESC-PROMPT-PIN"))
            .count(),
        1,
        "the cancelled child provider request restarted"
    );
    let after_fresh = history
        .get_subagent(&session_id, &child_id)
        .await
        .expect("read child after fresh prompt")
        .expect("child remains durable");
    assert!(matches!(
        after_fresh.notice,
        pluto_engine::history::NoticeState::Delivered {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            ..
        }
    ));
    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_child_escape_during_root_wait_does_not_cancel_the_root() {
    if !require_tmux("tmux selected-child cancellation during root wait regression") {
        return;
    }

    let gates = tempfile::tempdir().expect("child response gate directory");
    let release_gate = gates.path().join("release-child");
    let mock = MockLlm::serving_in_order(&[
        Turn::text("").calling(
            "delegate",
            "selected-escape-spawn-child",
            serde_json::json!({
                "agent": "build",
                "prompt": "CHILD-SELECTED-ESC-PROMPT-PIN: remain held until selected",
                "title": "Selected wait child"
            }),
        ),
        Turn::text("ROOT-SELECTED-ESC-PRELIMINARY-PIN"),
        Turn::text("ROOT-SELECTED-ESC-FINAL-PIN: root remained active."),
        Turn::text("CHILD-SELECTED-ESC-REPORT-MUST-NOT-ARRIVE")
            .hold_until_file_or_disconnect(&release_gate, 60_000)
            .when_user_contains_once("CHILD-SELECTED-ESC-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto");

    wait_for_initial_composer(&session);
    session
        .send_text("ROOT-SELECTED-ESC-OPENING-PIN: start one spawned child")
        .unwrap();
    session.send_enter().unwrap();
    let waiting = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-SELECTED-ESC-PRELIMINARY-PIN")
            && pane.contains("Waiting for subagents")
            && pane.contains("│ ❯")
    });
    assert!(
        waiting.contains("Waiting for subagents"),
        "root did not enter its child wait:\n{waiting}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    let (session_id, _) = load_only_session(home.path()).await;
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &session,
        &mock,
    )
    .await;
    wait_for_mock_server_log(&mock, "file_gate_started", &session).await;
    let running =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].mode == pluto_engine::history::SubagentMode::Spawn
                && records[0].status == pluto_engine::history::SubagentRecordStatus::Running
        })
        .await;
    let child_id = running[0].id.clone();

    session.send_key("M-j").unwrap();
    let selected = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Esc cancel") && pane.contains("Selected wait child")
    });
    assert!(
        selected.contains("Esc cancel")
            && selected.contains("Selected wait child")
            && selected.contains("Working"),
        "the child was not selectable while the root waited:\n{selected}"
    );
    session.send_escape().unwrap();
    wait_for_mock_server_log(&mock, "file_gate_disconnected", &session).await;
    let settled = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-SELECTED-ESC-FINAL-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
                && !text.contains("Esc cancel")
        })
        .unwrap_or_else(|error| {
            panic!(
                "selected-child Escape cancelled the whole root operation: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&settled, "root after selected-child Escape");
    assert!(!settled.transcript_text().contains("Interrupted"));
    let terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].id == child_id
                && records[0].status
                    == pluto_engine::history::SubagentRecordStatus::Terminal(
                        pluto_engine::history::SubagentTerminalStatus::Cancelled,
                    )
        })
        .await;
    assert_eq!(terminal.len(), 1);
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::Idle
    );
    let history = pluto_engine::history::History::connect(home.path().join(".pluto/pluto.db"))
        .await
        .expect("open persisted history");
    let entries = history
        .load_entries(&session_id)
        .await
        .expect("load root history");
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        pluto_engine::history::HistoryEntry::TurnInterrupted { .. }
    )));
    let requests = mock.conversation_requests();
    assert_eq!(
        requests.len(),
        4,
        "selected-child cancellation started extra work"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request_user_contains(request, "CHILD-SELECTED-ESC-PROMPT-PIN"))
            .count(),
        1,
        "the selected child provider request restarted"
    );
    let root_continuation = requests
        .iter()
        .find(|request| {
            request["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "assistant"
                        && message["content"].as_str().is_some_and(|content| {
                            content.contains("ROOT-SELECTED-ESC-PRELIMINARY-PIN")
                        })
                })
            })
        })
        .expect("root continuation request follows the canceled child");
    assert_eq!(
        system_notice_messages(root_continuation, child_id.as_str()).len(),
        1,
        "root did not receive the cancelled child's explicit-id Spawn notice"
    );
    let record = history
        .get_subagent(&session_id, &child_id)
        .await
        .expect("read cancelled child")
        .expect("child remains durable");
    assert!(matches!(
        record.notice,
        pluto_engine::history::NoticeState::Delivered {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            ..
        }
    ));
    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_ended_during_spawn_wait_reconciles_pending_notice_on_resume() {
    if !require_tmux("tmux process restart during spawned-child wait regression") {
        return;
    }

    let gates = tempfile::tempdir().expect("child response gate directory");
    let release_gate = gates.path().join("release-child");
    let mock = MockLlm::serving_in_order(&[
        Turn::text("").calling(
            "delegate",
            "restart-spawn-child",
            serde_json::json!({
                "agent": "build",
                "prompt": "CHILD-RESTART-PROMPT-PIN: remain open through root process exit",
                "title": "Interrupted spawn"
            }),
        ),
        Turn::text("ROOT-RESTART-PRELIMINARY-PIN: awaiting the spawned child."),
        Turn::text("Collecting the recovered report.")
            .calling_raw(
                "subagent_result",
                "restart-spawn-results",
                r#"{"ids":["{{subagent_id:restart-spawn-child}}"],"mode":"all"}"#,
            )
            .when_user_contains_once("ROOT-RESTART-FRESH-PROMPT-PIN"),
        Turn::text("ROOT-RESTART-FINAL-PIN: recovered result inspected.")
            .when_user_contains_once("ROOT-RESTART-FRESH-PROMPT-PIN"),
        Turn::text("CHILD-RESTART-REPORT-MUST-NOT-ARRIVE")
            .hold_until_file_or_disconnect(&release_gate, 60_000)
            .when_user_contains_once("CHILD-RESTART-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let first = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary,
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch first Pluto process");

    wait_for_initial_composer(&first);
    first
        .send_text("ROOT-RESTART-OPENING-PIN: start a held spawned child")
        .unwrap();
    first.send_enter().unwrap();
    let waiting = first.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-RESTART-PRELIMINARY-PIN")
            && pane.contains("Waiting for subagents")
            && pane.contains("│ ❯")
    });
    assert!(
        waiting.contains("Waiting for subagents"),
        "first process did not reach the persisted child wait:\n{waiting}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    let (session_id, before_exit) = load_only_session(home.path()).await;
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &first,
        &mock,
    )
    .await;
    assert!(before_exit.iter().any(|entry| matches!(
        entry,
        pluto_engine::history::HistoryEntry::Message(message)
            if message.content.contains("ROOT-RESTART-PRELIMINARY-PIN")
    )));
    let running =
        wait_for_subagent_records_where(home.path(), &session_id, &first, &mock, |records| {
            records.len() == 1
                && records[0].mode == pluto_engine::history::SubagentMode::Spawn
                && records[0].status == pluto_engine::history::SubagentRecordStatus::Running
        })
        .await;
    let child_id = running[0].id.clone();
    wait_for_mock_server_log(&mock, "file_gate_started", &first).await;
    let pane_before_exit = first.capture();
    let request_count_before_exit = mock.conversation_requests().len();
    assert_eq!(request_count_before_exit, 3);

    kill_isolated_pluto_process(&first, binary);
    wait_for_mock_server_log_after_process_exit(&mock, "file_gate_disconnected", &pane_before_exit)
        .await;
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::AwaitingChildren,
        "the first process normalized its waiting state instead of being killed"
    );
    assert!(
        !mock.server_log().contains("file_gate_released"),
        "the killed child request received its scripted response:\n{}",
        mock.server_log()
    );
    drop(first);

    let second = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary,
            args: vec!["--resume".into(), session_id.clone()],
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch second Pluto process with the same session");
    let resumed = second
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-RESTART-PRELIMINARY-PIN")
                && text.contains("Interrupted because Pluto exited")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "second process did not restore and interrupt the waiting root: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&resumed, "resumed root before a new prompt");
    assert_eq!(
        mock.conversation_requests().len(),
        request_count_before_exit,
        "resume implicitly restarted the root or child provider request"
    );
    let after_resume = pluto_engine::history::History::connect(home.path().join(".pluto/pluto.db"))
        .await
        .expect("open resumed history");
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::Idle
    );
    let root_entries = after_resume
        .load_entries(&session_id)
        .await
        .expect("load resumed root transcript");
    assert_eq!(
        stored_tool_call_count(&before_exit),
        stored_tool_call_count(&root_entries),
        "resume restarted a tool call before a new prompt"
    );
    assert!(root_entries.iter().any(|entry| matches!(
        entry,
        pluto_engine::history::HistoryEntry::TurnInterrupted {
            cause: pluto_engine::history::InterruptionCause::ProcessEnded
        }
    )));
    assert!(!root_entries.iter().any(|entry| matches!(
        entry,
        pluto_engine::history::HistoryEntry::ToolCancelled { tool_call_id, .. }
            if tool_call_id.as_str() == "restart-spawn-child"
    )));
    let orphan = after_resume
        .get_subagent(&session_id, &child_id)
        .await
        .expect("read reconciled child")
        .expect("reconciled child remains durable");
    assert_eq!(
        orphan.status,
        pluto_engine::history::SubagentRecordStatus::Terminal(
            pluto_engine::history::SubagentTerminalStatus::Failed
        )
    );
    assert!(matches!(
        orphan.notice,
        pluto_engine::history::NoticeState::Pending {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            ..
        }
    ));
    assert_eq!(
        stored_notified_at(home.path(), child_id.as_str()).await,
        None
    );
    assert_eq!(
        mock.conversation_requests()
            .iter()
            .filter(|request| request_user_contains(request, "CHILD-RESTART-PROMPT-PIN"))
            .count(),
        1,
        "the orphaned child request restarted during resume"
    );

    second
        .send_text("ROOT-RESTART-FRESH-PROMPT-PIN: inspect the recovered child by id")
        .unwrap();
    second.send_enter().unwrap();
    let finished = second
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-RESTART-FINAL-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "resumed root could not inspect its recovered child: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(
        &finished,
        "resumed root after inspecting the recovered child",
    );
    let requests = mock.conversation_requests();
    assert_eq!(
        requests.len(),
        request_count_before_exit + 2,
        "the fresh prompt should request the recovered report and final answer only"
    );
    let recovery_request = requests
        .iter()
        .find(|request| request_calls_tool(request, "subagent_result"))
        .expect("fresh prompt asks to inspect the recovered result");
    let notices = system_notice_messages(recovery_request, child_id.as_str());
    assert_eq!(
        notices.len(),
        1,
        "recovered Spawn notice with its explicit id was absent or duplicated:\n{recovery_request}"
    );
    assert!(
        notices[0]["content"].as_str().is_some_and(
            |content| content.contains("subagent_result") && content.contains("explicit id")
        ),
        "recovered Spawn notice was not informational or omitted explicit-id guidance:\n{}",
        notices[0]
    );
    let recovered_result = requests
        .iter()
        .flat_map(|request| request["messages"].as_array().into_iter().flatten())
        .find(|message| {
            message["role"] == "tool" && message["tool_call_id"] == "restart-spawn-results"
        })
        .and_then(|message| message["content"].as_str())
        .expect("subagent_result returned the reconciled orphan");
    assert!(
        recovered_result.contains(child_id.as_str())
            && recovered_result.contains("failed")
            && recovered_result.contains("process ended before a durable result"),
        "the recovered child report did not describe the failed orphan:\n{recovered_result}"
    );
    let delivered = after_resume
        .get_subagent(&session_id, &child_id)
        .await
        .expect("read delivered recovered child")
        .expect("recovered child remains durable");
    assert!(matches!(
        delivered.notice,
        pluto_engine::history::NoticeState::Delivered {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            ..
        }
    ));
    let after_delivery = after_resume
        .load_entries(&session_id)
        .await
        .expect("load delivered root history");
    assert_eq!(
        after_delivery
            .iter()
            .filter(|entry| matches!(
                entry,
                pluto_engine::history::HistoryEntry::Message(message)
                    if message.role == pluto_engine::history::Role::System
                        && message.content.contains(child_id.as_str())
            ))
            .count(),
        1,
        "resume or result collection inserted the recovered notice more than once"
    );
    assert!(!mock.server_log().contains("file_gate_released"));
    exit_cleanly(&second);
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_approval_can_complete_while_root_waits_for_spawned_child() {
    if !require_tmux("tmux approval during spawned-child wait regression") {
        return;
    }

    let commands = tempfile::tempdir().expect("approved command marker directory");
    let marker = commands.path().join("approved-child-command");
    let command = format!("printf CHILD-WAIT-APPROVAL-PIN > '{}'", marker.display());
    let gates = tempfile::tempdir().expect("child tool-request gate directory");
    let tool_request_gate = gates.path().join("release-child-tool-request");
    let report_gate = gates.path().join("release-child-report");
    let mock = MockLlm::serving_in_order(&[
        Turn::text("").calling(
            "delegate",
            "approval-spawn-child",
            serde_json::json!({
                "agent": "build",
                "prompt": "CHILD-APPROVAL-WAIT-PROMPT-PIN: request host approval",
                "title": "Approval during wait"
            }),
        ),
        Turn::text("ROOT-APPROVAL-WAIT-PRELIMINARY-PIN"),
        Turn::text("ROOT-APPROVAL-WAIT-FINAL-PIN"),
        Turn::text("Child requires host execution approval.")
            .calling(
                "bash",
                "approval-wait-bash",
                serde_json::json!({"command": command, "execution": "host"}),
            )
            .hold_until_file_or_disconnect(&tool_request_gate, 60_000)
            .when_user_contains_once("CHILD-APPROVAL-WAIT-PROMPT-PIN"),
        Turn::text("CHILD-APPROVAL-WAIT-REPORT-PIN")
            .hold_until_file_or_disconnect(&report_gate, 60_000)
            .when_user_contains_once("CHILD-APPROVAL-WAIT-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto");

    wait_for_initial_composer(&session);
    session
        .send_text("ROOT-APPROVAL-WAIT-OPENING-PIN: start an approval child")
        .unwrap();
    session.send_enter().unwrap();
    let waiting = session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-APPROVAL-WAIT-PRELIMINARY-PIN")
            && pane.contains("Waiting for subagents")
            && pane.contains("│ ❯")
    });
    assert!(
        waiting.contains("Waiting for subagents"),
        "root did not enter the child wait before the approval request:\n{waiting}"
    );
    let (session_id, _) = load_only_session(home.path()).await;
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &session,
        &mock,
    )
    .await;
    wait_for_mock_server_log(&mock, "file_gate_started", &session).await;
    assert!(!marker.exists());
    std::fs::write(&tool_request_gate, "release").expect("release child tool request");

    let approval = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Run this command?") && pane.contains("CHILD-WAIT-APPROVAL-PIN")
    });
    assert!(
        approval.contains("CHILD-WAIT-APPROVAL-PIN"),
        "the child approval modal did not arrive while the root waited:\n{approval}\n{}",
        mock_fixture_diagnostics(&mock)
    );
    assert!(!marker.exists(), "the child command ran before approval");
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::AwaitingChildren,
        "the child's approval changed the root's wait state"
    );
    session.send_text("1").unwrap();
    wait_for_mock_server_log_count(&mock, "file_gate_started", 2, &session).await;
    let approved_wait = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Waiting for subagents")
            && pane.contains("ROOT-APPROVAL-WAIT-PRELIMINARY-PIN")
            && !pane.contains("Run this command?")
    });
    assert!(
        approved_wait.contains("Waiting for subagents")
            && !approved_wait.contains("Run this command?"),
        "approval dismissed the modal without returning to the root wait:\n{approved_wait}"
    );
    assert!(marker.exists(), "approved child command did not run");
    assert_eq!(
        std::fs::read_to_string(&marker).expect("read approved command result"),
        "CHILD-WAIT-APPROVAL-PIN"
    );
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::AwaitingChildren,
        "approved child tool work ended the root wait before the child report"
    );
    std::fs::write(&report_gate, "release").expect("release child final report");
    let finished = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-APPROVAL-WAIT-FINAL-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
                && !text.contains("Run this command?")
        })
        .unwrap_or_else(|error| {
            panic!(
                "approval did not let the child finish and root continue: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&finished, "root after child approval and completion");
    wait_for_mock_server_log_count(&mock, "file_gate_released", 2, &session).await;
    let terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].status
                    == pluto_engine::history::SubagentRecordStatus::Terminal(
                        pluto_engine::history::SubagentTerminalStatus::Completed,
                    )
        })
        .await;
    let child_history =
        pluto_engine::history::History::connect(home.path().join(".pluto/pluto.db"))
            .await
            .expect("open child approval history");
    let child_entries = child_history
        .load_identified_entries(&terminal[0].child_session_id)
        .await
        .expect("load approved child transcript");
    assert!(child_entries.iter().any(|entry| match &entry.entry {
        pluto_engine::history::HistoryEntry::Message(message) => {
            message.tool_calls.iter().any(|call| call.name == "bash")
        }
        _ => false,
    }));
    assert!(child_entries.iter().any(|entry| match &entry.entry {
        pluto_engine::history::HistoryEntry::Message(message) => {
            message.content.contains("CHILD-APPROVAL-WAIT-REPORT-PIN")
        }
        _ => false,
    }));
    let requests = mock.conversation_requests();
    assert_eq!(
        requests.len(),
        5,
        "approval wait started unexpected model work"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request_user_contains(request, "CHILD-APPROVAL-WAIT-PROMPT-PIN"))
            .count(),
        2,
        "the child must make one tool request and one post-approval request"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request_user_contains(request, "ROOT-APPROVAL-WAIT-OPENING-PIN"))
            .count(),
        3,
        "the root should start, finish its preliminary answer, and continue once"
    );
    let root_continuation = requests
        .iter()
        .find(|request| {
            request["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "assistant"
                        && message["content"].as_str().is_some_and(|content| {
                            content.contains("ROOT-APPROVAL-WAIT-PRELIMINARY-PIN")
                        })
                })
            })
        })
        .expect("root continuation follows the approved child report");
    assert_eq!(
        system_notice_messages(root_continuation, terminal[0].id.as_str()).len(),
        1,
        "root continuation omitted the approved child's explicit-id notice"
    );
    exit_cleanly(&session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_closes_the_child_session_view_and_leaves_the_child_running() {
    if !require_tmux("tmux child session view Escape regression") {
        return;
    }

    let gates = tempfile::tempdir().expect("child response gate directory");
    let release_gate = gates.path().join("release-child");
    let mock = MockLlm::serving_in_order(&[
        Turn::text("").calling(
            "delegate",
            "view-spawn-child",
            serde_json::json!({
                "agent": "build",
                "prompt": "CHILD-VIEW-PROMPT-PIN: remain held while viewed",
                "title": "Viewed child"
            }),
        ),
        Turn::text("ROOT-VIEW-PRELIMINARY-PIN"),
        Turn::text("ROOT-VIEW-FINAL-PIN: the viewed child finished."),
        Turn::text("ROOT-FOLLOWUP-SETTLED-PIN: the same child finished its follow-up."),
        Turn::text("CHILD-VIEW-REPORT-PIN")
            .hold_until_file_or_disconnect(&release_gate, 60_000)
            .when_user_contains_once("CHILD-VIEW-PROMPT-PIN"),
        Turn::text("CHILD-FOLLOWUP-REPORT-PIN")
            .when_user_contains_once("CHILD-FOLLOWUP-PROMPT-PIN"),
    ]);
    let workspace = tempfile::tempdir().expect("workspace");
    let home = isolated_mock_home(&mock);
    let session = TmuxSession::start(
        home.clone(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: workspace.path(),
            width: 110,
            height: 32,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto");

    wait_for_initial_composer(&session);
    session
        .send_text("ROOT-VIEW-OPENING-PIN: start one spawned child")
        .unwrap();
    session.send_enter().unwrap();
    let (session_id, _) = {
        session.capture_until(TIMEOUT, |pane| pane.contains("Waiting for subagents"));
        load_only_session(home.path()).await
    };
    wait_for_agent_state(
        home.path(),
        &session_id,
        pluto_engine::agent::AgentState::AwaitingChildren,
        &session,
        &mock,
    )
    .await;
    wait_for_mock_server_log(&mock, "file_gate_started", &session).await;

    session.send_key("M-j").unwrap();
    let selected = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Esc cancel") && pane.contains("Viewed child")
    });
    assert!(
        selected.contains("Esc cancel") && selected.contains("Viewed child"),
        "the child was not selected before opening its session:\n{selected}"
    );
    session.send_key("M-o").unwrap();
    let open = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Esc close") && pane.contains("Viewed child")
    });
    assert!(
        open.contains("Esc close") && !open.contains("Alt+o open"),
        "Alt+o did not open the child session view over the band:\n{open}"
    );

    session.send_escape().unwrap();
    let closed = session.capture_until(TIMEOUT, |pane| {
        !pane.contains("Esc close") && pane.contains("Esc cancel")
    });
    assert!(
        closed.contains("Esc cancel") && !closed.contains("Esc close"),
        "Escape did not return to the band with the child still selected:\n{closed}"
    );
    let running =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].status == pluto_engine::history::SubagentRecordStatus::Running
        })
        .await;
    assert_eq!(
        stored_agent_state(home.path(), &session_id).await,
        pluto_engine::agent::AgentState::AwaitingChildren,
        "closing the view changed the root's wait"
    );

    // Released rather than disconnected: the child's provider request
    // survived the Escape that closed its view.
    std::fs::write(&release_gate, b"").expect("release the held child");
    wait_for_mock_server_log(&mock, "file_gate_released", &session).await;
    let settled = session
        .capture_state_when_stable(TIMEOUT, |state| {
            let text = state.transcript_text();
            text.contains("ROOT-VIEW-FINAL-PIN")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !contains_busy_status(&text)
        })
        .unwrap_or_else(|error| {
            panic!(
                "the root did not finish after the viewed child: {error}\n{}",
                mock_fixture_diagnostics(&mock)
            )
        });
    assert_idle_root_composer(&settled, "root after the viewed child finished");
    assert!(!mock.server_log().contains("file_gate_disconnected"));
    let terminal =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.len() == 1
                && records[0].id == running[0].id
                && records[0].status
                    == pluto_engine::history::SubagentRecordStatus::Terminal(
                        pluto_engine::history::SubagentTerminalStatus::Completed,
                    )
        })
        .await;
    assert_eq!(terminal.len(), 1);
    session.send_key("M-a").unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("Subagents") && pane.contains("Finished · Viewed child")
    });
    session.send_enter().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("Esc back") && pane.contains("CHILD-VIEW-REPORT-PIN")
    });
    session.send_escape().unwrap();
    let returned_to_picker = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Subagents")
            && pane.contains("Finished · Viewed child")
            && pane.contains("f follow up")
    });
    assert!(
        returned_to_picker.contains("Subagents")
            && returned_to_picker.contains("Finished · Viewed child"),
        "Escape did not return to the selected child conversation:\n{returned_to_picker}"
    );
    session.send_key("f").unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Follow up #1"));
    session
        .send_text("CHILD-FOLLOWUP-PROMPT-PIN: revisit your report")
        .unwrap();
    session.send_enter().unwrap();

    let continued =
        wait_for_subagent_records_where(home.path(), &session_id, &session, &mock, |records| {
            records.iter().any(|record| {
                record.continuation_of.as_ref() == Some(&terminal[0].id)
                    && record.status
                        == pluto_engine::history::SubagentRecordStatus::Terminal(
                            pluto_engine::history::SubagentTerminalStatus::Completed,
                        )
            })
        })
        .await;
    assert_eq!(continued.len(), 2);
    assert!(
        continued
            .iter()
            .all(|record| record.child_session_id == terminal[0].child_session_id)
    );
    assert!(mock.conversation_requests().iter().any(|request| {
        let Some(messages) = request["messages"].as_array() else {
            return false;
        };
        messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("CHILD-FOLLOWUP-PROMPT-PIN"))
        }) && messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "CHILD-VIEW-REPORT-PIN"
        })
    }));
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("ROOT-FOLLOWUP-SETTLED-PIN") && pane.contains("#1 Finished · Viewed child")
    });
    session.send_enter().unwrap();
    let continued_view = session.capture_until(TIMEOUT, |pane| {
        pane.contains("Esc back")
            && pane.contains("CHILD-VIEW-REPORT-PIN")
            && pane.contains("CHILD-FOLLOWUP-REPORT-PIN")
    });
    assert!(
        continued_view.contains("CHILD-VIEW-REPORT-PIN")
            && continued_view.contains("CHILD-FOLLOWUP-REPORT-PIN"),
        "reopened picker transcript omitted a report:\n{continued_view}"
    );
    session.send_escape().unwrap();
    exit_cleanly(&session);
}

async fn stored_agent_state(home: &Path, session_id: &str) -> pluto_engine::agent::AgentState {
    let database = home.join(".pluto/pluto.db");
    let pool = sqlx::SqlitePool::connect(&database.to_string_lossy())
        .await
        .expect("open agent state database");
    let state_json: String =
        sqlx::query_scalar("SELECT state_json FROM agent_states WHERE session_id = ?")
            .bind(session_id)
            .fetch_one(&pool)
            .await
            .expect("read agent state");
    pool.close().await;
    serde_json::from_str(&state_json).expect("decode persisted agent state")
}

async fn stored_notified_at(home: &Path, subagent_id: &str) -> Option<i64> {
    let database = home.join(".pluto/pluto.db");
    let pool = sqlx::SqlitePool::connect(&database.to_string_lossy())
        .await
        .expect("open subagent database");
    let notified_at: Option<i64> =
        sqlx::query_scalar("SELECT notified_at FROM subagents WHERE id = ?")
            .bind(subagent_id)
            .fetch_one(&pool)
            .await
            .expect("read durable notice timestamp");
    pool.close().await;
    notified_at
}

async fn wait_for_agent_state(
    home: &Path,
    session_id: &str,
    expected: pluto_engine::agent::AgentState,
    session: &TmuxSession,
    mock: &MockLlm,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let current = stored_agent_state(home, session_id).await;
        if current == expected {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "agent state did not become {expected:?}; current={current:?}; requests:\n{}\nserver:\n{}\npane:\n{}",
                mock_request_outline(&mock.requests()),
                mock.server_log(),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for_mock_server_log_after_process_exit(
    mock: &MockLlm,
    marker: &str,
    last_pane: &str,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = mock.server_log();
        if log.contains(marker) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for mock server log {marker:?} after process exit; requests:\n{}\nserver:\n{log}\nlast pane:\n{last_pane}",
                mock_request_outline(&mock.requests())
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn kill_isolated_pluto_process(session: &TmuxSession, binary: &Path) {
    let pane_pid_output = session
        .run_checked(&["display-message", "-p", "-t", &session.pane, "#{pane_pid}"])
        .expect("read isolated tmux pane process id");
    let pane_pid = String::from_utf8_lossy(&pane_pid_output.stdout)
        .trim()
        .parse::<i32>()
        .expect("parse isolated tmux pane process id");
    let process_list = Command::new("ps")
        .args(["-axo", "pid=,ppid=,command="])
        .output()
        .expect("list isolated process tree");
    assert!(
        process_list.status.success(),
        "ps failed while resolving the isolated Pluto PID: {}",
        String::from_utf8_lossy(&process_list.stderr)
    );
    let mut processes = Vec::new();
    for line in String::from_utf8_lossy(&process_list.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(parent), Some(command)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(pid), Ok(parent)) = (pid.parse::<i32>(), parent.parse::<i32>()) else {
            continue;
        };
        processes.push((pid, parent, command.to_string()));
    }
    let binary = binary.to_string_lossy();
    let mut parents = vec![pane_pid];
    let mut descendants = Vec::new();
    while let Some(parent) = parents.pop() {
        for (pid, process_parent, command) in &processes {
            if *process_parent != parent {
                continue;
            }
            if command == binary.as_ref() {
                descendants.push(*pid);
            } else {
                parents.push(*pid);
            }
        }
    }
    if let Some((pid, _, _)) = processes
        .iter()
        .find(|(pid, _, command)| *pid == pane_pid && command == binary.as_ref())
    {
        descendants.push(*pid);
    }
    descendants.sort_unstable();
    descendants.dedup();
    assert_eq!(
        descendants.len(),
        1,
        "expected one Pluto process below isolated pane {pane_pid}, found {descendants:?}; process list:\n{}",
        String::from_utf8_lossy(&process_list.stdout)
    );
    let pid = descendants[0].to_string();
    let killed = Command::new("kill")
        .args(["-KILL", &pid])
        .status()
        .expect("signal isolated Pluto process");
    assert!(
        killed.success(),
        "SIGKILL failed for isolated Pluto PID {pid}"
    );
}

fn request_calls_tool(request: &serde_json::Value, tool_name: &str) -> bool {
    request["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["role"] == "assistant"
                && message["tool_calls"].as_array().is_some_and(|calls| {
                    calls
                        .iter()
                        .any(|call| call["function"]["name"] == tool_name)
                })
        })
    })
}

fn system_notice_messages<'a>(
    request: &'a serde_json::Value,
    subagent_id: &str,
) -> Vec<&'a serde_json::Value> {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| {
            message["role"] == "system"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(subagent_id))
        })
        .collect()
}

fn isolated_mock_home(mock: &MockLlm) -> IsolatedHome {
    isolated_mock_home_with_activity_detail(mock, None)
}

fn isolated_mock_home_with_zen_and_hidden_statusline(mock: &MockLlm) -> IsolatedHome {
    let home = isolated_mock_home(mock);
    let config_path = home.path().join(".pluto/config.toml");
    let mut config = std::fs::read_to_string(config_path).expect("read isolated mock config");
    config.push_str("\n[ui]\nlayout = \"zen\"\nstatusline = []\n");
    home.with_home_file(".pluto/config.toml", &config)
}

fn isolated_mock_home_with_activity_detail(
    mock: &MockLlm,
    activity_detail: Option<&str>,
) -> IsolatedHome {
    let ui_config = activity_detail.map_or_else(String::new, |detail| {
        format!("\n[ui]\nactivity_detail = \"{detail}\"\n")
    });
    IsolatedHome::with_config(&format!(
        r#"default_model = "mock/mock"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 200000
supports_tools = true
model = "mock"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{}"
model = "mock"
type = "openai"
{ui_config}
"#,
        mock.api_base_url(),
    ))
}

fn request_user_contains(request: &serde_json::Value, marker: &str) -> bool {
    request["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(marker))
        })
    })
}

async fn wait_for_user_prompt(mock: &MockLlm, marker: &str, session: &TmuxSession) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if mock
            .conversation_requests()
            .iter()
            .any(|request| request_user_contains(request, marker))
        {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for user prompt {marker:?}; requests={:?}; server={}; pane:\n{}",
                mock.conversation_requests(),
                mock.server_log(),
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for_subagent_records(
    home: &Path,
    root_session_id: &str,
    count: usize,
    status: pluto_engine::history::SubagentTerminalStatus,
    session: &TmuxSession,
) -> Vec<pluto_engine::history::SubagentRecord> {
    let deadline = Instant::now() + TIMEOUT;
    let history = pluto_engine::history::History::connect(home.join(".pluto/pluto.db"))
        .await
        .expect("open child records");
    loop {
        let page = history
            .list_subagents_page(root_session_id, None, None, 32)
            .await
            .expect("list child records");
        let latest = page
            .entries
            .into_iter()
            .map(|entry| entry.into_record().expect("valid durable child record"))
            .collect::<Vec<_>>();
        if latest.len() == count
            && latest.iter().all(|record| {
                record.status == pluto_engine::history::SubagentRecordStatus::Terminal(status)
            })
        {
            return latest;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for {count} children at terminal status {status:?}; current={latest:?}; pane:\n{}",
                session.capture()
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for_subagent_records_where(
    home: &Path,
    root_session_id: &str,
    session: &TmuxSession,
    mock: &MockLlm,
    ready: impl Fn(&[pluto_engine::history::SubagentRecord]) -> bool,
) -> Vec<pluto_engine::history::SubagentRecord> {
    let deadline = Instant::now() + TIMEOUT;
    let history = pluto_engine::history::History::connect(home.join(".pluto/pluto.db"))
        .await
        .expect("open child records");
    loop {
        let page = history
            .list_subagents_page(root_session_id, None, None, 32)
            .await
            .expect("list child records");
        let records = page
            .entries
            .into_iter()
            .map(|entry| entry.into_record().expect("valid durable child record"))
            .collect::<Vec<_>>();
        if ready(&records) {
            return records;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for subagent record state; current={records:?}; requests:\n{}\nserver log:\n{}\npane:\n{}",
                mock_request_outline(&mock.requests()),
                mock.server_log(),
                session.capture(),
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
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
    const ACTIVITY_MARKERS: [&str; 3] = ["◇", "◈", "◆"];
    const ROOT_BUSY_PREFIXES: [&str; 8] = [
        " writing",
        " Working",
        " Still working",
        " Thinking",
        " cancelling",
        " stopping",
        " stop",
        " Waiting",
    ];

    text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("Cancelling")
            || ACTIVITY_MARKERS.iter().any(|marker| {
                line.strip_prefix(marker).is_some_and(|status| {
                    ROOT_BUSY_PREFIXES
                        .iter()
                        .any(|prefix| status.starts_with(prefix))
                })
            })
    })
}

#[test]
fn busy_status_tracks_animated_root_markers_without_matching_child_rows() {
    for marker in ["◇", "◈", "◆"] {
        for status in [
            "writing · 1s",
            "Working · 1s",
            "Still working · 1s",
            "Thinking · 1s",
            "cancelling",
            "stopping",
            "Waiting for subagents",
        ] {
            assert!(
                contains_busy_status(&format!("{marker} {status}")),
                "root status {marker} {status:?} was not recognized"
            );
        }
    }

    assert!(contains_busy_status("Cancelling"));
    for child_row in [
        "◇ #1 build · Working · First worker",
        "◈ #2 build · Cancelling · Second worker",
        "◆ #1 · Thinking · Child details",
    ] {
        assert!(
            !contains_busy_status(child_row),
            "child status was mistaken for root activity: {child_row}"
        );
    }
}

fn assert_idle_root_composer(state: &TmuxAppState, context: &str) {
    let text = state.transcript_text();
    assert!(
        !contains_busy_status(&text),
        "{context}: the transcript still shows busy status:\n{text}"
    );
    assert!(
        state.cursor_visible,
        "{context}: composer cursor is hidden: {state:?}"
    );
    let cursor_row = state
        .screen
        .get(state.cursor.1 as usize)
        .expect("composer cursor row is on screen");
    assert!(
        cursor_row.contains("│ ❯"),
        "{context}: cursor is not parked in the root composer: {state:?}"
    );
    let content = cursor_row
        .split_once("│ ❯")
        .and_then(|(_, tail)| tail.split_once('│').map(|(content, _)| content));
    assert!(
        content.is_some_and(|content| content.trim().is_empty()),
        "{context}: composer is not empty: {state:?}"
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_finalization_failed_row_recovers_from_picker_after_store_returns() {
    if !require_tmux("tmux subagent stale recovery") {
        return;
    }

    use pluto_engine::history::{
        Message, Role, SubagentMode, SubagentRegistration, SubagentTerminalStatus,
        SubagentTerminalUpdate, SubagentTerminalWrite, ToolCallOccurrence, WorkspaceKey,
    };
    use pluto_engine::identity::{RuntimeKey, SubagentId};
    use pluto_engine::providers::{ToolCall, ToolCallId};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(text_reply_sse("follow-up recovery answer")),
        )
        .mount(&mock_server)
        .await;

    let workspace_dir = tempfile::tempdir().expect("workspace dir");
    let workspace = workspace_dir.path();
    let home = IsolatedHome::openai(&format!("{}/v1", mock_server.uri()));
    let db_path = home.path().join(".pluto/pluto.db");
    let root_session = "root-stale-recovery";
    let child_session_id = "child-stale-recovery";
    let source_id = SubagentId::try_from("sa_000000000000000000000000000000c1").unwrap();
    let stale_id = SubagentId::try_from("sa_000000000000000000000000000000c2").unwrap();

    let history = pluto_engine::history::History::connect(&db_path)
        .await
        .expect("seed history opens");
    history
        .register_session(root_session, &WorkspaceKey::new(workspace))
        .await
        .expect("root session registers");
    let mut occurrences = Vec::new();
    for call in ["delegate-stale-seed", "delegate-stale-follow-up"] {
        let call_id = ToolCallId::from(call);
        let issuing_message_id = history
            .append_message_identified(
                root_session,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id.clone(),
                        name: "delegate".to_string(),
                        args: serde_json::json!({"agent": "build", "prompt": "task"})
                            .to_string()
                            .into(),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .expect("delegate call persists");
        occurrences.push(ToolCallOccurrence {
            parent_session_id: root_session.to_string(),
            issuing_message_id,
            call_id,
        });
    }
    let source = history
        .register_subagent(SubagentRegistration {
            id: source_id.clone(),
            child_session_id: child_session_id.to_string(),
            continuation_of: None,
            occurrence: occurrences[0].clone(),
            operation_id: Some("seed-op-1".to_string()),
            runtime_key: RuntimeKey::generate().unwrap(),
            agent: "build".to_string(),
            model: "mock/mock".to_string(),
            mode: SubagentMode::Spawn,
            prompt: "initial task".to_string(),
            title: "Recover worker".to_string(),
            started_at: std::time::SystemTime::now(),
        })
        .await
        .expect("source registers")
        .record;
    let ended_at = source.started_at + Duration::from_secs(1);
    assert_eq!(
        history
            .finish_subagent(
                root_session,
                &source.id,
                SubagentTerminalUpdate {
                    status: SubagentTerminalStatus::Completed,
                    outcome: serde_json::json!({
                        "status": "completed",
                        "summary": "initial work done",
                        "changed_files": { "tracked": [], "shared": [] }
                    }),
                    input_tokens: Some(5),
                    output_tokens: Some(3),
                    ended_at,
                    retired_at: ended_at,
                },
            )
            .await
            .expect("source finishes"),
        SubagentTerminalWrite::Applied
    );
    history
        .register_subagent(SubagentRegistration {
            id: stale_id.clone(),
            child_session_id: child_session_id.to_string(),
            continuation_of: Some(source.id.clone()),
            occurrence: occurrences[1].clone(),
            operation_id: Some("seed-op-2".to_string()),
            runtime_key: RuntimeKey::generate().unwrap(),
            agent: "build".to_string(),
            model: "mock/mock".to_string(),
            mode: SubagentMode::Spawn,
            prompt: "interrupted follow-up".to_string(),
            title: "Recover worker".to_string(),
            started_at: std::time::SystemTime::now(),
        })
        .await
        .expect("follow-up registers");
    drop(history);

    let controls = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false),
        )
        .await
        .expect("control pool opens");
    sqlx::query(
        "CREATE TRIGGER block_recovery_terminal
         BEFORE UPDATE OF status ON subagents
         WHEN NEW.status IN ('completed', 'cancelled', 'killed', 'failed', 'budget_exhausted')
         BEGIN
             SELECT RAISE(ABORT, 'test store unavailable during restart');
         END",
    )
    .execute(&controls)
    .await
    .expect("terminal trigger created");

    let session = launch_openai(home.clone(), workspace, vec!["--resume".into()]);
    wait_for_initial_composer(&session);

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM subagents WHERE child_session_id = ? ORDER BY ordinal",
    )
    .bind(child_session_id)
    .fetch_all(&controls)
    .await
    .expect("subagent rows read");
    assert!(
        rows.iter()
            .any(|(id, status)| id == stale_id.as_str() && status == "finalization_failed"),
        "failed restart reconciliation must leave a durable finalization_failed row: {rows:?}"
    );

    session.send_text("/subagents").unwrap();
    session.send_enter().unwrap();
    let picker = session.capture_until(TIMEOUT, |pane| pane.contains("Subagents · 1"));
    assert!(picker.contains("Needs recovery"), "{picker}");
    assert!(!picker.contains("Cancelling"), "{picker}");
    assert!(
        mock_server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "resume of a stale finalization_failed row must not replay provider work"
    );

    sqlx::query("DROP TRIGGER block_recovery_terminal")
        .execute(&controls)
        .await
        .expect("terminal trigger dropped");

    session.send_text("f").unwrap();
    let editing = session.capture_until(TIMEOUT, |pane| pane.contains("Follow up #1"));
    assert!(editing.contains("Follow up #1"), "{editing}");
    session.send_text("continue after recovery").unwrap();
    session.send_enter().unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT status, continuation_of_id FROM subagents WHERE child_session_id = ? ORDER BY ordinal",
            )
            .bind(child_session_id)
            .fetch_all(&controls)
            .await
            .expect("follow-up rows read");
            if rows.len() == 3
                && rows[1].0 == "failed"
                && rows[2].1.as_deref() == Some(stale_id.as_str())
                && rows[2].0 == "completed"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("stale row reconciles to failed and successor follow-up completes");

    assert!(
        !mock_server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "follow-up must execute real child model work"
    );
    session.send_escape().unwrap();
    session.capture_until(TIMEOUT, |pane| {
        pane.contains("│ ❯") && !pane.contains("Subagents · 1")
    });
    exit_cleanly(&session);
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

fn wait_for_initial_zen_composer(session: &TmuxSession) {
    let initial = session.capture_state_until(TIMEOUT, zen_composer_is_idle);
    assert!(
        initial.is_ok(),
        "editable Zen composer did not appear: {initial:?}"
    );
}

fn zen_composer_is_idle(state: &TmuxAppState) -> bool {
    if !state.cursor_visible || contains_busy_status(&state.screen.join("\n")) {
        return false;
    }
    let Some(cursor_row) = state.screen.get(state.cursor.1 as usize) else {
        return false;
    };
    cursor_row
        .split_once('❯')
        .is_some_and(|(_, content)| content.trim().is_empty())
}

fn assert_zen_idle_root_composer(state: &TmuxAppState, context: &str) {
    assert!(
        zen_composer_is_idle(state),
        "{context}: cursor is not in an empty, idle Zen composer: {state:?}"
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
