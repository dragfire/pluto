use pluto_tui::backend::{Backend, ClearMode, CrosstermBackend, TerminalCommand};
use pluto_tui::render::{Region, RenderLine};
use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

#[derive(Clone)]
enum Op {
    Command(TerminalCommand),
    Write(String),
}

#[derive(Clone, Default)]
struct SharedBytes(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for SharedBytes {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fill(rows: u16) -> Vec<Op> {
    let mut ops = Vec::new();
    for row in 0..rows {
        ops.push(Op::Command(TerminalCommand::MoveTo { column: 0, row }));
        ops.push(Op::Command(TerminalCommand::Clear(ClearMode::CurrentLine)));
        ops.push(Op::Write(format!("r{row}")));
    }
    ops
}

fn encode(ops: &[Op]) -> io::Result<Vec<u8>> {
    let bytes = SharedBytes::default();
    let mut backend = CrosstermBackend::with_writer(bytes.clone());
    for op in ops {
        match op {
            Op::Command(command) => backend.command(command.clone())?,
            Op::Write(text) => backend.write(&RenderLine::new(Region::Cement, text.clone()))?,
        }
    }
    backend.flush()?;
    Ok(bytes.0.borrow().clone())
}

fn add_scroll_region_cases(cases: &mut Vec<(String, u16, u16, Vec<Op>)>) {
    let mut top_zero = fill(5);
    top_zero.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 0, bottom: 5 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 4 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::ResetScrollRegion),
    ]);
    cases.push(("scroll-top0-bottom5".into(), 40, 5, top_zero));

    let mut top_one = fill(4);
    top_one.extend([
        Op::Command(TerminalCommand::SetScrollRegion { top: 1, bottom: 4 }),
        Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
        Op::Command(TerminalCommand::NewLine),
        Op::Command(TerminalCommand::ResetScrollRegion),
    ]);
    cases.push(("scroll-top1-bottom4".into(), 40, 4, top_one));
}

fn add_clear_cases(cases: &mut Vec<(String, u16, u16, Vec<Op>)>) {
    let shapes: [(&str, fn() -> Vec<Op>); 5] = [
        ("empty", || Vec::new()),
        ("partial", || fill(2)),
        ("full", || fill(4)),
        ("blank-middle", || {
            let mut ops = fill(3);
            ops.extend([
                Op::Command(TerminalCommand::MoveTo { column: 0, row: 1 }),
                Op::Command(TerminalCommand::Clear(ClearMode::CurrentLine)),
            ]);
            ops
        }),
        ("explicit-blank-tail", || {
            let mut ops = fill(2);
            ops.extend([
                Op::Command(TerminalCommand::MoveTo { column: 0, row: 3 }),
                Op::Write("   ".into()),
            ]);
            ops
        }),
    ];

    for (clear_name, clear) in [
        ("clear-visible", TerminalCommand::ClearVisible),
        (
            "clear-from-cursor-down",
            TerminalCommand::Clear(ClearMode::FromCursorDown),
        ),
    ] {
        for (shape_name, build_shape) in shapes {
            let mut ops = build_shape();
            ops.push(Op::Command(TerminalCommand::MoveTo { column: 0, row: 0 }));
            ops.push(Op::Command(clear.clone()));
            cases.push((format!("{clear_name}-{shape_name}"), 8, 4, ops));
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    add_scroll_region_cases(&mut cases);
    add_clear_cases(&mut cases);
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for (name, width, height, ops) in cases {
        let hex = encode(&ops)?
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        writeln!(stdout, "{name}\t{width}\t{height}\t{hex}")?;
    }
    stdout.flush()?;
    Ok(())
}
