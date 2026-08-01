//! Terminal operations and their production/test sinks.

use std::io::{BufWriter, Result, Stdout, Write, stdout};

use crossterm::{cursor, queue, terminal};
#[cfg(test)]
use unicode_width::UnicodeWidthChar;

use crate::ui::view::Frame;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermOp {
    HideCursor,
    ShowCursor,
    MoveUp(u16),
    MoveToColumn(u16),
    ClearFromCursorDown,
    Write(String),
}

pub trait TermSink {
    fn exec(&mut self, op: &TermOp) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

pub struct StdoutSink {
    out: BufWriter<Stdout>,
}

impl StdoutSink {
    pub fn new() -> Self {
        Self {
            out: BufWriter::new(stdout()),
        }
    }
}

impl Default for StdoutSink {
    fn default() -> Self {
        Self::new()
    }
}

impl TermSink for StdoutSink {
    fn exec(&mut self, op: &TermOp) -> Result<()> {
        match op {
            TermOp::HideCursor => queue!(self.out, cursor::Hide),
            TermOp::ShowCursor => queue!(self.out, cursor::Show),
            TermOp::MoveUp(rows) => queue!(self.out, cursor::MoveUp(*rows)),
            TermOp::MoveToColumn(column) => queue!(self.out, cursor::MoveToColumn(*column)),
            TermOp::ClearFromCursorDown => {
                queue!(
                    self.out,
                    terminal::Clear(terminal::ClearType::FromCursorDown)
                )
            }
            TermOp::Write(text) => write!(self.out, "{text}"),
        }
    }

    fn flush(&mut self) -> Result<()> {
        self.out.flush()
    }
}

/// Compute the terminal ops that turn `prev` into `next` in main-buffer mode.
///
/// # Protocol invariant (why the rewind is correct)
///
/// Each frame leaves the visible cursor resting at the input caret. The very
/// next frame must therefore first move the cursor *back* to the start of the
/// live region it is about to redraw, then clear from there down and rewrite.
/// That rewind distance is `live_height - 1 - prev.caret.rows_up`, where both
/// operands derive from `prev`'s single flat line list (see `Frame::new`). The
/// two files share one source of truth, so they cannot drift and cause
/// off-by-ones that wipe or duplicate transcript lines. This round-trip via
/// `prev.caret` is a deliberate trade-off (the visible cursor must park at the
/// caret) — the determinism comes from the single source of truth plus the
/// invariant property tests, not from trying to avoid the round-trip.
///
/// Cemented rows are emitted once (their `cement_id` > `emitted_cement`) and
/// scroll naturally into the terminal's scrollback. The live (non-Cement)
/// tail is redrawn every frame, so the transcript scrolls like Claude/Codex
/// while the prompt stays pinned at the bottom. Returns the new `emitted_cement`
/// watermark.
pub fn repaint(prev: &Frame, next: &Frame, emitted_cement: u64) -> (Vec<TermOp>, u64) {
    use crate::ui::view::Region;
    let mut ops = vec![TermOp::HideCursor, TermOp::MoveToColumn(0)];

    // Rewind: back to the first live line of the region we're about to redraw.
    let rewind = match prev.caret {
        Some(caret) => prev
            .live_height
            .saturating_sub(1)
            .saturating_sub(caret.rows_up as usize) as u16,
        // Defensive: no caret (first frame) → rewind to the body start.
        None => prev.live_height.saturating_sub(1) as u16,
    };
    if rewind > 0 {
        ops.push(TermOp::MoveUp(rewind));
    }
    ops.push(TermOp::ClearFromCursorDown);

    let mut body = String::new();
    let mut wrote_line = false;
    for line in &next.lines {
        let text = match line.region {
            Region::Cement => {
                let id = line.cement_id.unwrap_or(0);
                if id <= emitted_cement {
                    continue;
                }
                line.text.as_str()
            }
            _ => line.text.as_str(),
        };
        if wrote_line {
            body.push_str("\r\n");
        }
        body.push_str(text);
        wrote_line = true;
    }
    if wrote_line {
        ops.push(TermOp::Write(body));
    }

    // Park the visible cursor at the input caret.
    if let Some(caret) = next.caret {
        if caret.rows_up > 0 {
            ops.push(TermOp::MoveUp(caret.rows_up));
        }
        ops.push(TermOp::MoveToColumn(caret.col));
    }
    ops.push(TermOp::ShowCursor);

    let emitted = next
        .lines
        .iter()
        .filter_map(|line| line.cement_id)
        .max()
        .unwrap_or(emitted_cement);
    (ops, emitted)
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct VirtualTerminal {
    width: u16,
    height: u16,
    cursor: (u16, u16),
    screen: Vec<Vec<char>>,
    scrollback: Vec<Vec<char>>,
    cursor_hidden: bool,
}

/// Readable text of one cell row. Matches real-terminal semantics: a
/// double-width character occupies two cells, and the trailing (continuation)
/// cell is part of that character — it is never emitted as its own blank. So
/// we append the wide char once and skip its continuation cell.
#[cfg(test)]
fn row_to_text(row: &[char]) -> String {
    let mut out = String::with_capacity(row.len());
    let mut i = 0;
    while i < row.len() {
        let c = row[i];
        let width = UnicodeWidthChar::width(c).unwrap_or(0);
        out.push(c);
        i += width.max(1);
    }
    out
}

#[cfg(test)]
impl VirtualTerminal {
    pub fn new(width: u16, height: u16) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            width,
            height,
            cursor: (0, 0),
            screen: vec![vec![' '; width as usize]; height as usize],
            scrollback: Vec::new(),
            cursor_hidden: false,
        }
    }

