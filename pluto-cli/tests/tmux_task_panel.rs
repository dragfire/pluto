//! The live task panel's terminal-boundary behavior.
//!
//! Two things about the panel are unobservable below the driver, and both are
//! the whole point of the design:
//!
//! - The panel is volatile chrome in `Region::StateBand`. It is painted and
//!   repainted in place and never enters scrollback while the list is live.
//! - When the session ends with an unfinished list, `cement_task_list_on_exit`
//!   writes one snapshot. Whether that snapshot actually reaches the terminal's
//!   scrollback — rather than being painted into chrome the exit then clears —
//!   can only be answered by looking at the pane after the process is gone.
//!
//! A unit test asserting `cement_task_list_on_exit` cemented an item proves the
//! first half and none of the second.

#![cfg(unix)]

pub mod support;

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use support::{IsolatedHome, LaunchSpec, TmuxAppState, TmuxSession, require_tmux};
use unicode_width::UnicodeWidthStr;

const TIMEOUT: Duration = Duration::from_secs(20);

/// The in-progress row: the one the panel must keep visible, and the one the
/// cemented snapshot must carry out to scrollback.
const CURRENT_ITEM: &str = "render the panel";

fn start(workspace: &Path) -> TmuxSession {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/task-panel.jsonl");
    TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            // The pane has to outlive the process: the assertion is about what
            // the exit left behind, not about what was on screen before it.
            linger_after_exit: true,
        },
    )
    .expect("launch Pluto in tmux")
}

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn start_fixture(workspace: &Path, fixture: &Path) -> TmuxSession {
    TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--mock-fixture".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: true,
        },
    )
    .expect("launch Pluto with an interactive mock fixture")
}

fn plan(items: &[String]) -> String {
    json!({
        "items": items
            .iter()
            .map(|content| json!({"content": content, "status": "pending"}))
            .collect::<Vec<_>>(),
        "done": 0,
        "total": items.len(),
    })
    .to_string()
}

fn fixture_action(lines: &mut Vec<String>, at_ms: &mut u64, mut action: Value) {
    action
        .as_object_mut()
        .expect("fixture action is an object")
        .insert("at_ms".into(), json!(*at_ms));
    *at_ms += 1;
    lines.push(action.to_string());
}

fn fixture_prompt(lines: &mut Vec<String>, at_ms: &mut u64, text: &str) {
    fixture_action(lines, at_ms, json!({"kind": "prompt", "text": text}));
}

fn fixture_plan_update(lines: &mut Vec<String>, at_ms: &mut u64, id: &str, items: &[String]) {
    fixture_action(
        lines,
        at_ms,
        json!({"kind": "tool_started", "id": id, "name": "update_plan", "args": "{}"}),
    );
    fixture_action(
        lines,
        at_ms,
        json!({
            "kind": "tool_result",
            "id": id,
            "name": "update_plan",
            "output": plan(items),
        }),
    );
    fixture_action(lines, at_ms, json!({"kind": "turn_complete"}));
}

fn lifecycle_fixture(directory: &Path, ledger_rows: &[String]) -> std::path::PathBuf {
    let initial = [
        "initial task one".to_string(),
        "initial task two".to_string(),
        "initial task three".to_string(),
    ];
    let expanded = (1..=8)
        .map(|index| format!("expanded task {index}"))
        .collect::<Vec<_>>();
    let shortened = [
        "shortened task one".to_string(),
        "shortened task two".to_string(),
        "shortened task three".to_string(),
    ];

    let mut lines = Vec::new();
    let mut at_ms = 0;
    fixture_prompt(&mut lines, &mut at_ms, "seed transcript");
    fixture_action(
        &mut lines,
        &mut at_ms,
        json!({
            "kind": "text_chunk",
            "text": format!("Existing work ledger:\n\n```text\n{}\n```", ledger_rows.join("\n")),
        }),
    );
    fixture_plan_update(&mut lines, &mut at_ms, "plan-initial", &initial);

    fixture_prompt(&mut lines, &mut at_ms, "expand plan");
    fixture_plan_update(&mut lines, &mut at_ms, "plan-expanded", &expanded);

    fixture_prompt(&mut lines, &mut at_ms, "shrink plan");
    fixture_plan_update(&mut lines, &mut at_ms, "plan-shortened", &shortened);

    fixture_prompt(&mut lines, &mut at_ms, "clear plan");
    fixture_action(
        &mut lines,
        &mut at_ms,
        json!({
            "kind": "tool_started",
            "id": "plan-clear",
            "name": "update_plan",
            "args": "{}",
        }),
    );
    fixture_action(
        &mut lines,
        &mut at_ms,
        json!({
            "kind": "tool_result",
            "id": "plan-clear",
            "name": "update_plan",
            "output": plan(&[]),
        }),
    );
    fixture_action(&mut lines, &mut at_ms, json!({"kind": "turn_complete"}));

    let path = directory.join("task-panel-lifecycle.jsonl");
    std::fs::write(&path, lines.join("\n")).expect("write lifecycle fixture");
    path
}

