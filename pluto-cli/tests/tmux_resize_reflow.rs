//! Native-history rebuild regressions, driven through a real terminal.
//!
//! Cemented transcript rows live in the terminal's own scrollback and are
//! emitted exactly once, so every rebuild — a resize reflow, a theme swap —
//! has to purge and replay them. Nothing below the driver can observe whether
//! that actually happened, which is why these tests run tmux.

#![cfg(unix)]

pub mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use support::{IsolatedHome, LaunchSpec, TmuxAppState, TmuxSession, require_tmux};

/// Lines of the first turn, each of which must appear exactly once. Compact
/// activity keeps provider reasoning private, so the durable receipt replaces
/// the reasoning headline that older versions exposed. Losing one means a
/// rebuild dropped history; seeing one twice means a rebuild appended instead
/// of replacing.
const TURN_ONE: [&str; 4] = [
    "Inspect the repository and summarize the architecture",
    "The workspace contains a CLI and an",
    "The UI is driven by a value-based screen model",
    "✓ Ran $ ls pluto-cli",
];

/// Whether every box border in `capture` is closed on the line that opens it.
///
/// A half-drawn border is the signature of a frame captured mid-rebuild, at an
/// intermediate width. The turn rail's `╭─ n calls` header is deliberately
/// unclosed and is not a border, so it is excluded — a run of dashes is what
/// distinguishes the input box from the rail.
fn borders_balanced(capture: &str) -> bool {
    capture
        .lines()
        .filter(|line| !line.trim_start().starts_with("╭─ "))
        .all(|line| {
            line.contains('╭') == line.contains('╮') && line.contains('╰') == line.contains('╯')
        })
}

/// Everything below the session header.
///
/// The wordmark is lettering, not a box: its P row closes with a lone `╯`,
/// which `borders_balanced` would read as a half-drawn border. The header is
/// cemented first and separated from the transcript by a blank line. The tip
/// can sit beside any wordmark row, so its position is not the header's end.
fn below_session_header(capture: &str) -> &str {
    match capture.find(HEADER_HINT) {
        Some(index) => capture[index..]
            .split_once("\n\n")
            .map_or(capture, |(_, body)| body),
        None => capture,
    }
}

/// Stable across tip selection, widths, and glyph modes.
const HEADER_HINT: &str = "✨ ";

const PHASE3_PROMPT: &str = "phase3 user  prompt marker";
const PHASE4_PROMPT: &str = "phase4 round-trip prompt marker";
const PHASE4_WIDE_LINE: &str =
    "phase4 wide row 06: amber birch cobalt dahlia emerald fuchsia garnet";
const PHASE4_WIDE_B_PREFIX: &str = "phase4 wide row 06: amber birch cobalt dahlia emerald";
const PHASE4_WIDE_B_SUFFIX: &str = "fuchsia garnet";
const PHASE3_PALETTE_ROW: &str = "permissions";
const PHASE3_WIDTHS: [u16; 2] = [80, 110];
const PHASE3_REGRESSION_HEIGHTS: [u16; 3] = [10, 12, 14];

fn palette_extent(state: &TmuxAppState, context: &str) -> (usize, usize, usize) {
    let title = state
        .screen
        .iter()
        .position(|row| row.contains("Command palette"))
        .unwrap_or_else(|| panic!("{context}: palette title missing from tall calibration"));
    assert!(
        title >= 2,
        "{context}: palette title has no separator and top rule"
    );
    let rule = &state.screen[title - 1];
    assert!(
        rule.trim_start().starts_with('─') && rule.trim().chars().all(|character| character == '─'),
        "{context}: palette top rule is not immediately above its title: {rule:?}"
    );
    assert!(
        state.screen[title - 2].trim().is_empty(),
        "{context}: palette lacks its blank transcript separator"
    );
    let status = state
        .screen
        .iter()
        .rposition(|row| row.contains("transcript ·"))
        .unwrap_or_else(|| panic!("{context}: live status row missing from calibration"));
    assert!(
        status >= 3,
        "{context}: status row has no composer above it"
    );
    assert!(
        state.screen[status - 3].trim_start().starts_with('╭')
            && state.screen[status - 1].trim_start().starts_with('╰'),
        "{context}: palette calibration did not include the full composer"
    );
    let separator = title - 2;
    (status - separator + 1, title, separator)
}

fn assert_palette_threshold_position(
    state: &TmuxAppState,
    threshold: usize,
    context: &str,
) -> usize {
    let title = state
        .screen
        .iter()
        .position(|row| row.contains("Command palette"));
    let height = state.geometry.1 as isize;
    let expected = height - threshold as isize + 2;
    if expected < 0 {
        assert!(
            title.is_none(),
            "{context}: palette title unexpectedly fits below measured threshold: {title:?}"
        );
        return height.saturating_sub(threshold as isize).max(0) as usize;
    }
    let title = title.unwrap_or_else(|| {
        panic!("{context}: palette title missing at the measured threshold position {expected}")
    });
    assert_eq!(
        title as isize, expected,
        "{context}: palette title is not at the measured threshold position"
    );
    if height as usize == threshold {
        assert!(
            state.screen[title - 2].trim().is_empty(),
            "{context}: threshold-height overlay lost its leading separator"
        );
    }
    height.saturating_sub(threshold as isize).max(0) as usize
}

fn assert_exposed_rows_preserved(
    baseline: &TmuxAppState,
    overlay: &TmuxAppState,
    overlay_start: usize,
    context: &str,
) {
    assert_eq!(
        overlay.history, baseline.history,
        "{context}: palette changed native history"
    );
    for index in 0..overlay_start {
        assert_eq!(
            overlay.screen[index], baseline.screen[index],
            "{context}: palette changed exposed baseline row {index}"
        );
    }
}

fn phase3_fixture(directory: &Path) -> (PathBuf, Vec<String>) {
    let mut answer = vec![
        "phase3 alpha marker".to_string(),
        "phase3 repeated row".to_string(),
        "phase3 repeated row".to_string(),
    ];
    for index in 0..12 {
        answer.push(format!("phase3row{index:02} segmenta{index:02} segmentb{index:02} segmentc{index:02} segmentd{index:02} segmente{index:02} segmentf{index:02} segmentg{index:02} phase3tail{index:02}"));
    }
    answer.push("phase3 omega marker".to_string());
    let body = answer.join("\n\n");
    let fixture = directory.join("palette-round-trip.jsonl");
    let contents = [
        serde_json::json!({"at_ms": 0, "kind": "prompt", "text": PHASE3_PROMPT}),
        serde_json::json!({"at_ms": 20, "kind": "text_chunk", "text": body}),
        serde_json::json!({"at_ms": 40, "kind": "turn_complete"}),
    ]
    .into_iter()
    .map(|event| event.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&fixture, contents).expect("write isolated palette fixture");
    let expected = std::iter::once(PHASE3_PROMPT.to_string())
        .chain(["phase3 alpha marker".to_string()])
        .chain(
            ["phase3 repeated row", "phase3 repeated row"]
                .into_iter()
                .map(str::to_string),
        )
        .chain((0..12).flat_map(|index| {
            [
                format!("phase3row{index:02}"),
                format!("segmenta{index:02}"),
                format!("segmentb{index:02}"),
                format!("segmentc{index:02}"),
                format!("segmentd{index:02}"),
                format!("segmente{index:02}"),
                format!("segmentf{index:02}"),
                format!("segmentg{index:02}"),
                format!("phase3tail{index:02}"),
            ]
        }))
        .chain(["phase3 omega marker".to_string()])
        .collect();
    (fixture, expected)
}

