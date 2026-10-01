//! Compares `VirtualTerminal` with tmux using bytes from the production encoder.
//!
//! Covers the driver's terminal-command variants, representative cursor
//! positions, persistent sequences, and a production frame-driver boundary
//! case. This is not a general VT conformance suite. Only tmux 3.6b is measured;
//! other terminal emulators remain unverified.

mod support;

use std::collections::BTreeSet;

use pluto_tui::backend::{Backend, ClearMode, CrosstermBackend, TerminalCommand};
use pluto_tui::driver::FrameDriver;
use pluto_tui::frame::EmissionState;
use pluto_tui::geometry::{Position, Size};
use pluto_tui::render::{Region, RenderFrame, RenderLine, ReplayScope};
use pluto_tui::term::VirtualTerminal;
use support::{TmuxProbe, require_tmux};

// Semantic operations fed to both terminals in one measurement.
#[derive(Debug)]
struct Sequence {
    name: String,
    width: u16,
    height: u16,
    ops: Vec<Op>,
}

// Text goes through `Backend::write` so the production encoder builds the bytes.
#[derive(Debug)]
enum Op {
    Command(TerminalCommand),
    Write(&'static str),
}

// Keep the writer handle so encoded bytes can be read without a framework accessor.
#[derive(Clone, Default)]
struct SharedBytes(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for SharedBytes {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Use the production encoder so the bytes sent to tmux are not re-derived here.
fn encode(ops: &[Op]) -> Vec<u8> {
    let bytes = SharedBytes::default();
    let mut backend = CrosstermBackend::with_writer(bytes.clone());
    for op in ops {
        match op {
            Op::Command(command) => backend.command(command.clone()).expect("encode command"),
            Op::Write(text) => backend
                .write(&RenderLine::new(Region::Cement, *text))
                .expect("encode line"),
        }
    }
    Backend::flush(&mut backend).expect("flush");
    bytes.0.borrow().clone()
}

// Apply the same semantic sequence to the in-memory model.
fn model(sequence: &Sequence) -> (Vec<String>, Vec<String>, (u16, u16), bool) {
    let mut terminal = VirtualTerminal::new(sequence.width, sequence.height);
    for op in &sequence.ops {
        match op {
            Op::Command(command) => terminal.command(command.clone()).expect("model command"),
            Op::Write(text) => terminal
                .write(&RenderLine::new(Region::Cement, *text))
                .expect("model line"),
        }
    }
    (
        terminal.scrollback_lines(),
        terminal.visible_lines(),
        terminal.cursor(),
        !terminal.cursor_hidden(),
    )
}

// Compare ordered history and visible rows after both terminals receive a sequence.
fn measure(sequence: &Sequence) -> Result<(), String> {
    let (model_history, model_screen, model_cursor, model_cursor_visible) = model(sequence);
    let mut probe = TmuxProbe::start(sequence.width, sequence.height)?;
    probe.feed(&encode(&sequence.ops))?;
    let tmux_state = probe.state()?;
    let context = format!(
        "{}\n sequence={sequence:?}\n {}\n tmux_state={tmux_state:?}",
        sequence.name,
        probe.diagnostics()?
    );

    let mut differences = Vec::new();
    if let Some(difference) = first_row_difference("history", &model_history, &tmux_state.history) {
        differences.push(difference);
    }
    if let Some(difference) = first_row_difference("screen", &model_screen, &tmux_state.screen) {
        differences.push(difference);
    }
    if model_history.len() != tmux_state.history_size {
        differences.push(format!(
            "history_size: model={}, tmux={}",
            model_history.len(),
            tmux_state.history_size
        ));
    }
    if model_cursor != tmux_state.cursor {
        differences.push(format!(
            "cursor: model={model_cursor:?}, tmux={:?}",
            tmux_state.cursor
        ));
    }
    if model_cursor_visible != tmux_state.cursor_visible {
        differences.push(format!(
            "cursor_visible: model={model_cursor_visible}, tmux={}",
            tmux_state.cursor_visible
        ));
    }
    if differences.is_empty() {
        Ok(())
    } else {
        Err(format!("{context}\n {}", differences.join("\n ")))
    }
}

fn first_row_difference(label: &str, expected: &[String], actual: &[String]) -> Option<String> {
    expected
        .iter()
        .zip(actual)
        .enumerate()
        .find(|(_, (left, right))| left != right)
        .map(|(index, (left, right))| format!("{label}[{index}]: model={left:?}, tmux={right:?}"))
        .or_else(|| {
            (expected.len() != actual.len()).then(|| {
                format!(
                    "{label}.len: model={}, tmux={}",
                    expected.len(),
                    actual.len()
                )
            })
        })
}

// Identifiers make the row displaced by each scroll observable.
fn fill(rows: u16) -> Vec<Op> {
    let mut ops = Vec::new();
    for row in 0..rows {
        ops.push(Op::Command(TerminalCommand::MoveTo { column: 0, row }));
        ops.push(Op::Command(TerminalCommand::Clear(ClearMode::CurrentLine)));
        ops.push(Op::Write(match row {
            0 => "r0",
            1 => "r1",
            2 => "r2",
            3 => "r3",
            4 => "r4",
            _ => "rN",
        }));
    }
    ops
}

#[derive(Clone, Copy)]
struct CursorCase {
    name: &'static str,
    column: u16,
    row: u16,
    region: Option<(u16, u16)>,
}

const CURSOR_CASES: [CursorCase; 7] = [
    CursorCase {
        name: "home",
        column: 0,
        row: 0,
        region: None,
    },
    CursorCase {
        name: "top-row-nonzero-column",
        column: 3,
        row: 0,
        region: None,
    },
    CursorCase {
        name: "mid-screen",
        column: 5,
        row: 2,
        region: None,
    },
    CursorCase {
        name: "last-row",
        column: 2,
        row: 4,
        region: None,
    },
    CursorCase {
        name: "scroll-region-top",
        column: 4,
        row: 1,
        region: Some((1, 4)),
    },
    CursorCase {
        name: "inside-scroll-region",
        column: 4,
        row: 2,
        region: Some((1, 4)),
    },
    CursorCase {
        name: "outside-scroll-region",
        column: 4,
        row: 0,
        region: Some((1, 4)),
    },
];

fn command_name(command: &TerminalCommand) -> &'static str {
    match command {
        TerminalCommand::BeginSynchronizedUpdate => "BeginSynchronizedUpdate",
        TerminalCommand::EndSynchronizedUpdate => "EndSynchronizedUpdate",
        TerminalCommand::HideCursor => "HideCursor",
        TerminalCommand::ShowCursor => "ShowCursor",
        TerminalCommand::MoveTo { .. } => "MoveTo",
        TerminalCommand::MoveUp(_) => "MoveUp",
        TerminalCommand::MoveToColumn(_) => "MoveToColumn",
        TerminalCommand::NewLine => "NewLine",
        TerminalCommand::SetScrollRegion { .. } => "SetScrollRegion",
        TerminalCommand::ResetScrollRegion => "ResetScrollRegion",
        TerminalCommand::ClearVisible => "ClearVisible",
        TerminalCommand::ClearVisibleAndScrollback => "ClearVisibleAndScrollback",
        TerminalCommand::Clear(ClearMode::FromCursorDown) => "Clear.FromCursorDown",
        TerminalCommand::Clear(ClearMode::CurrentLine) => "Clear.CurrentLine",
    }
}

fn command_variants() -> Vec<TerminalCommand> {
    vec![
        TerminalCommand::BeginSynchronizedUpdate,
        TerminalCommand::EndSynchronizedUpdate,
        TerminalCommand::HideCursor,
        TerminalCommand::ShowCursor,
        TerminalCommand::MoveTo { column: 6, row: 3 },
        TerminalCommand::MoveUp(1),
        TerminalCommand::MoveToColumn(7),
        TerminalCommand::NewLine,
        TerminalCommand::SetScrollRegion { top: 1, bottom: 4 },
        TerminalCommand::ResetScrollRegion,
        TerminalCommand::ClearVisible,
        TerminalCommand::ClearVisibleAndScrollback,
        TerminalCommand::Clear(ClearMode::FromCursorDown),
        TerminalCommand::Clear(ClearMode::CurrentLine),
    ]
}

fn command_matrix() -> Vec<Sequence> {
    let mut cases = Vec::new();
    for command in command_variants() {
        let command_name = command_name(&command);
        for position in CURSOR_CASES {
            let mut ops = fill(5);
            if command == TerminalCommand::ClearVisibleAndScrollback {
                ops.extend([
                    Op::Command(TerminalCommand::SetScrollRegion { top: 0, bottom: 5 }),
                    Op::Command(TerminalCommand::MoveTo { column: 0, row: 4 }),
                    Op::Command(TerminalCommand::NewLine),
                    Op::Command(TerminalCommand::ResetScrollRegion),
                ]);
            }
            if command == TerminalCommand::ResetScrollRegion && position.region.is_none() {
                ops.push(Op::Command(TerminalCommand::SetScrollRegion {
                    top: 1,
                    bottom: 4,
                }));
            }
            if command == TerminalCommand::ShowCursor {
                ops.push(Op::Command(TerminalCommand::HideCursor));
            }
            if command == TerminalCommand::EndSynchronizedUpdate {
                ops.push(Op::Command(TerminalCommand::BeginSynchronizedUpdate));
            }
            if let Some((top, bottom)) = position.region {
                ops.push(Op::Command(TerminalCommand::SetScrollRegion {
                    top,
                    bottom,
                }));
            }
            ops.push(Op::Command(TerminalCommand::MoveTo {
                column: position.column,
                row: position.row,
            }));
            ops.push(Op::Command(command.clone()));
            match command {
                TerminalCommand::BeginSynchronizedUpdate => ops.extend([
                    Op::Write("q"),
                    Op::Command(TerminalCommand::EndSynchronizedUpdate),
                ]),
                TerminalCommand::EndSynchronizedUpdate
                | TerminalCommand::MoveTo { .. }
                | TerminalCommand::MoveUp(_)
                | TerminalCommand::MoveToColumn(_)
                | TerminalCommand::Clear(ClearMode::CurrentLine) => ops.push(Op::Write("q")),
                TerminalCommand::SetScrollRegion { .. } => ops.extend([
                    Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
                    Op::Command(TerminalCommand::NewLine),
                ]),
                TerminalCommand::ResetScrollRegion => ops.extend([
                    Op::Command(TerminalCommand::MoveTo { column: 0, row: 4 }),
                    Op::Command(TerminalCommand::NewLine),
                ]),
                TerminalCommand::HideCursor
                | TerminalCommand::ShowCursor
                | TerminalCommand::NewLine
                | TerminalCommand::ClearVisible
                | TerminalCommand::ClearVisibleAndScrollback
                | TerminalCommand::Clear(ClearMode::FromCursorDown) => {}
            }
            cases.push(Sequence {
                name: format!("{command_name} at {}", position.name),
                width: 12,
                height: 5,
                ops,
            });
        }
    }
    cases
}

fn assert_sequences_match(cases: &[Sequence]) {
    let differences = cases
        .iter()
        .filter_map(|sequence| measure(sequence).err())
        .collect::<Vec<_>>();
    assert!(
        differences.is_empty(),
        "{} of {} tmux conformance cases diverged:\n{}",
        differences.len(),
        cases.len(),
        differences.join("\n\n")
    );
}

#[test]
fn a_region_ending_at_the_pane_bottom_moves_its_top_row_into_history() {
    if !require_tmux("a_region_ending_at_the_pane_bottom_moves_its_top_row_into_history") {
        return;
    }
    let mut ops = fill(5);
    ops.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 0, bottom: 5 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 4 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::ResetScrollRegion),
    ]);
    measure(&Sequence {
        name: "region [0,5) on a five-row pane, scrolled once".into(),
        width: 40,
        height: 5,
        ops,
    })
    .unwrap();
}