fn state_text(state: &TmuxAppState) -> String {
    state.transcript_text()
}

fn screen_text(state: &TmuxAppState) -> String {
    state.screen.join("\n")
}

fn history_text(state: &TmuxAppState) -> String {
    state.history.join("\n")
}

fn occurrences(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

fn assert_ordered_once(state: &TmuxAppState, expected: &[&str]) {
    let text = state_text(state);
    let mut offset = 0;
    for needle in expected {
        let found = text[offset..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing or out-of-order {needle:?} in:\n{text}"));
        offset += found + needle.len();
    }
    for needle in expected {
        let expected_count = expected
            .iter()
            .filter(|candidate| *candidate == needle)
            .count();
        assert_eq!(
            occurrences(&text, needle),
            expected_count,
            "unexpected multiplicity for {needle:?}:\n{text}"
        );
    }
}

fn idle_composer(state: &TmuxAppState) -> bool {
    let text = screen_text(state);
    !text.contains("Working")
        && !text.contains("Thinking")
        && !text.contains("writing")
        && state.screen.iter().any(|row| {
            let row = row.trim_end();
            let Some(content) = row.strip_prefix("│ ❯") else {
                return false;
            };
            row.ends_with('│') && content.trim_end_matches('│').trim().is_empty()
        })
}

fn settled_plan_state(session: &TmuxSession, expected_task: &str) -> TmuxAppState {
    session
        .capture_state_when_stable(TIMEOUT, |state| {
            idle_composer(state) && screen_text(state).contains(expected_task)
        })
        .unwrap_or_else(|error| panic!("task panel did not settle: {error}"))
}

fn submit_prompt(session: &TmuxSession, prompt: &str) {
    session.send_text(prompt).expect("type prompt");
    session.send_enter().expect("submit prompt");
}

fn assert_live_panel_is_volatile(state: &TmuxAppState, labels: &[String]) {
    let screen = screen_text(state);
    let history = history_text(state);
    assert!(
        screen.contains("PLAN ·"),
        "missing task-panel heading:\n{screen}"
    );
    assert!(
        !history.contains("PLAN ·"),
        "volatile task-panel heading reached native history:\n{history}"
    );
    let composer_y = state
        .screen
        .iter()
        .position(|row| row.trim_end().starts_with("│ ❯") && row.trim_end().ends_with('│'))
        .expect("composer row") as u16;
    let panel_y = state
        .screen
        .iter()
        .position(|row| row.contains("PLAN ·"))
        .expect("task-panel heading") as u16;
    assert!(
        panel_y < composer_y,
        "task panel is not placed above the composer: {state:?}"
    );
    let separator_y = state
        .screen
        .iter()
        .rposition(|row| {
            let row = row.trim();
            !row.is_empty() && row.chars().all(|character| character == '─')
        })
        .expect("task-panel bottom separator") as u16;
    assert_eq!(
        composer_y,
        separator_y + 2,
        "composer moved relative to the task panel: {state:?}"
    );
    for label in labels {
        assert!(
            screen.contains(label),
            "missing live task {label:?}:\n{screen}"
        );
        let task_y = state
            .screen
            .iter()
            .position(|row| row.contains(label))
            .expect("task row") as u16;
        assert!(
            task_y < composer_y,
            "task row {label:?} is not placed above the composer: {state:?}"
        );
        assert_eq!(
            occurrences(&history, label),
            0,
            "live task {label:?} reached native history:\n{history}"
        );
    }
}

fn assert_session_and_history_budget(state: &TmuxAppState, ledger_rows: &[String]) {
    let text = state_text(state);
    assert_eq!(
        occurrences(&text, "Tip:"),
        1,
        "session header was lost or duplicated:\n{text}"
    );
    assert!(
        state.history_limit > ledger_rows.len() + state.geometry.1 as usize,
        "tmux history limit is too small for this fixture: {state:?}"
    );
}

fn assert_session_and_caret(state: &TmuxAppState, ledger_rows: &[String]) {
    assert_session_and_history_budget(state, ledger_rows);
    assert!(
        idle_composer(state),
        "composer is not empty and settled: {state:?}"
    );
    assert!(
        state.cursor_visible,
        "composer caret is not visible: {state:?}"
    );

    let composer_y = state
        .screen
        .iter()
        .position(|row| row.trim_end().starts_with("│ ❯") && row.trim_end().ends_with('│'))
        .expect("empty composer row") as u16;
    assert_eq!(
        state.cursor.1, composer_y,
        "caret is not on the composer row: {state:?}"
    );
    assert_eq!(
        state.cursor.0, 4,
        "empty composer caret is not after the prompt marker: {state:?}"
    );
    let status_y = state
        .screen
        .iter()
        .position(|row| row.contains(" · transcript · "))
        .expect("session status row") as u16;
    assert_eq!(
        status_y,
        state.cursor.1 + 2,
        "status row is not immediately below the composer box: {state:?}"
    );
}

// Updating the live plan grows and shrinks state-band chrome while transcript
// rows are already in native history. Growth can bank displaced cement; the
// panel itself stays volatile, and collapsing or clearing must not duplicate
// the transcript. Clearing is semantic: it cements the last plan revision.
// InlineViewport follows the currently placed live top; after growth banks
// cement, a shorter panel moves the composer upward instead of unbanking it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_panel_growth_replacement_and_clear_preserve_terminal_content() {
    if !require_tmux("tmux task panel lifecycle regression") {
        return;
    }

    let mut ledger_rows = (0..32)
        .map(|index| format!("ledger row {index:02}"))
        .collect::<Vec<_>>();
    ledger_rows[8] = "repeated ledger row".to_string();
    ledger_rows[24] = "repeated ledger row".to_string();
    let fixture_root = tempfile::tempdir().expect("create fixture directory");
    let fixture = lifecycle_fixture(fixture_root.path(), &ledger_rows);
    let session = start_fixture(workspace(), &fixture);

    let ready = session
        .capture_state_when_stable(TIMEOUT, idle_composer)
        .unwrap_or_else(|error| panic!("composer never became ready: {error}"));
    assert_eq!(ready.geometry, (100, 30));

    submit_prompt(&session, "seed transcript");
    let initial_labels = [
        "initial task one".to_string(),
        "initial task two".to_string(),
        "initial task three".to_string(),
    ];
    let baseline = settled_plan_state(&session, &initial_labels[0]);
    assert!(
        baseline.history_size > 0,
        "fixture did not establish native history: {baseline:?}"
    );
    assert_eq!(baseline.geometry, (100, 30));
    assert_eq!(baseline.cursor.1, baseline.geometry.1 - 5);
    assert!(
        baseline.cursor_visible,
        "composer caret is not visible: {baseline:?}"
    );
    assert!(
        idle_composer(&baseline),
        "baseline composer is not empty: {baseline:?}"
    );
    assert_session_and_caret(&baseline, &ledger_rows);
    assert_live_panel_is_volatile(&baseline, &initial_labels);

    let mut canonical = vec![
        "seed transcript".to_string(),
        "Existing work ledger".to_string(),
    ];
    canonical.extend(ledger_rows.iter().cloned());
    assert_ordered_once(
        &baseline,
        &canonical.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(
        occurrences(&state_text(&baseline), "repeated ledger row"),
        2,
        "two legitimate rows with identical text must both survive"
    );

    submit_prompt(&session, "expand plan");
    let expanded_labels = (1..=8)
        .map(|index| format!("expanded task {index}"))
        .collect::<Vec<_>>();
    let expanded = settled_plan_state(&session, &expanded_labels[0]);
    assert_eq!(expanded.geometry, baseline.geometry);
    assert_eq!(
        expanded.cursor, baseline.cursor,
        "growth moved the empty composer caret"
    );
    assert_eq!(expanded.cursor.1, expanded.geometry.1 - 5);
    assert!(
        expanded.history_size > baseline.history_size,
        "panel growth did not bank displaced cement: {baseline:?} -> {expanded:?}"
    );
    assert!(
        expanded.history.starts_with(&baseline.history),
        "panel growth rewrote existing native history"
    );
    assert_live_panel_is_volatile(&expanded, &expanded_labels);
    assert_session_and_caret(&expanded, &ledger_rows);
    for label in &initial_labels {
        assert_eq!(
            occurrences(&state_text(&expanded), label),
            0,
            "replaced task {label:?} remained visible after expansion:\n{}",
            state_text(&expanded)
        );
    }
    for label in &expanded_labels {
        assert_eq!(
            occurrences(&state_text(&expanded), label),
            1,
            "expanded task {label:?} is missing or duplicated:\n{}",
            state_text(&expanded)
        );
    }
    canonical.push("expand plan".to_string());
    assert_ordered_once(
        &expanded,
        &canonical.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    session
        .send_text("draft repaint")
        .expect("type repaint draft");
    let draft = session
        .capture_state_when_stable(TIMEOUT, |state| {
            screen_text(state).contains("draft repaint")
                && screen_text(state).contains(&expanded_labels[0])
        })
        .unwrap_or_else(|error| panic!("draft repaint did not settle: {error}"));
    assert_eq!(draft.geometry, expanded.geometry);
    assert_eq!(
        draft.cursor.1, expanded.cursor.1,
        "draft moved the composer row"
    );
    assert!(
        draft.cursor_visible,
        "draft hid the composer caret: {draft:?}"
    );
    let composer_row = draft
        .screen
        .iter()
        .find(|row| row.trim_end().starts_with("│ ❯") && row.trim_end().ends_with('│'))
        .expect("composer row with draft");
    let marker = composer_row.find('❯').expect("composer prompt marker");
    let expected_draft_caret =
        UnicodeWidthStr::width(&composer_row[..marker]) + UnicodeWidthStr::width("❯ draft repaint");
    assert_eq!(
        draft.cursor.0, expected_draft_caret as u16,
        "draft caret did not track the real composer input"
    );
    assert!(
        draft.history == expanded.history,
        "a transient composer repaint changed native history"
    );
    assert_session_and_history_budget(&draft, &ledger_rows);
    assert_live_panel_is_volatile(&draft, &expanded_labels);
    assert_ordered_once(
        &draft,
        &canonical.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    for _ in "draft repaint".chars() {
        session.send_key("BSpace").expect("clear repaint draft");
    }
    let after_repaint = settled_plan_state(&session, &expanded_labels[0]);
    assert_eq!(
        after_repaint, expanded,
        "a transient composer repaint changed the settled panel"
    );

    submit_prompt(&session, "shrink plan");
    let shortened_labels = [
        "shortened task one".to_string(),
        "shortened task two".to_string(),
        "shortened task three".to_string(),
    ];
    let shortened = settled_plan_state(&session, &shortened_labels[0]);
    assert_eq!(shortened.geometry, baseline.geometry);
    assert_eq!(shortened.cursor.0, baseline.cursor.0);
    assert_eq!(
        shortened.cursor.1,
        expanded.cursor.1 - (expanded_labels.len() - shortened_labels.len()) as u16,
        "shrinking the panel must move the inline caret up by the five removed task rows"
    );
    assert!(
        shortened.history_size >= expanded.history_size,
        "shrinking the panel unbanked native history: {expanded:?} -> {shortened:?}"
    );
    assert!(
        shortened.history.starts_with(&expanded.history),
        "shrinking the panel rewrote existing native history"
    );
    assert_live_panel_is_volatile(&shortened, &shortened_labels);
    assert_session_and_caret(&shortened, &ledger_rows);
    for label in &expanded_labels {
        assert_eq!(
            occurrences(&state_text(&shortened), label),
            0,
            "replaced task {label:?} remained visible after shrink:\n{}",
            state_text(&shortened)
        );
    }
    for label in &shortened_labels {
        assert_eq!(
            occurrences(&state_text(&shortened), label),
            1,
            "shortened task {label:?} is missing or duplicated:\n{}",
            state_text(&shortened)
        );
    }
    canonical.push("shrink plan".to_string());
    assert_ordered_once(
        &shortened,
        &canonical.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    submit_prompt(&session, "clear plan");
    let cleared = session
        .capture_state_when_stable(TIMEOUT, |state| {
            idle_composer(state) && !screen_text(state).contains("PLAN ·")
        })
        .unwrap_or_else(|error| panic!("cleared plan did not settle: {error}"));
    assert_eq!(cleared.geometry, baseline.geometry);
    assert_eq!(
        cleared.cursor.0, baseline.cursor.0,
        "clearing the panel moved the composer caret column"
    );
    assert_session_and_caret(&cleared, &ledger_rows);
    assert!(
        cleared.history.starts_with(&shortened.history),
        "clearing the panel rewrote prior native history"
    );
    assert!(
        !screen_text(&cleared).contains("PLAN ·"),
        "the cleared panel stayed visible"
    );
    canonical.push("clear plan".to_string());
    canonical.push("Updated plan".to_string());
    for label in &shortened_labels {
        canonical.push(label.clone());
    }
    assert_ordered_once(
        &cleared,
        &canonical.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(
        occurrences(&state_text(&cleared), "shortened task one"),
        1,
        "the cleared panel should cement its final revision exactly once:\n{}",
        state_text(&cleared)
    );
    assert_eq!(
        occurrences(&state_text(&cleared), "Updated plan"),
        1,
        "the semantic clear snapshot was lost or duplicated:\n{}",
        state_text(&cleared)
    );
    let last_snapshot_row = cleared
        .screen
        .iter()
        .rposition(|row| row.contains("shortened task three"))
        .expect("last task row of the cemented snapshot") as u16;
    assert_eq!(
        cleared.cursor.1,
        last_snapshot_row + 3,
        "the cleared snapshot must be followed by its blank boundary and the composer box"
    );
    for label in &initial_labels {
        assert_eq!(
            occurrences(&state_text(&cleared), label),
            0,
            "superseded task {label:?} was cemented with the cleared plan:\n{}",
            state_text(&cleared)
        );
    }
    for label in &expanded_labels {
        assert_eq!(
            occurrences(&state_text(&cleared), label),
            0,
            "superseded task {label:?} was cemented with the cleared plan:\n{}",
            state_text(&cleared)
        );
    }
    assert_eq!(
        occurrences(&state_text(&cleared), "PLAN ·"),
        0,
        "volatile panel chrome was cemented with the plan:\n{}",
        state_text(&cleared)
    );
}

/// An unfinished list is cemented on the way out, and the rows survive the
/// process. Without the exit hook the panel is volatile chrome and the
/// successful `update_plan` calls are hidden, so the plan would leave no trace
/// anywhere — which is the failure this test exists to catch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_task_list_reaches_scrollback_when_the_session_ends() {
    if !require_tmux("tmux task panel exit-cementing regression") {
        return;
    }
    let session = start(workspace());

    let live = session.capture_until(TIMEOUT, |pane| pane.contains(CURRENT_ITEM));
    assert!(
        live.contains(CURRENT_ITEM),
        "the task panel never appeared:\n{live}"
    );
    // While live the panel is chrome, so the plan has produced no transcript
    // row: no cemented `Updated plan` headline stands above the composer.
    assert!(
        !live.contains("Updated plan"),
        "a live plan cemented a transcript row:\n{live}"
    );

    session.send_ctrl_c().unwrap();
    session.capture_until(TIMEOUT, |pane| pane.contains("Press Ctrl+C again to exit"));
    session.send_ctrl_c().unwrap();
    // The one assertion here that carried no diagnostics: a timeout already
    // reports the pane from inside `wait_for_exit`, but a non-zero exit printed
    // only the two numbers. An intermittent failure of this test on 2026-09-11
    // could not be diagnosed for exactly that reason.
    let status = session.wait_for_exit(TIMEOUT).unwrap();
    assert_eq!(
        status,
        0,
        "Pluto exited {status}; pane:\n{}",
        session.capture()
    );

    let after = session.capture();
    assert!(
        after.contains("Updated plan"),
        "the exit cemented no task-list snapshot:\n{after}"
    );
    assert!(
        after.contains(CURRENT_ITEM),
        "the cemented snapshot lost the in-progress item:\n{after}"
    );
}