fn assert_ordered_occurrences(text: &str, expected: &[String], context: &str) {
    let mut search_from = 0;
    for marker in expected {
        let relative = text[search_from..].find(marker).unwrap_or_else(|| {
            panic!("{context}: missing or out-of-order transcript marker {marker:?}:\n{text}")
        });
        search_from += relative + marker.len();
    }
    for (index, marker) in expected.iter().enumerate() {
        if expected[..index].contains(marker) {
            continue;
        }
        let expected_count = expected.iter().filter(|item| *item == marker).count();
        let count = occurrences(text, marker);
        assert_eq!(
            count, expected_count,
            "{context}: expected transcript marker {marker:?} {expected_count} times, saw {count}:\n{text}"
        );
    }
    assert_eq!(
        occurrences(text, "phase3 repeated row"),
        2,
        "{context}: repeated fixture content lost multiplicity:\n{text}"
    );
}

fn assert_transcript_state(state: &TmuxAppState, expected: &[String], context: &str) {
    let transcript = state.transcript_text();
    assert_ordered_occurrences(&transcript, expected, context);
    assert_eq!(
        occurrences(&transcript, ">_ │"),
        1,
        "{context}: session header is missing or duplicated"
    );
}

fn assert_escape_slash_delta(baseline: &TmuxAppState, escaped: &TmuxAppState, context: &str) {
    assert_eq!(
        escaped.history, baseline.history,
        "{context}: Escape changed history"
    );
    assert_eq!(
        escaped.geometry, baseline.geometry,
        "{context}: Escape changed geometry"
    );
    assert_eq!(
        escaped.cursor_visible, baseline.cursor_visible,
        "{context}: Escape changed cursor visibility"
    );
    let (x, y) = baseline.cursor;
    assert_eq!(
        escaped.cursor,
        (x + 1, y),
        "{context}: Escape did not leave the retained slash at the composer caret"
    );
    let row_index = y as usize;
    for (index, (before, after)) in baseline.screen.iter().zip(&escaped.screen).enumerate() {
        if index != row_index {
            assert_eq!(after, before, "{context}: Escape moved visible row {index}");
            continue;
        }
        let mut expected = before.chars().collect::<Vec<_>>();
        assert_eq!(
            expected.get(x as usize),
            Some(&' '),
            "{context}: baseline caret is not on an empty composer cell"
        );
        expected[x as usize] = '/';
        let expected = expected.into_iter().collect::<String>();
        assert_eq!(
            after, &expected,
            "{context}: Escape changed the composer row"
        );
    }
}

fn visible_palette_selections(state: &TmuxAppState) -> Vec<(usize, String)> {
    state
        .screen
        .iter()
        .enumerate()
        .filter(|(_, row)| row.trim_start().starts_with('›'))
        .map(|(index, row)| (index, row.trim_end().to_string()))
        .collect()
}

fn occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

#[test]
fn rapid_resize_while_streaming_rebuilds_native_tmux_history() {
    if !require_tmux("tmux resize regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    // A fixture of its own, whose last line sits ten minutes out so playback
    // never reaches the `Quit` that `play_automated` sends when a timeline
    // runs dry. `complex.jsonl` quits at 1850 ms — once pluto exits, the
    // alternate screen goes with it and the capture is empty, so this test
    // used to be racing a shutdown it could not see.
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    let server = start_playback(workspace, binary, &fixture);

    // Wait on the app, not the clock. Under a parallel workspace run, process
    // start and every tmux round trip stretch far enough that a fixed sleep
    // began the resizes before the first frame existed.
    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[0])
    });
    assert!(
        started.contains(TURN_ONE[0]),
        "pluto never rendered its first frame:\n{started}"
    );

    for (width, height) in [(44, 12), (96, 28), (38, 10), (110, 20), (52, 14), (88, 24)] {
        // A detached one-pane tmux window has no sibling pane from which
        // `resize-pane` can take cells, so resize the owning window first.
        // The explicit pane resize remains the operation under test.
        server.resize(width, height).expect("resize tmux terminal");
        std::thread::sleep(Duration::from_millis(55));
    }

    // Poll for the settled frame rather than guessing when it arrives: the
    // last resize is followed by a rebuild and a settled-size recheck, and how
    // long those take is exactly what varies with machine load.
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        TURN_ONE.iter().all(|line| occurrences(capture, line) == 1)
            && occurrences(capture, "transcript · 42/200k") == 1
            && borders_balanced(capture)
    });

    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&capture, unique),
            1,
            "{unique:?} was lost or duplicated after resize:\n{capture}"
        );
    }
    assert_eq!(
        occurrences(&capture, "transcript · 42/200k"),
        1,
        "expected one live status footer:\n{capture}"
    );
    assert!(
        borders_balanced(below_session_header(&capture)),
        "partial border from an intermediate width:\n{capture}"
    );
}

#[test]
fn resize_a_to_b_to_a_replays_the_configured_physical_tail() {
    if !require_tmux("Phase 4 bounded resize round trip") {
        return;
    }

    const A: (u16, u16) = (80, 12);
    const B: (u16, u16) = (56, 10);
    const REPLAY_CAP: usize = 3;
    const EXPECTED_TAIL_A: [&str; REPLAY_CAP] = [
        PHASE4_WIDE_LINE,
        "phase4 repeated tail row",
        "phase4 repeated tail row",
    ];
    const EXPECTED_TAIL_B: [&str; REPLAY_CAP] = [
        PHASE4_WIDE_B_SUFFIX,
        "phase4 repeated tail row",
        "phase4 repeated tail row",
    ];

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let fixture_directory = tempfile::tempdir().expect("create isolated Phase 4 fixture directory");
    let (fixture, expected) = phase4_fixture(fixture_directory.path());
    assert!(
        expected.len() > REPLAY_CAP,
        "fixture must exceed the configured cap"
    );

    let server = start_phase4_fixture(workspace, binary, &fixture, A.0, A.1, REPLAY_CAP);
    let initial = submit_phase4_prompt(&server, &expected, A, "initial A capture");
    assert_eq!(initial.geometry, A);
    assert_reflow_composer_placement(&initial, "initial A placement");

    for (width, height, label) in [(B.0, B.1, "B"), (A.0, A.1, "A return")] {
        server
            .resize(width, height)
            .unwrap_or_else(|error| panic!("resize to {label} geometry failed: {error}"));
        let state = server
            .capture_state_when_stable(Duration::from_secs(15), |state| {
                reflow_composer_is_settled(state, width, height)
            })
            .unwrap_or_else(|error| panic!("resize to {label} did not settle: {error}"));

        assert_eq!(
            state.geometry,
            (width, height),
            "{label}: wrong pane geometry"
        );
        let text = state.transcript_text();
        let expected_tail = if width == B.0 {
            &EXPECTED_TAIL_B
        } else {
            &EXPECTED_TAIL_A
        };
        for old in &expected[..expected.len() - REPLAY_CAP] {
            assert_eq!(
                occurrences(&text, old),
                0,
                "{label}: bounded replay retained an older row {old:?}:\n{text}"
            );
        }
        if width == B.0 {
            assert_eq!(
                occurrences(&text, "phase4 wide row 06:"),
                0,
                "B: cap retained the clipped first physical row of the wrapped item:\n{text}"
            );
        }
        assert_eq!(
            occurrences(&text, PHASE4_PROMPT),
            0,
            "{label}: bounded replay retained the submitted prompt:\n{text}"
        );
        assert_ordered_markers(&text, expected_tail, label);
        let header_marker = if width == B.0 { "PLUTO" } else { ">_ │" };
        assert_session_header(&state, header_marker, label);
        assert_bounded_replay_block(
            &state,
            expected_tail,
            header_marker,
            &format!("{label}: bounded replay"),
        );
        assert_reflow_composer_placement(&state, &format!("{label}: live placement"));
    }
}