#[test]
fn a_region_reaching_past_the_pane_bottom_agrees_with_the_model() {
    if !require_tmux("a_region_reaching_past_the_pane_bottom_agrees_with_the_model") {
        return;
    }
    let mut ops = fill(3);
    ops.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 0, bottom: 6 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 2 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::ResetScrollRegion),
    ]);
    measure(&Sequence {
        name: "region [0,6) on a three-row pane, scrolled once".into(),
        width: 40,
        height: 3,
        ops,
    })
    .unwrap();
}

#[test]
fn a_region_starting_below_row_zero_still_banks_the_row_that_leaves_it() {
    if !require_tmux("a_region_starting_below_row_zero_still_banks_the_row_that_leaves_it") {
        return;
    }
    let mut ops = fill(4);
    ops.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 1, bottom: 4 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::ResetScrollRegion),
    ]);
    measure(&Sequence {
        name: "region [1,4) on a four-row pane, scrolled once".into(),
        width: 40,
        height: 4,
        ops,
    })
    .unwrap();
}

#[test]
fn completion_marker_preserves_nonempty_grid_history_and_cursor_state() {
    if !require_tmux("completion_marker_changes_title_without_changing_terminal_state") {
        return;
    }
    let mut probe = TmuxProbe::start(8, 4).expect("tmux probe");
    let mut ops = fill(4);
    ops.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 0, bottom: 4 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::HideCursor),
        Op::Command(TerminalCommand::MoveTo { column: 6, row: 1 }),
        Op::Write("xy"),
    ]);
    probe.feed(&encode(&ops)).expect("feed sequence and marker");
    let state = probe.state().expect("read pane after marker");

    assert_eq!(state.history, ["r0      "]);
    assert_eq!(
        state.screen,
        ["r1      ", "r2    xy", "r3      ", "        "]
    );
    assert_eq!(state.cursor, (8, 1));
    assert!(!state.cursor_visible);
    assert_eq!(state.history_size, 1);
    assert!(state.title.starts_with("pluto-probe-"));
}

