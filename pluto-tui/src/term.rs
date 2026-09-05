//! Terminal operation model and the in-memory `VirtualTerminal` used as the
//! framework test/backfill terminal (via its `Backend` adapter).

use std::io::Result;

use unicode_width::UnicodeWidthChar;

use crate::backend::{Backend, ClearMode, TerminalCommand};
use crate::render::{RenderLine, encode_line};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermOp {
    BeginSynchronizedUpdate,
    EndSynchronizedUpdate,
    HideCursor,
    ShowCursor,
    MoveTo {
        column: u16,
        row: u16,
    },
    MoveUp(u16),
    MoveToColumn(u16),
    SetScrollRegion {
        top: u16,
        bottom: u16,
    },
    ResetScrollRegion,
    ClearVisible,
    ClearVisibleAndScrollback,
    ClearFromCursorDown,
    /// Clear the entire current line (`ESC[2K`).
    ClearLine,
    /// Advance to the start of the next line (CR + LF); at the bottom this
    /// scrolls the region into scrollback. Constructed by the `Backend`
    /// adapter for the frame driver.
    Newline,
    Write(String),
}

/// An in-memory terminal emulator. Mirrors real-terminal semantics: natural
/// main-buffer scrollback, double-width character folding, cursor visibility,
/// and clear/scroll ops.
#[derive(Debug, Clone)]
pub struct VirtualTerminal {
    width: u16,
    height: u16,
    cursor: (u16, u16),
    screen: Vec<Vec<char>>,
    scrollback: Vec<Vec<char>>,
    cursor_hidden: bool,
    scroll_region: (u16, u16),
    /// Optional operation log used by the profiling/assertion harness. It is
    /// opt-in because cloning every terminal write would distort the virtual
    /// renderer's benchmark workload.
    last_ops: Option<Vec<TermOp>>,
}