#[test]
fn resize_a_to_b_to_a_below_the_replay_cap_restores_native_history() {
    if !require_tmux("Phase 4 complete resize round trip") {
        return;
    }

    const A: (u16, u16) = (80, 12);
    const B: (u16, u16) = (56, 10);
    const FULL_TAIL_ROWS: usize = 11; // prompt, its separator, and nine answer rows
    const REPLAY_CAP: usize = 32; // room for the startup notice at both tested widths
    const { assert!(FULL_TAIL_ROWS < REPLAY_CAP) };

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let fixture_directory = tempfile::tempdir().expect("create isolated Phase 4 fixture directory");
    let (fixture, expected) = phase4_fixture(fixture_directory.path());
    let server = start_phase4_fixture(workspace, binary, &fixture, A.0, A.1, REPLAY_CAP);
    let initial = submit_phase4_prompt(&server, &expected, A, "below-cap initial A capture");
    assert_eq!(initial.geometry, A);
    assert_reflow_composer_placement(&initial, "below-cap initial A placement");
    assert_sandbox_notice(&initial, "below-cap initial A");
    assert_native_capture_below_replay_cap(&initial, REPLAY_CAP, "below-cap initial A");

    server
        .resize(B.0, B.1)
        .expect("resize below-cap fixture to B");
    let at_b = server
        .capture_state_when_stable(Duration::from_secs(15), |state| {
            reflow_composer_is_settled(state, B.0, B.1)
        })
        .unwrap_or_else(|error| panic!("below-cap resize to B did not settle: {error}"));
    let expected_at_b = phase4_expected_markers_at_width(&expected, B.0);
    assert_full_reflow_content(&at_b, &expected_at_b, "PLUTO", "below-cap B content");
    assert_reflow_composer_placement(&at_b, "below-cap B placement");
    assert_sandbox_notice(&at_b, "below-cap B");
    assert_native_capture_below_replay_cap(&at_b, REPLAY_CAP, "below-cap B");

    server
        .resize(A.0, A.1)
        .expect("resize below-cap fixture back to A");
    let returned = server
        .capture_state_when_stable(Duration::from_secs(15), |state| {
            reflow_composer_is_settled(state, A.0, A.1)
        })
        .unwrap_or_else(|error| panic!("below-cap return to A did not settle: {error}"));
    assert_sandbox_notice(&returned, "below-cap returned A");
    assert_native_capture_below_replay_cap(&returned, REPLAY_CAP, "below-cap returned A");
    assert_eq!(
        returned, initial,
        "below-cap A→B→A changed native history, visible placement, or cursor"
    );
}

fn start_playback(workspace: &Path, binary: &Path, fixture: &Path) -> TmuxSession {
    TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: true,
        },
    )
    .expect("start isolated tmux server")
}

fn start_phase3_fixture(
    workspace: &Path,
    binary: &Path,
    fixture: &Path,
    width: u16,
    height: u16,
) -> TmuxSession {
    TmuxSession::start(
        IsolatedHome::mock_playback_without_sandbox(),
        LaunchSpec {
            binary,
            args: vec!["--mock-fixture".into(), fixture.display().to_string()],
            workspace,
            width,
            height,
            linger_after_exit: false,
        },
    )
    .expect("start isolated Phase 3 fixture session")
}

fn phase4_fixture(directory: &Path) -> (PathBuf, Vec<String>) {
    let answer = vec![
        "phase4 old row 00".to_string(),
        "phase4 old row 01".to_string(),
        "phase4 old row 02".to_string(),
        "phase4 old row 03".to_string(),
        "phase4 old row 04".to_string(),
        "phase4 retained row 05".to_string(),
        PHASE4_WIDE_LINE.to_string(),
        "phase4 repeated tail row".to_string(),
        "phase4 repeated tail row".to_string(),
    ];
    let fixture = directory.join("resize-a-b-a.jsonl");
    let contents = [
        serde_json::json!({"at_ms": 0, "kind": "prompt", "text": PHASE4_PROMPT}),
        serde_json::json!({"at_ms": 20, "kind": "text_chunk", "text": answer.join("\n")}),
        serde_json::json!({"at_ms": 40, "kind": "turn_complete"}),
    ]
    .into_iter()
    .map(|event| event.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&fixture, contents).expect("write isolated Phase 4 fixture");
    (
        fixture,
        std::iter::once(PHASE4_PROMPT.to_string())
            .chain(answer)
            .collect(),
    )
}

fn start_phase4_fixture(
    workspace: &Path,
    binary: &Path,
    fixture: &Path,
    width: u16,
    height: u16,
    max_rows: usize,
) -> TmuxSession {
    let home = IsolatedHome::mock_playback_without_sandbox();
    let config_path = home.path().join(".pluto/config.toml");
    let config = std::fs::read_to_string(&config_path).expect("read isolated mock config");
    std::fs::write(
        config_path,
        format!("{config}\n[ui]\nresize_reflow_max_rows = {max_rows}\n"),
    )
    .expect("configure isolated transcript replay cap");
    TmuxSession::start(
        home,
        LaunchSpec {
            binary,
            args: vec!["--mock-fixture".into(), fixture.display().to_string()],
            workspace,
            width,
            height,
            linger_after_exit: false,
        },
    )
    .expect("start isolated Phase 4 tmux server")
}

fn submit_phase4_prompt(
    server: &TmuxSession,
    expected: &[String],
    geometry: (u16, u16),
    context: &str,
) -> TmuxAppState {
    let started = server.capture_until(Duration::from_secs(15), |capture| capture.contains("│ ❯"));
    assert!(
        started.contains("│ ❯"),
        "{context}: Pluto never rendered its composer:\n{started}"
    );
    server
        .send_text(PHASE4_PROMPT)
        .expect("type Phase 4 prompt");
    server.send_enter().expect("submit Phase 4 prompt");
    let state = server
        .capture_state_when_stable(Duration::from_secs(15), |state| {
            let text = state.transcript_text();
            text.contains("phase4 repeated tail row")
                && !text.contains("◇ writing")
                && state.geometry == geometry
        })
        .unwrap_or_else(|error| panic!("{context}: fixture did not settle: {error}"));
    assert_transcript_content(&state, expected, context);
    assert!(
        state.history_size > 0,
        "{context}: fixture did not fill native history before the resize: {state:?}"
    );
    assert!(
        state.history_limit > expected.len() + state.geometry.1 as usize,
        "{context}: tmux history limit is not comfortably above the fixture budget: {state:?}"
    );
    state
}

fn assert_transcript_content(state: &TmuxAppState, expected: &[String], context: &str) {
    let text = state.transcript_text();
    let expected = expected.iter().map(String::as_str).collect::<Vec<_>>();
    assert_ordered_markers(&text, &expected, context);
    assert_eq!(
        occurrences(&text, ">_ │"),
        1,
        "{context}: session header is missing or duplicated:\n{text}"
    );
}

