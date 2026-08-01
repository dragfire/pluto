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
/// Cemented rows are emitted once (their `id` tracked via `emitted_cement`) and
/// scroll naturally into the terminal's scrollback. The bottom "live region"
/// (`rows` + `input` + `status`) is redrawn each frame by moving the cursor up
/// to the start of the previous live region and clearing from there down, so
/// the transcript scrolls like Claude/Codex while the prompt stays pinned.
/// Returns the new `emitted_cement` watermark.
pub fn repaint(prev: &Frame, next: &Frame, emitted_cement: u64) -> (Vec<TermOp>, u64) {
    let mut ops = vec![TermOp::HideCursor, TermOp::MoveToColumn(0)];

    // The previous frame left the cursor at its input caret. `Caret.row` is the
    // caret's index from the top of the live region, so moving up that many
    // brings us back to the top of the live region before we clear + redraw.
    let rewind = prev.caret.map(|c| c.row).unwrap_or(prev.height() as u16);
    if rewind > 0 {
        ops.push(TermOp::MoveUp(rewind));
    }
    ops.push(TermOp::ClearFromCursorDown);

    let mut lines = Vec::with_capacity(
        next.cement.len() + next.rows.len() + next.input.len() + next.status.len(),
    );
    lines.extend(
        next.cement
            .iter()
            .filter(|row| row.id > emitted_cement)
            .map(|row| row.text.as_str()),
    );
    lines.extend(next.rows.iter().map(String::as_str));
    lines.extend(next.input.iter().map(String::as_str));
    lines.extend(next.status.iter().map(String::as_str));

    if let Some((last, rest)) = lines.split_last() {
        let mut body = String::new();
        for line in rest {
            body.push_str(line);
            body.push_str("\r\n");
        }
        body.push_str(last);
        ops.push(TermOp::Write(body));
    }

    // Place the cursor at the input caret within the live region. After
    // writing, the cursor is at the bottom (row `height - 1`); move up to the
    // caret's row then across to its column.
    if let Some(caret) = next.caret {
        let rows_up_from_bottom = next.height().saturating_sub(1) - caret.row as usize;
        if rows_up_from_bottom > 0 {
            ops.push(TermOp::MoveUp(rows_up_from_bottom as u16));
        }
        ops.push(TermOp::MoveToColumn(caret.col));
    }
    ops.push(TermOp::ShowCursor);

    let emitted = next
        .cement
        .iter()
        .map(|row| row.id)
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
        self.screen.iter().map(|row| row.iter().collect()).collect()
    }

    pub fn scrollback_lines(&self) -> Vec<String> {
        self.scrollback
            .iter()
            .map(|row| row.iter().collect())
            .collect()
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
    use crate::ui::view::{CementRow, Frame};

    #[test]
    fn only_unemitted_cement_is_written_once() {
        let previous = Frame {
            cement: vec![CementRow {
                id: 1,
                text: "old".to_string(),
            }],
            height: 2,
            ..Frame::default()
        };
        let next = Frame {
            cement: vec![
                CementRow {
                    id: 1,
                    text: "old".to_string(),
                },
                CementRow {
                    id: 2,
                    text: "new".to_string(),
                },
            ],
            height: 2,
            ..Frame::default()
        };
        let (ops, emitted) = repaint(&previous, &next, 1);
        assert_eq!(emitted, 2);
        // New cement (id 2) is written, existing (id 1) is not re-emitted.
        assert!(ops.iter().any(|op| matches!(op, TermOp::Write(w) if w.contains("new"))));
        assert!(ops.iter().any(|op| matches!(op, TermOp::MoveUp(_))));
        assert!(ops.iter().any(|op| matches!(op, TermOp::ClearFromCursorDown)));
    }

    #[test]
    fn repaint_writes_live_region_and_advances_emitted_watermark() {
        let next = Frame {
            cement: vec![CementRow {
                id: 5,
                text: "cemented".to_string(),
            }],
            height: 0,
            ..Frame::default()
        };
        let (ops, emitted) = repaint(&Frame::default(), &next, 0);
        assert_eq!(emitted, 5);
        assert!(ops.iter().any(|op| matches!(op, TermOp::Write(w) if w.contains("cemented"))));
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