#[test]
fn tmux_probe_rejects_a_second_feed_without_resetting_state() {
    if !require_tmux("tmux_probe_rejects_a_second_feed_without_resetting_state") {
        return;
    }
    let mut probe = TmuxProbe::start(8, 4).expect("tmux probe");
    probe
        .feed(&encode(&[Op::Write("sentinel")]))
        .expect("first feed");
    let before = probe.state().expect("capture after first feed");

    assert!(probe.feed(&[]).is_err());
    assert_eq!(probe.state().expect("capture after rejected feed"), before);
}

#[test]
fn empty_and_blank_history_captures_match_the_model() {
    if !require_tmux("empty_and_blank_history_captures_match_the_model") {
        return;
    }
    let probe = TmuxProbe::start(8, 4).expect("tmux probe");
    let empty = probe.state().expect("capture empty pane");
    assert!(empty.history.is_empty());
    assert_eq!(empty.history_size, 0);
    assert_eq!(empty.screen, vec!["        "; 4]);
    drop(probe);

    measure(&Sequence {
        name: "a blank row scrolls into history".into(),
        width: 8,
        height: 4,
        ops: vec![
            Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
            Op::Command(TerminalCommand::NewLine),
        ],
    })
    .unwrap();
}

#[test]
fn display_erases_match_tmux_for_empty_partial_full_and_blank_tail_screens() {
    if !require_tmux("display_erases_match_tmux_for_empty_partial_full_and_blank_tail_screens") {
        return;
    }
    let mut differences = Vec::new();
    for (clear, clear_name) in [
        (TerminalCommand::ClearVisible, "clear-visible"),
        (
            TerminalCommand::Clear(ClearMode::FromCursorDown),
            "clear-from-cursor-down",
        ),
    ] {
        for (shape, mut ops) in [
            ("empty", Vec::new()),
            ("partially-used", fill(2)),
            ("fully-used", fill(4)),
            ("blank-middle", {
                let mut ops = fill(3);
                ops.extend([
                    Op::Command(TerminalCommand::MoveTo { column: 0, row: 1 }),
                    Op::Command(TerminalCommand::Clear(ClearMode::CurrentLine)),
                ]);
                ops
            }),
            ("explicit-blank-tail", {
                let mut ops = fill(2);
                ops.extend([
                    Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
                    Op::Write("   "),
                ]);
                ops
            }),
        ] {
            ops.extend([
                Op::Command(TerminalCommand::MoveTo { column: 0, row: 0 }),
                Op::Command(clear.clone()),
            ]);
            let sequence = Sequence {
                name: format!("{clear_name}/{shape}"),
                width: 8,
                height: 4,
                ops,
            };
            if let Err(error) = measure(&sequence) {
                differences.push(error);
            }
        }
    }
    assert!(
        differences.is_empty(),
        "{} clear cases diverged:\n{}",
        differences.len(),
        differences.join("\n\n")
    );
}