fn assert_ordered_markers(text: &str, expected: &[&str], context: &str) {
    let mut search_from = 0;
    for marker in expected {
        let relative = text[search_from..].find(marker).unwrap_or_else(|| {
            panic!("{context}: missing or out-of-order marker {marker:?}:\n{text}")
        });
        search_from += relative + marker.len();
    }
    for (index, marker) in expected.iter().enumerate() {
        if expected[..index].contains(marker) {
            continue;
        }
        assert_eq!(
            occurrences(text, marker),
            expected.iter().filter(|item| *item == marker).count(),
            "{context}: marker multiplicity changed for {marker:?}:\n{text}"
        );
    }
}

fn assert_bounded_replay_block(
    state: &TmuxAppState,
    expected_tail: &[&str],
    header_marker: &str,
    context: &str,
) {
    let rows = state
        .history
        .iter()
        .chain(&state.screen)
        .map(|row| row.trim_end().to_string())
        .collect::<Vec<_>>();
    let composer_top = state.history.len() + state.geometry.1 as usize - 4;
    let header_marker_row = rows
        .iter()
        .take(composer_top)
        .position(|row| row.contains(header_marker))
        .unwrap_or_else(|| panic!("{context}: session header marker is missing: {rows:?}"));
    let tip_row = rows
        .iter()
        .take(composer_top)
        .position(|row| row.contains(HEADER_HINT))
        .unwrap_or_else(|| panic!("{context}: session tip is missing: {rows:?}"));
    let wordmark_bottom = rows
        .iter()
        .take(composer_top)
        .rposition(|row| row.trim_start().starts_with('╵'));
    let header_end = header_marker_row
        .max(tip_row)
        .max(wordmark_bottom.unwrap_or(0));
    assert_eq!(
        rows.get(header_end + 1).map(String::as_str),
        Some(""),
        "{context}: root header does not have its own separator row: {rows:?}"
    );
    let body_start = header_end + 2;
    assert!(
        composer_top > body_start,
        "{context}: no transcript rows before composer"
    );
    assert_eq!(
        rows.get(composer_top - 1).map(String::as_str),
        Some(""),
        "{context}: transcript lacks the blank row before the composer: {rows:?}"
    );
    assert_eq!(
        &rows[body_start..composer_top - 1],
        expected_tail,
        "{context}: bounded replay body differs (including blank rows): {rows:?}"
    );
}

fn assert_native_capture_below_replay_cap(state: &TmuxAppState, replay_cap: usize, context: &str) {
    let captured_rows = state.history.len() + state.screen.len();
    assert!(
        captured_rows < replay_cap,
        "{context}: {captured_rows} captured rows do not fit below the {replay_cap}-row replay cap"
    );
}

fn assert_reflow_composer_placement(state: &TmuxAppState, context: &str) {
    let height = state.geometry.1 as usize;
    assert!(height >= 4, "{context}: pane is too short for the composer");
    let composer_top = height - 4;
    assert!(
        state.screen[composer_top].trim_start().starts_with('╭'),
        "{context}: composer top border is not pinned at row {composer_top}: {:?}",
        state.screen
    );
    assert!(
        state.screen[composer_top + 1]
            .trim_start()
            .starts_with("│ ❯"),
        "{context}: composer input is not immediately below its top border: {:?}",
        state.screen
    );
    assert!(
        state.screen[composer_top + 2].trim_start().starts_with('╰'),
        "{context}: composer lower border is not at row {}: {:?}",
        composer_top + 2,
        state.screen
    );
    assert!(
        state.screen[composer_top + 3].contains("transcript ·"),
        "{context}: status line is not at row {}: {:?}",
        composer_top + 3,
        state.screen
    );
    assert_eq!(
        state.cursor,
        (4, (composer_top + 1) as u16),
        "{context}: caret did not return to the empty composer cell"
    );
    assert!(
        state.cursor_visible,
        "{context}: cursor is hidden after reflow"
    );
}

fn reflow_composer_is_settled(state: &TmuxAppState, width: u16, height: u16) -> bool {
    if state.geometry != (width, height) || height < 4 {
        return false;
    }
    state.screen.windows(4).any(|rows| {
        rows[0].trim_start().starts_with('╭')
            && rows[0].trim_end().ends_with('╮')
            && rows[1].trim_start().starts_with("│ ❯")
            && rows[1].trim_end().ends_with('│')
            && rows[2].trim_start().starts_with('╰')
            && rows[2].trim_end().ends_with('╯')
            && rows[3].contains("transcript ·")
    }) && !state.transcript_text().contains("◇ writing")
}

fn assert_session_header(state: &TmuxAppState, marker: &str, context: &str) {
    assert_eq!(
        occurrences(&state.transcript_text(), marker),
        1,
        "{context}: expected one session-header marker {marker:?}:\n{}",
        state.transcript_text()
    );
}

fn assert_full_reflow_content(
    state: &TmuxAppState,
    expected: &[String],
    header_marker: &str,
    context: &str,
) {
    let text = state.transcript_text();
    let expected = expected.iter().map(String::as_str).collect::<Vec<_>>();
    assert_ordered_markers(&text, &expected, context);
    assert_session_header(state, header_marker, context);
}

fn phase4_expected_markers_at_width(expected: &[String], width: u16) -> Vec<String> {
    expected
        .iter()
        .flat_map(|line| {
            if width == 56 && line == PHASE4_WIDE_LINE {
                vec![
                    PHASE4_WIDE_B_PREFIX.to_string(),
                    PHASE4_WIDE_B_SUFFIX.to_string(),
                ]
            } else {
                vec![line.clone()]
            }
        })
        .collect()
}

fn submit_phase3_prompt(server: &TmuxSession, expected: &[String], context: &str) -> TmuxAppState {
    let started = server.capture_until(Duration::from_secs(15), |capture| capture.contains("│ ❯"));
    assert!(
        started.contains("│ ❯"),
        "{context}: Pluto never rendered its composer:\n{started}"
    );
    server
        .send_text(PHASE3_PROMPT)
        .expect("type Phase 3 prompt");
    server.send_enter().expect("submit Phase 3 prompt");
    let completed = server
        .capture_when_stable(Duration::from_secs(15), |capture| {
            capture.contains("phase3 omega marker")
                && capture.contains("│ ❯ ")
                && !capture.contains("◇ writing")
        })
        .unwrap_or_else(|error| panic!("{context}: fixture did not settle: {error}"));
    assert!(
        completed.contains("phase3 omega marker"),
        "{context}: the final fixture marker never appeared:\n{completed}"
    );
    assert!(
        !completed.contains("◇ writing"),
        "{context}: fixture still showed the busy state after turn completion:\n{completed}"
    );
    let state = server
        .capture_state()
        .unwrap_or_else(|error| panic!("{context}: terminal capture failed: {error}"));
    assert_transcript_state(&state, expected, context);
    assert!(
        state.history_size > 0,
        "{context}: fixture did not exercise native history; state={state:?}"
    );
    assert!(
        state.history_limit > expected.len() + state.geometry.1 as usize,
        "{context}: tmux history limit is not comfortably above the fixture budget; state={state:?}"
    );
    state
}