    pub fn visible_lines(&self) -> Vec<String> {
        self.screen.iter().map(|row| row_to_text(row)).collect()
    }

    pub fn scrollback_lines(&self) -> Vec<String> {
        self.scrollback.iter().map(|row| row_to_text(row)).collect()
    }

    /// (column, row) of the virtual cursor.
    pub fn cursor(&self) -> (u16, u16) {
        self.cursor
    }

    fn newline(&mut self) {
        self.cursor.0 = 0;
        self.cursor.1 = self.cursor.1.saturating_add(1);
        if self.cursor.1 >= self.height {
            let first = self.screen.remove(0);
            self.scrollback.push(first);
            self.screen.push(vec![' '; self.width as usize]);
            self.cursor.1 = self.height - 1;
        }
    }

    fn write_text(&mut self, text: &str) {
        let mut chars = text.chars();
        while let Some(character) = chars.next() {
            if character == '\x1b' {
                if chars.next() == Some('[') {
                    for control in chars.by_ref() {
                        if ('@'..='~').contains(&control) {
                            break;
                        }
                    }
                }
                continue;
            }
            match character {
                '\r' => self.cursor.0 = 0,
                '\n' => self.newline(),
                _ => {
                    let character_width = UnicodeWidthChar::width(character).unwrap_or(0) as u16;
                    if self.cursor.0 >= self.width
                        || (character_width > 0
                            && self.cursor.0 > 0
                            && self.cursor.0.saturating_add(character_width) > self.width)
                    {
                        self.newline();
                    }
                    self.screen[self.cursor.1 as usize][self.cursor.0 as usize] = character;
                    for offset in 1..character_width {
                        let column = self.cursor.0 + offset;
                        if column < self.width {
                            self.screen[self.cursor.1 as usize][column as usize] = ' ';
                        }
                    }
                    self.cursor.0 = self.cursor.0.saturating_add(character_width.max(1));
                    if self.cursor.0 >= self.width {
                        self.cursor.0 = self.width;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
impl TermSink for VirtualTerminal {
    fn exec(&mut self, op: &TermOp) -> Result<()> {
        match op {
            TermOp::HideCursor => self.cursor_hidden = true,
            TermOp::ShowCursor => self.cursor_hidden = false,
            TermOp::MoveUp(rows) => self.cursor.1 = self.cursor.1.saturating_sub(*rows),
            TermOp::MoveToColumn(column) => self.cursor.0 = (*column).min(self.width - 1),
            TermOp::ClearFromCursorDown => {
                for cell in &mut self.screen[self.cursor.1 as usize][self.cursor.0 as usize..] {
                    *cell = ' ';
                }
                for row in self.screen.iter_mut().skip(self.cursor.1 as usize + 1) {
                    row.fill(' ');
                }
            }
            TermOp::Write(text) => self.write_text(text),
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{TermOp, TermSink, VirtualTerminal, repaint};
    use crate::ui::view::{Frame, Line, Region};

    #[test]
    fn only_unemitted_cement_is_written_once() {
        let cement = |id: u64, text: &str| Line::new(Region::Cement, text.to_string(), Some(id));
        let previous = Frame {
            lines: vec![cement(1, "old")],
            live_height: 0,
            ..Frame::default()
        };
        let next = Frame {
            lines: vec![cement(1, "old"), cement(2, "new")],
            live_height: 0,
            ..Frame::default()
        };
        let (ops, emitted) = repaint(&previous, &next, 1);
        assert_eq!(emitted, 2);
        // New cement (id 2) is written, existing (id 1) is not re-emitted.
        assert!(
            ops.iter()
                .any(|op| matches!(op, TermOp::Write(w) if w.contains("new")))
        );
        assert!(
            ops.iter()
                .any(|op| matches!(op, TermOp::ClearFromCursorDown))
        );
    }

    #[test]
    fn repaint_writes_live_region_and_advances_emitted_watermark() {
        let next = Frame {
            lines: vec![Line::new(Region::Cement, "cemented".to_string(), Some(5))],
            live_height: 0,
            ..Frame::default()
        };
        let (ops, emitted) = repaint(&Frame::default(), &next, 0);
        assert_eq!(emitted, 5);
        assert!(
            ops.iter()
                .any(|op| matches!(op, TermOp::Write(w) if w.contains("cemented")))
        );
    }

    #[test]
    fn caret_rewind_moves_up_the_right_amount() {
        // prev has a 5-line live body with the caret 2 rows up from the bottom
        // → rewind must be live_height - 1 - 2 = 2.
        let caret = crate::ui::view::Caret { rows_up: 2, col: 6 };
        let previous = Frame {
            lines: vec![
                Line::new(Region::Live, "r".into(), None),
                Line::new(Region::Live, "inputtop".into(), None),
                Line::new(Region::InputChrome, "┤".into(), None),
                Line::new(Region::InputContent, "│ > ".into(), None),
                Line::new(Region::Status, "s".into(), None),
            ],
            live_height: 5,
            caret: Some(caret),
            ..Frame::default()
        };
        let next = Frame {
            lines: vec![
                Line::new(Region::Status, "s2".into(), None),
                Line::new(Region::InputChrome, "┤".into(), None),
                Line::new(Region::InputContent, "│ > a".into(), None),
            ],
            live_height: 3,
            ..Frame::default()
        };
        let (ops, _) = repaint(&previous, &next, 0);
        // rewind = 5 - 1 - 2 = 2 → MoveUp(2) must be issued before the write.
        let move_up_idx = ops.iter().position(|op| matches!(op, TermOp::MoveUp(2)));
        let clear_idx = ops
            .iter()
            .position(|op| matches!(op, TermOp::ClearFromCursorDown));
        let write_idx = ops.iter().position(|op| matches!(op, TermOp::Write(_)));
        assert!(move_up_idx.is_some());
        assert!(clear_idx.is_some() && write_idx.is_some());
        assert!(move_up_idx.unwrap() < clear_idx.unwrap());
        assert!(clear_idx.unwrap() < write_idx.unwrap());
    }

    #[test]
    fn virtual_terminal_clears_old_live_rows() {
        let mut terminal = VirtualTerminal::new(10, 4);
        terminal
            .exec(&TermOp::Write("old\r\nsecond".to_string()))
            .unwrap();
        terminal
            .exec(&TermOp::MoveToColumn(0))
            .and_then(|_| terminal.exec(&TermOp::MoveUp(1)))
            .and_then(|_| terminal.exec(&TermOp::ClearFromCursorDown))
            .unwrap();

        assert_eq!(terminal.visible_lines()[0], "          ");
        assert_eq!(terminal.visible_lines()[1], "          ");
    }

    #[test]
    fn virtual_terminal_scrolls_rows_into_scrollback() {
        let mut terminal = VirtualTerminal::new(10, 2);
        terminal
            .exec(&TermOp::Write("one\r\ntwo\r\nthree".to_string()))
            .unwrap();

        assert_eq!(terminal.scrollback_lines(), vec!["one       ".to_string()]);
        assert_eq!(
            terminal.visible_lines(),
            vec!["two       ".to_string(), "three     ".to_string()]
        );
    }
}