#[test]
fn a_one_row_scroll_region_request_is_ignored() {
    if !require_tmux("a_one_row_scroll_region_request_is_ignored") {
        return;
    }
    let mut differences = Vec::new();
    for top in [0, 1, 3] {
        let mut ops = fill(4);
        ops.extend([
            Op::Command(TerminalCommand::SetScrollRegion {
                top,
                bottom: top + 1,
            }),
            Op::Command(TerminalCommand::MoveTo {
                column: 0,
                row: top,
            }),
            Op::Command(TerminalCommand::NewLine),
        ]);
        if let Err(error) = measure(&Sequence {
            name: format!("one-row region starting at row {top}"),
            width: 8,
            height: 4,
            ops,
        }) {
            differences.push(error);
        }
    }
    assert!(
        differences.is_empty(),
        "{} one-row scroll regions diverged:\n{}",
        differences.len(),
        differences.join("\n\n")
    );
}

#[test]
fn erased_tail_rows_do_not_reenter_history_on_a_later_display_clear() {
    if !require_tmux("erased_tail_rows_do_not_reenter_history_on_a_later_display_clear") {
        return;
    }
    let cases = [
        ("whole-line", 0, 0, ClearMode::CurrentLine),
        ("whole-tail", 0, 0, ClearMode::FromCursorDown),
        ("partial-preserves-text", 0, 1, ClearMode::FromCursorDown),
        (
            "partial-preserves-explicit-space",
            0,
            1,
            ClearMode::FromCursorDown,
        ),
        (
            "partial-preserves-untouched-prefix",
            5,
            3,
            ClearMode::FromCursorDown,
        ),
    ]
    .into_iter()
    .map(|(name, write_column, erase_column, clear)| Sequence {
        name: name.into(),
        width: 8,
        height: 4,
        ops: vec![
            Op::Command(TerminalCommand::MoveTo {
                column: write_column,
                row: 2,
            }),
            Op::Write(if name == "partial-preserves-explicit-space" {
                " X"
            } else {
                "XY"
            }),
            Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
            Op::Write("tail"),
            Op::Command(TerminalCommand::Clear(ClearMode::CurrentLine)),
            Op::Command(TerminalCommand::MoveTo {
                column: erase_column,
                row: 2,
            }),
            Op::Command(TerminalCommand::Clear(clear)),
            Op::Command(TerminalCommand::ClearVisible),
        ],
    })
    .collect::<Vec<_>>();
    assert_sequences_match(&cases);
}