fn assert_phase3_startup(state: &TmuxAppState, context: &str) {
    let transcript = state.transcript_text();
    for marker in ["╭────╮  ╷", "│    │  │", "├────╯  │", "╵       ╰─────"]
    {
        assert_eq!(
            occurrences(&transcript, marker),
            1,
            "{context}: startup header row {marker:?} is missing or duplicated:\n{transcript}"
        );
    }
    assert_eq!(
        occurrences(&transcript, ">_ │"),
        1,
        "{context}: startup header is missing or duplicated"
    );
    assert_sandbox_notice(state, context);
}

fn assert_sandbox_notice(state: &TmuxAppState, context: &str) {
    let normalized = state
        .transcript_text()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    const NOTICE: &str = "No sandbox runner is configured, so bash commands run directly on this machine. Each one will ask for approval.";
    assert_eq!(
        occurrences(&normalized, NOTICE),
        1,
        "{context}: the no-sandbox startup notice is missing or duplicated:\n{normalized}"
    );
}

fn assert_phase3_wrap_witness(state: &TmuxAppState, context: &str) {
    let rows = state
        .history
        .iter()
        .chain(&state.screen)
        .collect::<Vec<_>>();
    let first = rows
        .iter()
        .position(|row| row.contains("phase3row00"))
        .unwrap_or_else(|| panic!("{context}: first wrapped row is missing"));
    assert!(
        !rows[first].contains("phase3tail00"),
        "{context}: narrow-width fixture row did not wrap: {:?}",
        rows[first]
    );
    assert!(
        rows.iter()
            .enumerate()
            .any(|(index, row)| index > first && row.contains("phase3tail00")),
        "{context}: wrapped fixture tail did not reach a later physical row"
    );
}

fn phase3_palette_cycle(
    server: &TmuxSession,
    baseline: &TmuxAppState,
    expected: Option<&[String]>,
    threshold: usize,
    context: &str,
) {
    if let Some(expected) = expected {
        assert_transcript_state(baseline, expected, context);
    } else {
        assert_phase3_startup(baseline, context);
    }

    server.send_text("/").expect("open root palette");
    let open = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            state
                .screen
                .iter()
                .any(|row| row.contains(PHASE3_PALETTE_ROW))
                && state.screen.iter().any(|row| row.contains("│ ❯ /"))
        })
        .unwrap_or_else(|error| panic!("{context}: palette did not open: {error}"));
    let overlay_start = assert_palette_threshold_position(&open, threshold, context);
    assert_exposed_rows_preserved(baseline, &open, overlay_start, context);

    let selections_before = visible_palette_selections(&open);
    server.send_up().expect("repaint palette selection");
    let repainted = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            let selections = visible_palette_selections(state);
            !selections.is_empty() && selections != selections_before
        })
        .unwrap_or_else(|error| panic!("{context}: visible palette repaint failed: {error}"));
    let repainted_overlay_start = assert_palette_threshold_position(&repainted, threshold, context);
    assert_eq!(
        repainted_overlay_start, overlay_start,
        "{context}: repaint moved the overlay boundary"
    );
    assert_exposed_rows_preserved(baseline, &repainted, overlay_start, context);

    server.send_escape().expect("dismiss root palette");
    let escaped = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            !state
                .screen
                .iter()
                .any(|row| row.contains(PHASE3_PALETTE_ROW))
                && state.screen.iter().any(|row| row.contains("│ ❯ /"))
        })
        .unwrap_or_else(|error| panic!("{context}: palette did not dismiss: {error}"));
    assert_escape_slash_delta(baseline, &escaped, context);
    if let Some(expected) = expected {
        assert_transcript_state(&escaped, expected, context);
    } else {
        assert_phase3_startup(&escaped, context);
    }

    server.send_key("BSpace").expect("clear the retained slash");
    let restored = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            !state
                .screen
                .iter()
                .any(|row| row.contains("Command palette"))
                && state.screen.iter().any(|row| row.contains("│ ❯  "))
        })
        .unwrap_or_else(|error| panic!("{context}: composer did not return: {error}"));
    assert_eq!(
        restored, *baseline,
        "{context}: close changed placement or cursor"
    );
    if let Some(expected) = expected {
        assert_transcript_state(&restored, expected, context);
    } else {
        assert_phase3_startup(&restored, context);
    }
}

/// A palette is live chrome, even when its unfiltered form exceeds the pane.
/// The short filtered frame must replace that clipped predecessor in place;
/// allowing the normal relative repaint to follow it scrolls the root menu into
/// tmux history. A virtual terminal cannot establish this contract because the
/// observed failure is the emulator's native-scrollback behavior.
#[test]
fn filtering_an_overflowing_palette_does_not_append_root_rows_to_tmux_history() {
    if !require_tmux("tmux overflowing-palette regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let server = TmuxSession::start_with_ui_experiments(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock".into()],
            workspace,
            width: 120,
            height: 24,
            linger_after_exit: false,
        },
        "",
    )
    .expect("start isolated overflowing-palette server");

    let started = server.capture_until(Duration::from_secs(15), |capture| capture.contains("│ ❯"));
    assert!(
        started.contains("│ ❯"),
        "Pluto never rendered its editable composer:\n{started}"
    );

    server.send_text("/").expect("open the root palette");
    let root = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("  diff         show this session's workspace changes")
            && capture.contains("│ ❯ /")
    });
    assert!(
        root.contains("  diff         show this session's workspace changes"),
        "the root palette never reached the overflowing form:\n{root}"
    );

    server.send_text("m").expect("filter the palette to /m");
    let filtered = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("Command palette /m") && capture.contains("│ ❯ /m")
    });
    assert!(
        filtered.contains("Command palette /m"),
        "the first filtered palette did not render:\n{filtered}"
    );

    server.send_text("o").expect("filter the palette to /mo");
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("Command palette /mo") && capture.contains("│ ❯ /mo")
    });
    assert!(
        capture.contains("Command palette /mo"),
        "the final filtered palette did not render:\n{capture}"
    );
    assert!(
        !capture.contains("  diff         show this session's workspace changes"),
        "the root palette leaked into native scrollback:\n{capture}"
    );
    assert!(
        !capture.contains("  provider     manage providers"),
        "another root-only palette row leaked into native scrollback:\n{capture}"
    );
}

/// A palette covers the transcript and gives it back. In a short pane the
/// rows it covers were being evicted into tmux's history on the way up and
/// redrawn from the canonical frame on the way down, so every open/close left
/// another copy of the session header above the transcript.
///
/// Only a real terminal can establish this: the duplicate lives in native
/// scrollback, which is the emulator's, not the application's.
#[test]
fn opening_and_closing_a_palette_does_not_duplicate_the_transcript() {
    if !require_tmux("tmux palette close regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let server = TmuxSession::start_with_ui_experiments(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock".into()],
            workspace,
            // Short enough that the palette fills the pane, which is the
            // shape that displaces the transcript at all.
            width: 110,
            height: 14,
            linger_after_exit: false,
        },
        "",
    )
    .expect("start isolated palette-close server");

    let started = server.capture_until(Duration::from_secs(15), |capture| capture.contains("│ ❯"));
    assert!(
        started.contains("│ ❯"),
        "Pluto never rendered its editable composer:\n{started}"
    );

    for cycle in 1..=3 {
        server.send_text("/").expect("open the root palette");
        // A pane this short clips the palette's own header, so readiness is
        // keyed on a row that is actually on screen.
        const PALETTE_ROW: &str = "permissions  review and revoke saved approvals";
        let open = server.capture_until(Duration::from_secs(10), |capture| {
            capture.contains(PALETTE_ROW) && capture.contains("│ ❯ /")
        });
        assert!(
            open.contains(PALETTE_ROW),
            "cycle {cycle}: the palette never opened:\n{open}"
        );

        server.send_escape().expect("dismiss the palette");
        let closed = server.capture_until(Duration::from_secs(10), |capture| {
            !capture.contains(PALETTE_ROW)
        });
        assert!(
            !closed.contains(PALETTE_ROW),
            "cycle {cycle}: the palette never closed:\n{closed}"
        );

        // The wordmark's `>_` row is unique to the session header, and the
        // session has exactly one header however many times a palette has
        // covered it.
        assert_eq!(
            occurrences(&closed, ">_ │"),
            1,
            "cycle {cycle}: the header was duplicated by a palette open/close:\n{closed}"
        );

        server.send_key("BSpace").expect("clear the typed slash");
        server.capture_until(Duration::from_secs(10), |capture| capture.contains("│ ❯  "));
    }
}

