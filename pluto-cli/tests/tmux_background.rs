//! tmux end-to-end coverage for background shell commands in the interactive TUI:
//! a `bash(run_in_background=true)` row shows its `background` scope, the job
//! outlives the model turn, its completion `Progress` notice renders while the
//! TUI is Idle without corrupting state, and the persisted `Role::System`
//! notice reaches the next model request for a follow-up prompt.

#![cfg(unix)]

pub mod support;

#[path = "support/mock_llm.rs"]
mod mock_llm;

use std::path::Path;
use std::time::{Duration, Instant};

use mock_llm::{MockLlm, Turn};
use serde_json::Value;
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);

fn compact_ws(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn is_idle_composer(pane: &str) -> bool {
    pane.contains("│ ❯") && !pane.contains("Thinking") && !pane.contains("Cancelling")
}

fn request_has_user_text(request: &Value, needle: &str) -> bool {
    request["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|m| {
            m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains(needle))
        })
    })
}

#[test]
fn tmux_background_job_survives_turn_and_shows_progress() {
    if !require_tmux("background shell commands in the TUI") {
        return;
    }

    let mock = MockLlm::serving_in_order(&[
        Turn::text("Spawning a background job.").calling(
            "bash",
            "call-tmux-bg-bash",
            serde_json::json!({
                "command": "sleep 0.6; printf tmux-bg-out",
                "run_in_background": true,
                "execution": "host",
            }),
        ),
        // Finishes the model turn quickly, while the 0.6s job is still running,
        // so the completion Progress arrives after the turn ended (or at worst
        // near its boundary, which must also leave the session healthy).
        Turn::text("BG_TURN_ONE_DONE: started the background job."),
        Turn::text("FOLLOWUP_OK"),
    ]);

    let home = IsolatedHome::with_config(&format!(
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
"#,
        mock.api_base_url()
    ));

    let workspace = tempfile::tempdir().expect("workspace");
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--yolo".to_string()],
            workspace: workspace.path(),
            width: 170,
            height: 40,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    let initial = session.capture_until(TIMEOUT, |p| p.contains("│ ❯"));
    assert!(
        initial.contains("│ ❯"),
        "composer never appeared:\n{initial}"
    );

    session
        .send_text("start the background job now")
        .expect("send prompt");
    session.send_enter().expect("send enter");

    let pane = session.capture_until(TIMEOUT, |p| {
        p.contains("BG_TURN_ONE_DONE") && is_idle_composer(p)
    });
    assert!(
        pane.contains("BG_TURN_ONE_DONE") && is_idle_composer(&pane),
        "first turn did not finish back at an idle composer:\n{pane}"
    );
    assert!(
        pane.contains("· background"),
        "bash tool row did not show the background indicator:\n{pane}"
    );

    // Extract the runtime task_id from the tool result sent back to the model.
    let requests = mock.conversation_requests();
    let second_request = requests
        .iter()
        .find(|request| {
            request["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|m| m["role"] == "tool"))
        })
        .unwrap_or_else(|| panic!("no tool result reached the mock model:\n{requests:#?}"));
    let task_id = second_request["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .filter_map(|content| serde_json::from_str::<Value>(content).ok())
        .filter_map(|value| {
            value
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .find(|id| id.starts_with("bg_"))
        .unwrap_or_else(|| panic!("no bg_ task_id in tool results: {second_request:#?}"));

    // The completion Progress notice must render without spinning the turn busy.
    let progress_needle = compact_ws(&format!("Background command {task_id} exit code 0"));
    let pane = session.capture_until(TIMEOUT, |p| {
        compact_ws(p).contains(&progress_needle) && is_idle_composer(p)
    });
    assert!(
        compact_ws(&pane).contains(&progress_needle) && is_idle_composer(&pane),
        "background completion Progress notice did not render at idle:\n{pane}"
    );

    // Give a couple of poll cycles: Progress must not duplicate or kick the UI
    // back into a busy loop once the turn is already over.
    std::thread::sleep(Duration::from_millis(350));
    let settled = session.capture();
    assert_eq!(
        compact_ws(&settled).matches(&progress_needle).count(),
        1,
        "background Progress notice rendered more than once:\n{settled}"
    );
    assert!(
        is_idle_composer(&settled),
        "TUI was still busy after background Progress notice:\n{settled}"
    );

    // Follow-up prompt from the unlocked composer.
    session
        .send_text("FOLLOWUP_PROMPT_PIN continue")
        .expect("send follow-up");
    session.send_enter().expect("send follow-up enter");
    let pane = session.capture_until(TIMEOUT, |p| {
        p.contains("FOLLOWUP_OK") && is_idle_composer(p)
    });
    assert!(
        pane.contains("FOLLOWUP_OK") && is_idle_composer(&pane),
        "follow-up prompt did not complete cleanly:\n{pane}"
    );

    // The follow-up model request must carry the persisted Role::System
    // background notice naming the task_id (and no raw command text).
    let deadline = Instant::now() + TIMEOUT;
    let followup_request = loop {
        if let Some(request) = mock
            .conversation_requests()
            .into_iter()
            .find(|r| request_has_user_text(r, "FOLLOWUP_PROMPT_PIN"))
        {
            break request;
        }
        assert!(
            Instant::now() < deadline,
            "follow-up model request never arrived; server log:\n{}",
            mock.server_log()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let system_notice = followup_request["messages"]
        .as_array()
        .expect("follow-up messages array")
        .iter()
        .find(|m| {
            m["role"] == "system"
                && m["content"].as_str().is_some_and(|c| c.contains(&task_id))
        })
        .unwrap_or_else(|| {
            panic!(
                "follow-up request lacked a Role::System notice for {task_id}:\n{followup_request:#}"
            )
        });
    let notice_text = system_notice["content"].as_str().expect("notice text");
    assert!(
        notice_text.contains("Background command") && notice_text.contains("exit code 0"),
        "unexpected background system notice: {notice_text}"
    );
    assert!(
        !notice_text.contains("printf tmux-bg-out"),
        "system notice leaked raw command text: {notice_text}"
    );

    // Clean quit through the normal confirmation flow.
    session.send_ctrl_c().expect("first ctrl-c");
    let confirming = session.capture_until(TIMEOUT, |p| p.contains("Press Ctrl+C again to exit"));
    assert!(
        confirming.contains("Press Ctrl+C again to exit"),
        "quit confirmation prompt never appeared:\n{confirming}"
    );
    session.send_ctrl_c().expect("second ctrl-c");
    assert_eq!(session.wait_for_exit(TIMEOUT).expect("Pluto exit code"), 0);
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes process existence without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn read_pid_file(path: &std::path::Path) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| raw.trim().parse::<i32>().ok())
}

fn max_tick_in(pane: &str) -> u64 {
    let compact = compact_ws(pane);
    let mut best = 0u64;
    for chunk in compact.split("tick-").skip(1) {
        let digits: String = chunk.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>() {
            best = best.max(n);
        }
    }
    best
}

#[test]
fn tmux_background_detail_live_output_and_stop() {
    if !require_tmux("background job detail view and keyboard routing") {
        return;
    }

    let mock = MockLlm::serving_in_order(&[
        Turn::text("Spawning a long background job.").calling(
            "bash",
            "call-tmux-bg-long",
            serde_json::json!({
                "command": "i=0; echo $$ > bg-view.pid; while [ ! -f never-stop-flag ]; do i=$((i+1)); echo tick-$i; sleep 0.1; done",
                "run_in_background": true,
                "execution": "host",
            }),
        ),
        Turn::text("TMUX_BG_VIEW_READY"),
        Turn::text("TMUX_AFTER_CLOSE_OK"),
    ]);

    let home = IsolatedHome::with_config(&format!(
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
"#,
        mock.api_base_url()
    ));

    let workspace = tempfile::tempdir().expect("workspace");
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--yolo".to_string()],
            workspace: workspace.path(),
            width: 170,
            height: 44,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    session.capture_until(TIMEOUT, |p| p.contains("│ ❯"));
    session
        .send_text("start a long background job")
        .expect("prompt text");
    session.send_enter().expect("prompt enter");

    let pane = session.capture_until(TIMEOUT, |p| {
        p.contains("TMUX_BG_VIEW_READY") && is_idle_composer(p) && p.contains("/bg to view")
    });
    assert!(
        p_contains_bar(&pane),
        "docked background indicator did not appear above composer:\n{pane}"
    );

    let pid_path = workspace.path().join("bg-view.pid");
    let pid_deadline = Instant::now() + TIMEOUT;
    let pid = loop {
        if let Some(pid) = read_pid_file(&pid_path) {
            break pid;
        }
        assert!(Instant::now() < pid_deadline, "job PID file never appeared");
        std::thread::sleep(Duration::from_millis(40));
    };
    assert!(
        pid_alive(pid),
        "background shell process {pid} should be alive"
    );

    let requests_before_open = mock.conversation_requests().len();
    assert_eq!(
        requests_before_open, 2,
        "expected two model requests after turn 1: {requests_before_open}"
    );

    session.send_text("/bg").expect("type /bg");
    session.send_enter().expect("submit /bg");
    let list_pane = session.capture_until(TIMEOUT, |p| {
        p.contains("Background jobs") && p.contains("enter to open")
    });
    assert!(
        list_pane.contains("Background jobs"),
        "background job list overlay did not open:\n{list_pane}"
    );

    session.send_enter().expect("open detail");
    let detail_pane = session.capture_until(TIMEOUT, |p| {
        p.contains("Status:") && p.contains("Command:") && max_tick_in(p) >= 1
    });
    assert!(detail_pane.contains("Status:"), "{detail_pane}");
    assert!(detail_pane.contains("Command:"), "{detail_pane}");
    assert!(detail_pane.contains("Output"), "{detail_pane}");
    let initial_tick = max_tick_in(&detail_pane);

    // Live tail advances while the detail view stays open, polled on condition.
    let live_deadline = Instant::now() + TIMEOUT;
    let advanced_tick = loop {
        let snap = session.capture();
        let tick = max_tick_in(&snap);
        if tick > initial_tick {
            break tick;
        }
        assert!(
            Instant::now() < live_deadline,
            "live output tail did not advance beyond tick-{initial_tick}:\n{snap}"
        );
        std::thread::sleep(Duration::from_millis(40));
    };
    assert!(advanced_tick > initial_tick);

    // Stop via x: view stays open to report status, external process dies.
    session.send_text("x").expect("press x to stop");
    let killed_pane = session.capture_until(TIMEOUT, |p| {
        p.lines()
            .any(|line| line.contains("Status:") && line.contains("killed"))
            && !pid_alive(pid)
    });
    assert!(
        !pid_alive(pid),
        "process {pid} still alive after x stop:\n{killed_pane}"
    );

    // Esc closes the view back to transcript + idle composer without cancelling anything.
    session.send_escape().expect("press esc to close detail");
    let closed_pane = session.capture_until(TIMEOUT, |p| {
        p.contains("TMUX_BG_VIEW_READY") && is_idle_composer(p) && !p.contains("← to go back")
    });
    assert!(is_idle_composer(&closed_pane), "{closed_pane}");
    assert!(!closed_pane.contains("Press Ctrl+C again"), "{closed_pane}");

    session
        .send_text("continue after close")
        .expect("follow-up text");
    session.send_enter().expect("follow-up enter");
    let after_pane = session.capture_until(TIMEOUT, |p| {
        p.contains("TMUX_AFTER_CLOSE_OK") && is_idle_composer(p)
    });
    assert!(after_pane.contains("TMUX_AFTER_CLOSE_OK"), "{after_pane}");
    assert!(
        mock.conversation_requests()
            .iter()
            .any(|r| request_has_user_text(r, "continue after close")),
        "follow-up prompt never reached model"
    );

    session.send_ctrl_c().expect("first ctrl-c");
    let confirming = session.capture_until(TIMEOUT, |p| p.contains("Press Ctrl+C again to exit"));
    assert!(
        confirming.contains("Press Ctrl+C again to exit"),
        "{confirming}"
    );
    session.send_ctrl_c().expect("second ctrl-c");
    assert_eq!(session.wait_for_exit(TIMEOUT).expect("Pluto exit code"), 0);
}

fn p_contains_bar(pane: &str) -> bool {
    pane.contains("/bg to view")
        && (pane.contains("1 background job active") || pane.contains("background job"))
}