#[test]
fn every_command_variant_matches_across_layout_cursor_positions() {
    if !require_tmux("every_command_variant_matches_across_layout_cursor_positions") {
        return;
    }
    let expected = [
        "BeginSynchronizedUpdate",
        "EndSynchronizedUpdate",
        "HideCursor",
        "ShowCursor",
        "MoveTo",
        "MoveUp",
        "MoveToColumn",
        "NewLine",
        "SetScrollRegion",
        "ResetScrollRegion",
        "ClearVisible",
        "ClearVisibleAndScrollback",
        "Clear.FromCursorDown",
        "Clear.CurrentLine",
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    let covered = command_variants()
        .iter()
        .map(command_name)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        covered, expected,
        "update the exhaustive command list and cases"
    );

    let cases = command_matrix();
    assert_eq!(cases.len(), expected.len() * CURSOR_CASES.len());
    assert_sequences_match(&cases);
}

#[test]
fn text_writes_match_for_ordinary_wide_combining_and_right_edge_cells() {
    if !require_tmux("text_writes_match_for_ordinary_wide_combining_and_right_edge_cells") {
        return;
    }
    assert_sequences_match(&[
        Sequence {
            name: "ordinary wide and decomposed text".into(),
            width: 10,
            height: 4,
            ops: vec![
                Op::Command(TerminalCommand::MoveTo { column: 0, row: 0 }),
                Op::Write("A界e\u{301}"),
                Op::Write("z"),
            ],
        },
        Sequence {
            name: "ordinary write reaches final column".into(),
            width: 8,
            height: 4,
            ops: vec![
                Op::Command(TerminalCommand::MoveTo { column: 7, row: 1 }),
                Op::Write("x"),
            ],
        },
        Sequence {
            name: "write after wrap-pending final column".into(),
            width: 8,
            height: 4,
            ops: vec![
                Op::Command(TerminalCommand::MoveTo { column: 7, row: 1 }),
                Op::Write("x"),
                Op::Write("y"),
            ],
        },
        Sequence {
            name: "wide write fills final two columns then wraps".into(),
            width: 8,
            height: 4,
            ops: vec![
                Op::Command(TerminalCommand::MoveTo { column: 6, row: 1 }),
                Op::Write("界"),
                Op::Write("x"),
            ],
        },
        Sequence {
            name: "wide write starting at final column".into(),
            width: 8,
            height: 4,
            ops: vec![
                Op::Command(TerminalCommand::MoveTo { column: 7, row: 1 }),
                Op::Write("界"),
            ],
        },
    ]);
}