#[test]
fn palette_round_trip_preserves_transcript_across_terminal_size_matrix() {
    if !require_tmux("Phase 3 palette size matrix") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let fixture_directory = tempfile::tempdir().expect("create isolated Phase 3 fixture directory");
    let (fixture, expected) = phase3_fixture(fixture_directory.path());

    for width in PHASE3_WIDTHS {
        let calibration = start_phase3_fixture(workspace, binary, &fixture, width, 100);
        let started = calibration.capture_until(Duration::from_secs(15), |capture| {
            capture.contains("│ ❯ ") && capture.contains(">_ │")
        });
        assert!(
            started.contains("│ ❯ ") && started.contains(">_ │"),
            "width={width} startup did not reach a settled composer and header:\n{started}"
        );
        let initial = calibration
            .capture_state_when_stable(Duration::from_secs(10), |state| {
                state.geometry == (width, 100)
                    && state.screen.iter().any(|row| row.contains("│ ❯ "))
            })
            .unwrap_or_else(|error| panic!("width={width} startup capture failed: {error}"));
        assert_phase3_startup(
            &initial,
            &format!("width={width} height=100 fixture=startup"),
        );

        calibration
            .send_text("/")
            .expect("calibrate root palette height");
        let calibrated = calibration
            .capture_state_when_stable(Duration::from_secs(10), |state| {
                state
                    .screen
                    .iter()
                    .any(|row| row.contains(PHASE3_PALETTE_ROW))
                    && state.screen.iter().any(|row| row.contains("│ ❯ /"))
            })
            .unwrap_or_else(|error| panic!("width={width} palette calibration failed: {error}"));
        let (threshold, _, _) = palette_extent(
            &calibrated,
            &format!("width={width} height=100 calibration"),
        );
        assert_eq!(
            calibrated.history, initial.history,
            "width={width} calibration changed history"
        );
        calibration
            .send_escape()
            .expect("dismiss calibrated palette");
        let escaped = calibration
            .capture_state_when_stable(Duration::from_secs(10), |state| {
                !state
                    .screen
                    .iter()
                    .any(|row| row.contains(PHASE3_PALETTE_ROW))
                    && state.screen.iter().any(|row| row.contains("│ ❯ /"))
            })
            .unwrap_or_else(|error| panic!("width={width} calibration Escape failed: {error}"));
        assert_escape_slash_delta(
            &initial,
            &escaped,
            &format!("width={width} height=100 fixture=startup calibration"),
        );
        calibration
            .send_key("BSpace")
            .expect("clear calibration slash");
        let restored = calibration
            .capture_state_when_stable(Duration::from_secs(10), |state| {
                !state
                    .screen
                    .iter()
                    .any(|row| row.contains("Command palette"))
                    && state.screen.iter().any(|row| row.contains("│ ❯  "))
            })
            .unwrap_or_else(|error| panic!("width={width} calibration close failed: {error}"));
        assert_eq!(
            restored, initial,
            "width={width} calibration changed placement"
        );

        let mut heights = PHASE3_REGRESSION_HEIGHTS.to_vec();
        for offset in [-1isize, 0, 1] {
            let height = (threshold as isize + offset) as u16;
            if !heights.contains(&height) {
                heights.push(height);
            }
        }
        heights.sort_unstable();

        for height in &heights {
            let server = start_phase3_fixture(workspace, binary, &fixture, width, *height);
            let context = format!("width={width} height={height} fixture=startup");
            let startup_text = server.capture_until(Duration::from_secs(15), |capture| {
                capture.contains("│ ❯ ") && capture.contains(">_ │")
            });
            assert!(
                startup_text.contains("│ ❯ ") && startup_text.contains(">_ │"),
                "{context}: startup did not reach its header and composer:\n{startup_text}"
            );
            let baseline = server
                .capture_state_when_stable(Duration::from_secs(10), |state| {
                    state.geometry == (width, *height)
                        && state.screen.iter().any(|row| row.contains("│ ❯ "))
                })
                .unwrap_or_else(|error| panic!("{context}: startup capture failed: {error}"));
            assert_phase3_startup(&baseline, &context);
            for cycle in 1..=3 {
                phase3_palette_cycle(
                    &server,
                    &baseline,
                    None,
                    threshold,
                    &format!("{context} cycle={cycle}"),
                );
            }
            let dense_context = format!("width={width} height={height} fixture=dense");
            let dense = submit_phase3_prompt(&server, &expected, &dense_context);
            assert!(
                dense.history_size > 0,
                "{dense_context}: dense fixture failed to exercise pre-existing native history"
            );
            assert!(
                dense.transcript_text().contains(PHASE3_PROMPT),
                "{dense_context}: meaningful double spacing in the prompt was lost"
            );
            if width == 80 {
                assert_phase3_wrap_witness(&dense, &dense_context);
            }
            for cycle in 1..=3 {
                phase3_palette_cycle(
                    &server,
                    &dense,
                    Some(&expected),
                    threshold,
                    &format!("{dense_context} cycle={cycle}"),
                );
            }
        }
    }
}

