//! Terminal operations and their production/test sinks.

use std::io::{BufWriter, Result, Stdout, Write, stdout};

use crossterm::{cursor, queue, terminal};
#[cfg(test)]
use unicode_width::UnicodeWidthChar;

use crate::ui::view::{Frame, HitMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermOp {
    HideCursor,
    ShowCursor,
    MoveToRow(u16),
    ClearLine,
    Write(String),
}

pub trait TermSink {
    fn exec(&mut self, op: &TermOp) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
    /// Current cursor row (0-based) in the terminal.
    fn cursor_row(&self) -> Result<u16>;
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
            TermOp::MoveToRow(row) => queue!(self.out, cursor::MoveTo(0, *row)),
            TermOp::ClearLine => queue!(self.out, terminal::Clear(terminal::ClearType::CurrentLine)),
            TermOp::Write(text) => write!(self.out, "{text}"),
        }
    }

    fn flush(&mut self) -> Result<()> {
        self.out.flush()
    }

    fn cursor_row(&self) -> Result<u16> {
        let (_, row) = cursor::position()?;
        Ok(row)
    }
}

/// Compute the terminal ops that turn `prev` into `next`, and the hit map
/// (terminal row -> tool id) for `next`'s viewport clip.
///
/// The viewport model anchors each line at a fixed terminal row and only
/// rewrites rows whose text changed (`MoveToRow` + `ClearLine` + write), so no
/// terminal scrollback is produced and the on-screen position of every line is
/// stable across frames — which is what makes mouse hit-testing deterministic.
pub fn repaint(prev: &Frame, next: &Frame, base_row: u16) -> (Vec<TermOp>, HitMap) {
    let mut ops = vec![TermOp::HideCursor];
    let len = prev.height().max(next.height());

    for row in 0..len {
        let old = prev.lines.get(row).map(|l| l.text.as_str());
        let new = next.lines.get(row).map(|l| l.text.as_str());
        if old == new {
            continue;
        }
        ops.push(TermOp::MoveToRow(base_row + row as u16));
        ops.push(TermOp::ClearLine);
        if let Some(text) = new {
            ops.push(TermOp::Write(text.to_string()));
        }
    }
    ops.push(TermOp::ShowCursor);

    let mut hits = HitMap::new();
    for (row, line) in next.lines.iter().enumerate() {
        if let Some(id) = line.tool {
            hits.insert(base_row + row as u16, id);
        }
    }
    (ops, hits)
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
        Self::with_cursor(width, height, 0)
    }

    pub fn with_cursor(width: u16, height: u16, cursor_row: u16) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            width,
            height,
            cursor: (0, cursor_row.min(height - 1)),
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

    fn clear_line(&mut self) {
        for cell in &mut self.screen[self.cursor.1 as usize] {
            *cell = ' ';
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
            TermOp::MoveToRow(row) => {
                self.cursor = (0, (*row).min(self.height - 1));
            }
            TermOp::ClearLine => self.clear_line(),
            TermOp::Write(text) => self.write_text(text),
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn cursor_row(&self) -> Result<u16> {
        Ok(self.cursor.1)
    }
}

#[cfg(test)]
mod tests {
    use super::{TermOp, TermSink, VirtualTerminal, repaint};
    use crate::ui::view::ScreenLine;

    #[test]
    fn conditional_move_to_preserves_previous_rows_not_in_next() {
        let previous = crate::ui::view::Frame {
            lines: vec![
                ScreenLine::plain("one".to_string()),
                ScreenLine::plain("two".to_string()),
                ScreenLine::plain("three".to_string()),
            ],
            cement_live: false,
        };
        let next = crate::ui::view::Frame {
            lines: vec![ScreenLine::plain("one".to_string())],
            cement_live: false,
        };
        let (ops, hits) = repaint(&previous, &next, 0);
        // Row 0 unchanged, row 1+ cleared.
        assert!(ops.iter().any(|op| matches!(op, TermOp::MoveToRow(1))));
        assert_eq!(ops.iter().filter(|o| matches!(o, TermOp::Write(_))).count(), 0);
        assert!(hits.is_empty());
    }

    #[test]
    fn write_only_changed_rows() {
        let previous = crate::ui::view::Frame {
            lines: vec![
                ScreenLine::plain("same".to_string()),
                ScreenLine::plain("old".to_string()),
            ],
            cement_live: false,
        };
        let next = crate::ui::view::Frame {
            lines: vec![
                ScreenLine::plain("same".to_string()),
                ScreenLine::plain("new".to_string()),
            ],
            cement_live: false,
        };
        let (ops, hits) = repaint(&previous, &next, 0);
        // Only row 1 is rewritten.
        assert!(!ops.iter().any(|op| matches!(op, TermOp::MoveToRow(0))));
        assert!(ops.iter().any(|op| matches!(op, TermOp::Write(w) if w == "new")));
        assert!(hits.is_empty());
    }

    #[test]
    fn repaint_emits_hit_map_for_tool_rows() {
        let next = crate::ui::view::Frame {
            lines: vec![
                ScreenLine::plain("head".to_string()),
                ScreenLine::tool("▸ ⚙ bash ls".to_string(), 42),
            ],
            cement_live: false,
        };
        let (ops, hits) = repaint(&crate::ui::view::Frame::default(), &next, 0);
        assert_eq!(hits.get(&1), Some(&42));
        assert!(ops.iter().any(|op| matches!(op, TermOp::Write(_))));
    }

    #[test]
    fn virtual_terminal_move_to_is_absolute() {
        let mut terminal = VirtualTerminal::new(20, 5);
        terminal
            .exec(&TermOp::Write("old".to_string()))
            .unwrap();
        terminal
            .exec(&TermOp::MoveToRow(3))
            .and_then(|_| terminal.exec(&TermOp::ClearLine))
            .and_then(|_| terminal.exec(&TermOp::Write("new".to_string())))
            .unwrap();
        assert_eq!(terminal.visible_lines()[0], "old                 ");
        assert_eq!(
            terminal.visible_lines()[3],
            "new                 "
        );
        assert!(terminal.scrollback_lines().is_empty());
    }
}