#[test]
fn erase_write_and_margin_changes_remain_ordered_across_the_sequence() {
    if !require_tmux("erase_write_and_margin_changes_remain_ordered_across_the_sequence") {
        return;
    }
    let mut margins = fill(4);
    margins.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 1, bottom: 4 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::ResetScrollRegion),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
        Op::Command(TerminalCommand::NewLine),
    ]);
    let mut erase = fill(4);
    erase.extend([
        Op::Command(TerminalCommand::MoveTo { column: 3, row: 1 }),
        Op::Command(TerminalCommand::Clear(ClearMode::CurrentLine)),
        Op::Write("replaced"),
    ]);
    let mut movement = fill(4);
    movement.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 1, bottom: 4 }),
        Op::Command(TerminalCommand::MoveTo { column: 4, row: 3 }),
        Op::Command(TerminalCommand::MoveUp(2)),
        Op::Command(TerminalCommand::MoveToColumn(1)),
        Op::Write("moved"),
    ]);
    let mut purge = fill(4);
    purge.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 1, bottom: 3 }),
        Op::Command(TerminalCommand::ClearVisibleAndScrollback),
        Op::Write("fresh"),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
        Op::Command(TerminalCommand::NewLine),
    ]);
    assert_sequences_match(&[
        Sequence {
            name: "purge resets active partial margins before a bottom-row scroll".into(),
            width: 12,
            height: 4,
            ops: purge,
        },
        Sequence {
            name: "set reset margins then scroll both regions".into(),
            width: 12,
            height: 4,
            ops: margins,
        },
        Sequence {
            name: "erase a row then rewrite it".into(),
            width: 12,
            height: 4,
            ops: erase,
        },
        Sequence {
            name: "move the cursor then write inside margins".into(),
            width: 12,
            height: 4,
            ops: movement,
        },
    ]);
}