// End-to-end smoke coverage of the final-state contract: real key routing, a
// real SIGWINCH and the emulator's own scrollback, which the virtual terminal
// only models.
//
// Not a regression guard for the deferral. Against a reintroduced defect this
// fails in roughly half of isolated runs and passes under parallel load,
// because the runtime's follow-up size recheck often repaints correctly before
// the pane settles. The deterministic guards are `pluto-tui`'s driver tests and
// `runtime::renderer`'s blocked-reflow tests.
//
// Only the height changes, so a dropped row is loss rather than a rewrap.
#[test]
fn resizing_under_an_open_palette_loses_no_transcript_row() {
    if !require_tmux("tmux resize-under-palette regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    // Short enough that the palette fills the pane at this size and after the
    // resize below.
    let server = TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            // Narrow enough that the transcript outgrows the pane, so keeping
            // it across the reconstruction requires native scrollback and not
            // just screen rows.
            width: 80,
            height: 14,
            linger_after_exit: true,
        },
    )
    .expect("start isolated resize-under-palette server");

    let started = server.capture_until(Duration::from_secs(15), |capture| {
        TURN_ONE.iter().all(|line| capture.contains(line)) && capture.contains("│ ❯")
    });
    for unique in TURN_ONE {
        assert!(
            started.contains(unique),
            "{unique:?} never rendered before the palette opened:\n{started}"
        );
    }

    // A pane this short clips the palette's own header, so readiness is keyed
    // on a row that is actually on screen.
    const PALETTE_ROW: &str = "permissions  review and revoke saved approvals";
    server.send_text("/").expect("open the root palette");
    let open = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains(PALETTE_ROW) && capture.contains("│ ❯ /")
    });
    assert!(
        open.contains(PALETTE_ROW),
        "the palette never opened:\n{open}"
    );

    // Still shorter than the palette, so the overlay fills the pane at both
    // sizes and the reflow has no rows to replay the transcript into.
    const GROWN_HEIGHT: u16 = 18;
    // The palette clips to the pane, so this row is on screen only once Pluto
    // has repainted for the taller pane — which is the observable that
    // separates "tmux resized" from "the application handled it".
    const GROWN_ONLY_ROW: &str = "provider     manage providers";
    assert!(
        !open.contains(GROWN_ONLY_ROW),
        "the readiness row was already visible before the resize, so it cannot \
         establish that the resize was handled:\n{open}"
    );
    server
        .resize(80, GROWN_HEIGHT)
        .expect("resize tmux terminal");
    // `borders_balanced` is not usable here: it needs the blank line below the
    // session header to skip the wordmark, and a covering palette removes it.
    let resized = server.capture_until(Duration::from_secs(10), |capture| {
        server.pane_height() == Some(GROWN_HEIGHT)
            && capture.contains(GROWN_ONLY_ROW)
            && capture.contains(PALETTE_ROW)
    });
    // Every condition waited on is asserted: `capture_until` also returns on
    // timeout, so checking a subset accepts the rest having never held.
    assert_eq!(
        server.pane_height(),
        Some(GROWN_HEIGHT),
        "tmux never applied the resize:\n{resized}"
    );
    assert!(
        resized.contains(GROWN_ONLY_ROW) && resized.contains(PALETTE_ROW),
        "Pluto never repainted the palette for the taller pane:\n{resized}"
    );

    server.send_escape().expect("dismiss the palette");
    // The reflow is deferred while the palette covers the pane, so the settled
    // reconstruction happens after this dismissal. Gate only on the palette
    // being gone and let quiescence establish that the reconstruction finished;
    // gating on the transcript itself would wait out a wrong frame.
    let closed = server
        .capture_when_stable(Duration::from_secs(10), |capture| {
            !capture.contains(PALETTE_ROW) && capture.contains("│ ❯")
        })
        .expect("the pane never settled after the palette closed");
    assert!(
        !closed.contains(PALETTE_ROW),
        "the palette never closed:\n{closed}"
    );
    assert!(
        borders_balanced(below_session_header(&closed)),
        "the settled frame was captured mid-repaint:\n{closed}"
    );

    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&closed, unique),
            1,
            "{unique:?} was lost or duplicated by a resize under the palette:\n{closed}"
        );
    }
    assert_eq!(
        occurrences(&closed, ">_ │"),
        1,
        "the session header was lost or duplicated:\n{closed}"
    );
}

/// The SGR foreground sequence tmux reports for a theme role, e.g.
/// `38;2;149;127;184`. Read from the shipped asset rather than written as a
/// literal, so correcting a palette does not silently invalidate this test.
fn role_sequence(
    slug: &str,
    role: fn(&pluto_cli::theme::Theme) -> crossterm::style::Color,
) -> String {
    let theme_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("pluto-cli package has a workspace parent")
        .join("pluto-tui");
    let catalog = pluto_cli::theme::ThemeCatalog::load(theme_root);
    let loaded = catalog
        .resolve(pluto_cli::theme::ThemeSelection::Bundled(slug.into()))
        .unwrap_or_else(|error| panic!("bundled theme {slug} must resolve: {error}"));
    let crossterm::style::Color::Rgb { r, g, b } = role(&loaded.theme) else {
        panic!("theme assets are always 24-bit colors");
    };
    format!("38;2;{r};{g};{b}")
}

fn capture_native_history_with_escapes(server: &TmuxSession, state: &TmuxAppState) -> String {
    assert!(
        state.history_size > 0,
        "theme fixture must include native history"
    );
    let start = format!("-{}", state.history_size);
    let output = server
        .run_checked(&[
            "capture-pane",
            "-p",
            "-e",
            "-t",
            &server.pane,
            "-S",
            &start,
            "-E",
            "-1",
        ])
        .expect("capture escape-aware tmux history");
    String::from_utf8(output.stdout).expect("tmux history capture must be UTF-8")
}

/// The ordered transcript rows above the composer, read across the native
/// history boundary.
///
/// The settled pre-switch frame leaves the pane's last row unused, and the
/// reconstruction a theme switch schedules re-anchors the live block to the
/// pane bottom. That shifts one cemented row from native history onto the
/// screen without changing the transcript, so the history/screen split is the
/// wrong thing to compare across the switch; these rows are not.
fn transcript_rows_above_composer(state: &TmuxAppState) -> Vec<String> {
    let mut rows = state
        .history
        .iter()
        .chain(&state.screen)
        .map(|row| row.trim_end().to_string())
        .collect::<Vec<_>>();
    let composer_top = rows
        .iter()
        .rposition(|row| row.starts_with('╭') && row.ends_with('╮'))
        .unwrap_or_else(|| panic!("settled frame has no composer top border: {state:?}"));
    rows.truncate(composer_top);
    rows
}