/// Readable text of one cell row. Matches real-terminal semantics: a
/// double-width character occupies two cells, and the trailing (continuation)
/// cell is part of that character — it is never emitted as its own blank. So
/// we append the wide char once and skip its continuation cell.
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
            scroll_region: (0, height),
            last_ops: None,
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

    /// Whether the cursor is currently hidden by a terminal op.
    pub fn cursor_hidden(&self) -> bool {
        self.cursor_hidden
    }

    /// Begin recording terminal operations for subsequent [`Self::drain_last`]
    /// calls.
    pub fn start_recording(&mut self) {
        self.last_ops = Some(Vec::new());
    }

    /// Ops executed since the previous `drain_last()` call, cleared. Recording
    /// remains enabled after draining so a test can inspect each draw.
    pub fn drain_last(&mut self) -> Vec<TermOp> {
        match self.last_ops.as_mut() {
            Some(ops) => std::mem::take(ops),
            None => Vec::new(),
        }
    }

    /// Current terminal dimensions `(width, height)`.
    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// Resize using deterministic clip/pad semantics: cells are preserved and
    /// the cursor is clamped to the new viewport.
    pub fn resize(&mut self, width: u16, height: u16) {
        self.width = width.max(1);
        self.height = height.max(1);
        let width = self.width;
        let height = self.height;
        let resize_row = |row: &mut Vec<char>| {
            row.truncate(width as usize);
            row.resize(width as usize, ' ');
        };
        for row in &mut self.scrollback {
            resize_row(row);
        }
        for row in &mut self.screen {
            resize_row(row);
        }
        self.screen.truncate(height as usize);
        self.screen
            .resize_with(height as usize, || vec![' '; width as usize]);
        self.cursor.0 = self.cursor.0.min(width - 1);
        self.cursor.1 = self.cursor.1.min(height - 1);
        self.scroll_region = (0, height);
    }

    fn newline(&mut self) {
        self.cursor.0 = 0;
        let (top, bottom) = self.scroll_region;
        if self.cursor.1 >= top && self.cursor.1 < bottom {
            if self.cursor.1.saturating_add(1) < bottom {
                self.cursor.1 += 1;
                return;
            }
            let removed = self.screen.remove(top as usize);
            self.screen.insert(
                bottom.saturating_sub(1) as usize,
                vec![' '; self.width as usize],
            );
            if top == 0 {
                self.scrollback.push(removed);
            }
            self.cursor.1 = bottom.saturating_sub(1);
        } else {
            self.cursor.1 = self.cursor.1.saturating_add(1).min(self.height - 1);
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
                    let character_width = crate::geometry::capped_u16(
                        UnicodeWidthChar::width(character).unwrap_or(0),
                    );
                    if self.cursor.0 >= self.width
                        || (character_width > 0
                            && self.cursor.0 > 0
                            && self.cursor.0.saturating_add(character_width) > self.width)
                    {
                        self.newline();
                    }
                    assert!(
                        (self.cursor.1 as usize) < self.screen.len(),
                        "cursor row {} >= screen rows {} (height {}) while writing char {character:?}",
                        self.cursor.1,
                        self.screen.len(),
                        self.height
                    );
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

    /// Apply a single `TermOp`, recording it when operation logging is enabled.
    pub fn exec(&mut self, op: &TermOp) -> Result<()> {
        if let Some(ops) = self.last_ops.as_mut() {
            ops.push(op.clone());
        }
        match op {
            TermOp::BeginSynchronizedUpdate | TermOp::EndSynchronizedUpdate => {}
            TermOp::HideCursor => self.cursor_hidden = true,
            TermOp::ShowCursor => self.cursor_hidden = false,
            TermOp::MoveTo { column, row } => {
                self.cursor = ((*column).min(self.width - 1), (*row).min(self.height - 1));
            }
            TermOp::MoveUp(rows) => self.cursor.1 = self.cursor.1.saturating_sub(*rows),
            TermOp::MoveToColumn(column) => self.cursor.0 = (*column).min(self.width - 1),
            TermOp::SetScrollRegion { top, bottom } => {
                if *top < *bottom && *bottom <= self.height {
                    self.scroll_region = (*top, *bottom);
                    self.cursor = (0, 0);
                }
            }
            TermOp::ResetScrollRegion => {
                self.scroll_region = (0, self.height);
                self.cursor = (0, 0);
            }
            TermOp::ClearVisible => {
                for row in &mut self.screen {
                    row.fill(' ');
                }
                self.cursor = (0, 0);
            }
            TermOp::ClearVisibleAndScrollback => {
                for row in &mut self.screen {
                    row.fill(' ');
                }
                self.scrollback.clear();
                self.cursor = (0, 0);
                self.scroll_region = (0, self.height);
            }
            TermOp::Newline => self.newline(),
            TermOp::ClearFromCursorDown => {
                for cell in &mut self.screen[self.cursor.1 as usize][self.cursor.0 as usize..] {
                    *cell = ' ';
                }
                for row in self.screen.iter_mut().skip(self.cursor.1 as usize + 1) {
                    row.fill(' ');
                }
            }
            TermOp::ClearLine => {
                // `ClearType::CurrentLine` erases the ENTIRE row (`ESC[2K`),
                // not just the cells from the cursor right.
                self.screen[self.cursor.1 as usize].fill(' ');
            }
            TermOp::Write(text) => self.write_text(text),
        }
        Ok(())
    }
}

/// Production `Backend` adapter so the frame driver can target the
/// same `VirtualTerminal` model the renderer drives through `exec`. Each
/// semantic `TerminalCommand` translates to the matching `TermOp`; line
/// content reaches the model as a plain `Write`.
impl Backend for VirtualTerminal {
    type Error = std::io::Error;

    fn command(&mut self, command: TerminalCommand) -> std::result::Result<(), Self::Error> {
        let op = match command {
            TerminalCommand::BeginSynchronizedUpdate => TermOp::BeginSynchronizedUpdate,
            TerminalCommand::EndSynchronizedUpdate => TermOp::EndSynchronizedUpdate,
            TerminalCommand::HideCursor => TermOp::HideCursor,
            TerminalCommand::ShowCursor => TermOp::ShowCursor,
            TerminalCommand::MoveTo { column, row } => TermOp::MoveTo { column, row },
            TerminalCommand::MoveUp(rows) => TermOp::MoveUp(rows),
            TerminalCommand::MoveToColumn(column) => TermOp::MoveToColumn(column),
            TerminalCommand::NewLine => TermOp::Newline,
            TerminalCommand::SetScrollRegion { top, bottom } => {
                TermOp::SetScrollRegion { top, bottom }
            }
            TerminalCommand::ResetScrollRegion => TermOp::ResetScrollRegion,
            TerminalCommand::ClearVisible => TermOp::ClearVisible,
            TerminalCommand::ClearVisibleAndScrollback => TermOp::ClearVisibleAndScrollback,
            TerminalCommand::Clear(ClearMode::FromCursorDown) => TermOp::ClearFromCursorDown,
            TerminalCommand::Clear(ClearMode::CurrentLine) => TermOp::ClearLine,
        };
        self.exec(&op)
    }

    fn write(&mut self, line: &RenderLine) -> std::result::Result<(), Self::Error> {
        self.exec(&TermOp::Write(encode_line(line)))
    }

    fn flush(&mut self) -> std::result::Result<(), Self::Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{TermOp, VirtualTerminal};
    use crate::backend::{Backend, TerminalCommand};
    use crate::render::{Region, RenderLine};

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

    #[test]
    fn newline_advances_to_next_line_start() {
        let mut terminal = VirtualTerminal::new(10, 4);
        terminal.exec(&TermOp::Write("abc".to_string())).unwrap();
        terminal.exec(&TermOp::Newline).unwrap();
        // Column resets to zero and the row advances exactly once.
        assert_eq!(terminal.cursor(), (0, 1));
        assert_eq!(terminal.visible_lines()[0], "abc       ");
    }

    #[test]
    fn newline_at_bottom_scrolls_into_scrollback() {
        let mut terminal = VirtualTerminal::new(10, 2);
        terminal
            .exec(&TermOp::Write("one\r\ntwo".to_string()))
            .unwrap();
        assert_eq!(terminal.cursor(), (3, 1));
        terminal.exec(&TermOp::Newline).unwrap();
        // The top row folds into scrollback and the cursor rests on the last
        // visible row, exactly like a trailing `\r\n` write would.
        assert_eq!(terminal.scrollback_lines(), vec!["one       ".to_string()]);
        assert_eq!(terminal.visible_lines()[0], "two       ");
        assert_eq!(terminal.cursor(), (0, 1));
    }

    #[test]
    fn backend_adapter_newline_matches_crlf_write() {
        let mut reference = VirtualTerminal::new(10, 4);
        let mut driven = VirtualTerminal::new(10, 4);

        // Reference: the CRLF write.
        reference
            .exec(&TermOp::Write("l1\r\nl2".to_string()))
            .unwrap();
        // Driven: write + NewLine + write through the Backend adapter.
        driven.write(&RenderLine::new(Region::Live, "l1")).unwrap();
        driven.command(TerminalCommand::NewLine).unwrap();
        driven.write(&RenderLine::new(Region::Live, "l2")).unwrap();

        assert_eq!(reference.visible_lines(), driven.visible_lines());
        assert_eq!(reference.cursor(), driven.cursor());
    }
}