#[test]
fn driver_append_through_a_one_row_band_preserves_the_older_cement_row() {
    if !require_tmux("driver_append_through_a_one_row_band_preserves_the_older_cement_row") {
        return;
    }
    let size = Size::new(8, 4);
    let frame = |cement_ids: &[u64]| RenderFrame {
        lines: cement_ids
            .iter()
            .map(|id| RenderLine {
                cement_id: Some(*id),
                ..RenderLine::new(Region::Cement, format!("c{id:02}"))
            })
            .chain(
                ["a", "b", "c"]
                    .into_iter()
                    .map(|line| RenderLine::new(Region::Live, line)),
            )
            .collect(),
        cursor: None,
        viewport: size,
    };
    let first = frame(&[1]);
    let second = frame(&[1, 2]);
    let bytes = SharedBytes::default();
    let backend = CrosstermBackend::with_writer(bytes.clone());
    let mut driver = FrameDriver::with_viewport(backend, size, Position::new(0, 0));
    driver
        .render(&first, &RenderFrame::default())
        .expect("render first frame")
        .expect_drawn();
    driver
        .render(&second, &first)
        .expect("render appended frame")
        .expect_drawn();

    let mut probe = TmuxProbe::start(size.width, size.height).expect("tmux probe");
    probe.feed(&bytes.0.borrow()).expect("feed driver bytes");
    let state = probe.state().expect("read pane after driver frames");
    let context = format!(
        "driver append at one-row band\n{}\n state={state:?}",
        probe.diagnostics().expect("read tmux diagnostics")
    );
    assert_eq!(state.history, ["c01     "], "{context}");
    assert_eq!(
        state.screen,
        ["c02     ", "a       ", "b       ", "c       "],
        "{context}"
    );
    assert_eq!(state.cursor, (0, 3), "{context}");
    assert!(state.cursor_visible, "{context}");
}