/// `/theme` must recolor the transcript already in scrollback, not just the
/// live region and chrome. Cement is emit-once, so the switch only lands if
/// `ActiveRenderer::set_theme` schedules the reflow that purges and replays it.
#[test]
fn theme_switch_a_to_b_to_a_repaints_cemented_native_history() {
    if !require_tmux("tmux theme regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    // The same never-quitting fixture the resize test uses: playback must
    // outlive the switch, or the alternate screen goes with the process.
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    // Themes resolve relative to the working directory, so the workspace root
    // is not incidental here — from anywhere else the catalog is empty and
    // every switch is rejected.
    //
    // Fourteen rows banks the prompt echo. A pane tall enough to hold the whole
    // turn has no native history, and then nothing here distinguishes a repaint
    // of scrollback from a repaint of the visible rows alone.
    let server = TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 14,
            linger_after_exit: true,
        },
    )
    .expect("start isolated theme-reflow server");

    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[3])
    });
    assert!(
        started.contains(TURN_ONE[3]),
        "pluto never cemented its first turn:\n{started}"
    );

    let baseline = server
        .capture_state_when_stable(Duration::from_secs(15), |state| {
            let text = state.transcript_text();
            text.contains(TURN_ONE[3])
                && !text.contains("◇ writing")
                && state.screen.iter().any(|row| row.contains("│ ❯"))
        })
        .expect("capture settled pre-theme state");
    assert!(
        baseline.history.iter().any(|row| row.contains(TURN_ONE[0])),
        "the native-history witness is not in native history: {baseline:?}"
    );
    let baseline_transcript = transcript_rows_above_composer(&baseline);

    let before = server.capture_pane(true);
    // Observe a role owned by the cemented transcript itself. `tool_call` used
    // to appear in the status line too, which let this assertion pass without
    // proving that native history had been repainted.
    let default_palette = role_sequence("ember-dark", |theme| theme.tool_result);
    let solarized = role_sequence("solarized-dark", |theme| theme.tool_result);
    assert!(
        before.contains(&default_palette),
        "expected the default palette's tool-result color ({default_palette}) before the switch"
    );
    // The banked prompt echo is the history witness. `tool_result` paints only
    // rows this geometry keeps on screen, and the reconstruction re-anchors the
    // live block, so which rows sit in scrollback differs across the switch.
    let prompt_a = role_sequence("ember-dark", |theme| theme.prompt);
    let prompt_b = role_sequence("solarized-dark", |theme| theme.prompt);
    let before_history = capture_native_history_with_escapes(&server, &baseline);
    assert!(
        before_history.contains(&prompt_a) && !before_history.contains(&prompt_b),
        "the native-history witness is not painted with theme A:\n{before_history}"
    );

    server
        .run_checked(&[
            "send-keys",
            "-t",
            &server.pane,
            "/theme solarized-dark",
            "Enter",
            "x",
        ])
        .expect("submit the theme command and immediately start typing");

    let solarized_with_x = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            state.geometry == baseline.geometry
                && state.screen.iter().any(|row| row.contains("│ ❯ x"))
        })
        .expect("capture settled theme-B state while the typing witness is visible");
    let after = server.capture_pane(true);
    assert!(
        after.contains(&solarized),
        "the tool headline kept its old color after /theme; \
         cemented rows were never repainted:\n{after}"
    );
    assert!(
        !after.contains(&default_palette),
        "part of the transcript is still painted in the previous palette:\n{after}"
    );
    assert!(
        baseline.history.starts_with(&solarized_with_x.history),
        "theme B rewrote, dropped, or appended rows in native history:\n{:?}\n{:?}",
        baseline.history,
        solarized_with_x.history
    );
    assert_eq!(
        transcript_rows_above_composer(&solarized_with_x),
        baseline_transcript,
        "theme B changed transcript content, order, or multiplicity"
    );
    let solarized_history = capture_native_history_with_escapes(&server, &solarized_with_x);
    assert!(
        solarized_history.contains(&prompt_b) && !solarized_history.contains(&prompt_a),
        "theme B did not repaint native history consistently:\n{solarized_history}"
    );

    assert_eq!(
        occurrences(&after, HEADER_HINT),
        1,
        "session header was duplicated by input immediately after the theme switch:\n{after}"
    );

    // A repaint that loses or duplicates history is not a repaint. Compare the
    // text, which the switch must leave exactly as it was.
    let plain = server.capture();
    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&plain, unique),
            1,
            "{unique:?} was lost or duplicated by the theme repaint:\n{plain}"
        );
    }
    assert!(
        borders_balanced(below_session_header(&plain)),
        "partial border after the theme repaint:\n{plain}"
    );

    server
        .send_key("BSpace")
        .expect("clear the immediate-typing witness");
    let solarized_state = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            state.geometry == baseline.geometry
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !state.screen.iter().any(|row| row.contains("│ ❯ x"))
        })
        .expect("capture settled solarized state with an empty composer");
    assert_eq!(
        transcript_rows_above_composer(&solarized_state),
        baseline_transcript,
        "theme B changed transcript content, order, or multiplicity"
    );
    assert_reflow_composer_placement(&solarized_state, "theme B settled");

    server
        .run_checked(&[
            "send-keys",
            "-t",
            &server.pane,
            "/theme ember-dark",
            "Enter",
        ])
        .expect("switch back to the original theme");
    let returned_state = server
        .capture_state_when_stable(Duration::from_secs(10), |state| {
            state.geometry == baseline.geometry
                && state.screen.iter().any(|row| row.contains("│ ❯"))
                && !state.screen.iter().any(|row| row.contains("│ ❯ x"))
        })
        .expect("capture settled original theme state");
    let returned_theme = server.capture_pane(true);
    assert!(
        returned_theme.contains(&default_palette),
        "cemented history did not return to the original theme color:\n{returned_theme}"
    );
    assert!(
        !returned_theme.contains(&solarized),
        "some cemented history retained theme B after returning to A:\n{returned_theme}"
    );
    let returned_history = capture_native_history_with_escapes(&server, &returned_state);
    assert!(
        returned_history.contains(&prompt_a) && !returned_history.contains(&prompt_b),
        "native history did not return to theme A:\n{returned_history}"
    );
    assert_eq!(
        transcript_rows_above_composer(&returned_state),
        baseline_transcript,
        "theme A→B→A changed transcript content, order, or multiplicity"
    );
    // Both sides of this comparison are reconstructions, so it is exact:
    // returning to theme A must reproduce theme B's native history split,
    // visible placement, and cursor, not merely the same transcript.
    assert_eq!(
        returned_state, solarized_state,
        "theme A→B→A changed native history, placement, or cursor"
    );
}

/// Selecting `/model` closes a multi-row palette and surfaces an engine
/// rejection. Those former palette rows must be cleared rather than left as a
/// blank band before the composer.
#[test]
fn model_switch_closes_the_palette_without_a_blank_band() {
    if !require_tmux("tmux model-switch regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    // A fixture of its own, identical to `resize-reflow` except that the turn
    // is held open. What this test proves — that the rejection notice owns
    // exactly one separator before the live transcript — only exists while the
    // assistant stream is live: the notice cements *above* the live region,
    // and that is what puts the transcript beneath it. `resize-reflow` calls
    // `turn_complete` 200ms after its last chunk, so the send raced completion
    // and the markdown cemented out from under the assertion. Widening the
    // window there would have retimed the three other tests sharing it.
    let fixture = package.join("fixtures/model-switch.jsonl");
    let server = start_playback(workspace, binary, &fixture);
    // The subject of this test is a *rejected* switch, and mock playback builds
    // no provider registry, so the rejection reads "invalid agent configuration:
    // unknown provider for model …". Declared, because the harness otherwise
    // treats that phrase as Pluto having failed — which is the point of the
    // check everywhere else.
    server.permit_failure("invalid agent configuration");
    server.permit_failure("unknown provider");
    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[2])
    });
    assert!(
        started.contains(TURN_ONE[2]),
        "pluto did not start:\n{started}"
    );

    server
        .run_checked(&[
            "send-keys",
            "-t",
            &server.pane,
            "/model mock/alternate",
            "Enter",
        ])
        .expect("type model command");
    // Wait for the whole shape the assertions below measure, not just for the
    // notice. The transcript line is already on screen from turn one, so the
    // condition is that it appears *again* beneath the rejection — which is
    // still streaming when the notice lands. Polling on the notice alone left
    // the assertions racing the stream.
    let rejection = "Model switch to mock/alternate rejected:";
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        let lines = capture.lines().collect::<Vec<_>>();
        lines
            .iter()
            .position(|line| line.contains(rejection))
            .is_some_and(|update| {
                lines[update + 1..]
                    .iter()
                    .any(|line| line.contains(TURN_ONE[2]))
            })
    });
    let lines = capture.lines().collect::<Vec<_>>();
    let update = lines
        .iter()
        .position(|line| line.contains(rejection))
        .expect("model-switch rejection was not rendered");
    let following = lines[update + 1..]
        .iter()
        .position(|line| line.contains("The UI is driven by a value-based screen model"))
        .map(|offset| update + 1 + offset)
        .expect("streaming transcript was not rendered after model-switch rejection");
    assert_eq!(
        following,
        update + 3,
        "the rejection notice owns exactly one separator before the live transcript:\n{capture}"
    );
    assert!(lines[update + 2].trim().is_empty());
}
