//! Compares `VirtualTerminal` with tmux using bytes from the production encoder.
//!
//! Scope is limited to three scroll-region shapes used by row accounting; this
//! is not Phase 1's full command-by-cursor conformance matrix. Only tmux 3.6b is
//! measured; other terminal emulators remain unverified.

mod support;

use pluto_tui::backend::{Backend, ClearMode, CrosstermBackend, TerminalCommand};
use pluto_tui::render::{Region, RenderLine};
use pluto_tui::term::VirtualTerminal;
use support::{TmuxProbe, require_tmux};

// Semantic operations fed to both terminals in one measurement.
struct Sequence {
    name: &'static str,
    height: u16,
    ops: Vec<Op>,
}

// Text goes through `Backend::write` so the production encoder builds the bytes.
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
fn model(sequence: &Sequence) -> (Vec<String>, Vec<String>) {
    let mut terminal = VirtualTerminal::new(40, sequence.height);
    for op in &sequence.ops {
        match op {
            Op::Command(command) => terminal.command(command.clone()).expect("model command"),
            Op::Write(text) => terminal
                .write(&RenderLine::new(Region::Cement, *text))
                .expect("model line"),
        }
    }
    (
        terminal
            .scrollback_lines()
            .iter()
            .map(|row| row.trim_end().to_string())
            .collect(),
        terminal
            .visible_lines()
            .iter()
            .map(|row| row.trim_end().to_string())
            .collect(),
    )
}

// Compare ordered history and visible rows after both terminals receive a sequence.
fn measure(sequence: &Sequence) {
    let (model_history, model_screen) = model(sequence);
    let probe = TmuxProbe::start(40, sequence.height).expect("tmux probe");
    probe.feed(&encode(&sequence.ops)).expect("feed the pane");
    let (tmux_history, tmux_screen) = probe.state().expect("read the pane");

    assert_eq!(
        model_history, tmux_history,
        "{}: ordered history differs\n model={model_history:?}\n tmux ={tmux_history:?}",
        sequence.name
    );
    assert_eq!(
        model_screen, tmux_screen,
        "{}: visible rows differ\n model={model_screen:?}\n tmux ={tmux_screen:?}",
        sequence.name
    );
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
        name: "region [0,5) on a five-row pane, scrolled once",
        height: 5,
        ops,
    });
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
        name: "region [0,6) on a three-row pane, scrolled once",
        height: 3,
        ops,
    });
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
        name: "region [1,4) on a four-row pane, scrolled once",
        height: 4,
        ops,
    });
}