#[test]
fn narrow_band_driver_transitions_preserve_history_and_repaint_borrowed_rows() {
    if !require_tmux("narrow_band_driver_transitions_preserve_history_and_repaint_borrowed_rows") {
        return;
    }
    // (cement count, volatile row count, overlay, explicit reconstruction).
    type Step = (u64, usize, bool, bool);
    struct Case {
        name: &'static str,
        height: u16,
        floor: u16,
        steps: &'static [Step],
        history: &'static [&'static str],
        screen: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "batch append",
            height: 4,
            floor: 0,
            steps: &[(1, 3, false, false), (4, 3, false, false)],
            history: &["c01", "c02", "c03"],
            screen: &["c04", "v0", "v1", "v2"],
        },
        Case {
            name: "reconstruction",
            height: 4,
            floor: 0,
            steps: &[(4, 3, false, true)],
            history: &["c01", "c02", "c03"],
            screen: &["c04", "v0", "v1", "v2"],
        },
        Case {
            name: "live growth",
            height: 4,
            floor: 0,
            steps: &[(1, 3, false, false), (1, 4, false, false)],
            history: &["c01"],
            screen: &["v0", "v1", "v2", "v3"],
        },
        Case {
            name: "overlay covers shell",
            height: 4,
            floor: 1,
            steps: &[(0, 3, false, false), (0, 4, true, false)],
            history: &["shell"],
            screen: &["v0", "v1", "v2", "v3"],
        },
        Case {
            name: "overlay append lifts shell",
            height: 4,
            floor: 1,
            steps: &[(0, 3, false, false), (1, 3, true, false)],
            history: &["shell"],
            screen: &["c01", "v0", "v1", "v2"],
        },
        Case {
            name: "overlay close evicts shell",
            height: 4,
            floor: 1,
            steps: &[
                (0, 1, false, false),
                (0, 3, true, false),
                (1, 3, false, false),
            ],
            history: &["shell"],
            screen: &["c01", "v0", "v1", "v2"],
        },
        Case {
            name: "two-row pane",
            height: 2,
            floor: 0,
            steps: &[(1, 1, false, false), (4, 1, false, false)],
            history: &["c01", "c02", "c03"],
            screen: &["c04", "v0"],
        },
        Case {
            name: "one-row pane",
            height: 1,
            floor: 0,
            steps: &[(1, 1, false, false), (4, 1, false, false)],
            history: &["c01", "c02", "c03", "c04"],
            screen: &["v0"],
        },
    ];
    for Case {
        name,
        height,
        floor,
        steps,
        history,
        screen,
    } in cases
    {
        let size = Size::new(8, height);
        let bytes = SharedBytes::default();
        let mut backend = CrosstermBackend::with_writer(bytes.clone());
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        if floor > 0 {
            for target in [
                &mut backend as &mut dyn Backend<Error = std::io::Error>,
                &mut terminal,
            ] {
                target
                    .write(&RenderLine::new(Region::Cement, "shell"))
                    .unwrap();
                target
                    .command(TerminalCommand::MoveTo {
                        column: 0,
                        row: floor,
                    })
                    .unwrap();
            }
        }
        let mut encoded = FrameDriver::with_viewport(backend, size, Position::new(0, floor));
        let mut modeled = FrameDriver::with_viewport(terminal, size, Position::new(0, floor));
        let mut previous = RenderFrame::default();
        for &(cement, live, overlay, replay) in steps {
            let frame = RenderFrame {
                lines: (1..=cement)
                    .map(|id| RenderLine {
                        cement_id: Some(id),
                        ..RenderLine::new(Region::Cement, format!("c{id:02}"))
                    })
                    .chain((0..live).map(|row| {
                        RenderLine::new(
                            if overlay {
                                Region::Palette
                            } else {
                                Region::Live
                            },
                            format!("v{row}"),
                        )
                    }))
                    .collect(),
                cursor: None,
                viewport: size,
            };
            if replay {
                encoded
                    .render_reflow_with_emission(
                        &frame,
                        EmissionState::default(),
                        ReplayScope::Complete,
                    )
                    .unwrap();
                modeled
                    .render_reflow_with_emission(
                        &frame,
                        EmissionState::default(),
                        ReplayScope::Complete,
                    )
                    .unwrap();
            } else {
                encoded.render(&frame, &previous).unwrap().expect_drawn();
                modeled.render(&frame, &previous).unwrap().expect_drawn();
            }
            previous = frame;
        }
        let padded = |rows: &[&str]| {
            rows.iter()
                .map(|row| format!("{row:8}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            modeled.backend().scrollback_lines(),
            padded(history),
            "{name}: model history"
        );
        assert_eq!(
            modeled.backend().visible_lines(),
            padded(screen),
            "{name}: model screen"
        );
        let mut probe = TmuxProbe::start(size.width, size.height).unwrap();
        probe.feed(&bytes.0.borrow()).unwrap();
        let state = probe.state().unwrap();
        assert_eq!(state.history, padded(history), "{name}: tmux history");
        assert_eq!(state.screen, padded(screen), "{name}: tmux screen");
        assert_eq!(state.cursor, modeled.backend().cursor(), "{name}: cursor");
        assert!(state.cursor_visible, "{name}: cursor visibility");
    }
}
