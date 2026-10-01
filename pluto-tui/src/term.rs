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

/// An in-memory terminal emulator: natural main-buffer scrollback,
/// double-width character folding, cursor visibility, and clear/scroll ops.
///
/// It is a **cache of tmux's behaviour, not an authority on a terminal's.**
/// Every gate that cannot spawn a terminal runs on this, so where it disagrees
/// with the terminal Pluto ships into it does not weaken those gates — it
/// inverts them, certifying the defect they were written for. That has happened
/// twice: the home-cell display erase was modelled as blanking cells until
/// `0224c1b`, and a scroll region with a non-zero top was modelled as
/// discarding its top row until `tmux_terminal_conformance` measured otherwise.
///
/// A behaviour asserted here about a real terminal needs a measurement beside
/// it, in `pluto-cli/tests/tmux_terminal_conformance.rs`, which crosses every
/// `TerminalCommand` variant with the cursor contexts the layout produces.
/// Only tmux (3.6b) has ever been measured; iTerm2, Ghostty and Apple Terminal
/// are unverified, and no second emulator is driven by any gate here. See
/// "Single-emulator limit" in `pluto-tui/AGENTS.md` for what was ruled out and
/// for the one candidate that is open and untried.
#[derive(Debug, Clone)]
pub struct VirtualTerminal {
    width: u16,
    height: u16,
    cursor: (u16, u16),
    screen: Vec<Vec<Cell>>,
    screen_written: Vec<bool>,
    scrollback: Vec<Vec<Cell>>,
    cursor_hidden: bool,
    scroll_region: (u16, u16),
    /// Optional operation log used by the profiling/assertion harness. It is
    /// opt-in because cloning every terminal write would distort the virtual
    /// renderer's benchmark workload.
    last_ops: Option<Vec<TermOp>>,
}

/// One screen cell: a base character and whatever combines onto it.
///
/// A `char` per cell was not enough. A combining mark is zero columns wide and
/// belongs to the character before it, so storing one per cell made `e` +
/// U+0301 occupy two columns — this emulator disagreed with `vt100`, and with
/// the width helpers used by the layout it was meant to check, about ordinary
/// decomposed text.
///
/// `marks` is an empty `String` in almost every cell and does not allocate
/// until something is pushed onto it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    /// `None` is the second column of a double-width character: part of the
    /// character before it, never a cell of its own.
    base: Option<char>,
    marks: String,
}

impl Cell {
    fn blank() -> Self {
        Self {
            base: Some(' '),
            marks: String::new(),
        }
    }

    fn continuation() -> Self {
        Self {
            base: None,
            marks: String::new(),
        }
    }

    fn of(base: char) -> Self {
        Self {
            base: Some(base),
            marks: String::new(),
        }
    }
}

/// Readable text of one cell row. Matches real-terminal semantics: a
/// double-width character occupies two cells, and the trailing (continuation)
/// cell is part of that character — it is never emitted as its own blank.
fn row_to_text(row: &[Cell]) -> String {
    let mut out = String::with_capacity(row.len());
    for cell in row {
        if let Some(base) = cell.base {
            out.push(base);
            out.push_str(&cell.marks);
        }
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
            screen: vec![vec![Cell::blank(); width as usize]; height as usize],
            screen_written: vec![false; height as usize],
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
        let resize_row = |row: &mut Vec<Cell>| {
            row.truncate(width as usize);
            row.resize(width as usize, Cell::blank());
        };
        for row in &mut self.scrollback {
            resize_row(row);
        }
        for row in &mut self.screen {
            resize_row(row);
        }
        self.screen.truncate(height as usize);
        self.screen
            .resize_with(height as usize, || vec![Cell::blank(); width as usize]);
        self.screen_written.truncate(height as usize);
        self.screen_written.resize(height as usize, false);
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
                vec![Cell::blank(); self.width as usize],
            );
            self.screen_written.remove(top as usize);
            self.screen_written
                .insert(bottom.saturating_sub(1) as usize, false);
            // A row scrolled off the top of a region goes into history — from
            // *any* region, not only one starting at row zero. Measured against
            // tmux 3.6b in `tmux_terminal_conformance`, which drives the
            // production encoder into a bare pane: a scroll of `[1,4)`, of
            // `[2,5)` and of `[0,3)` each left `history_size` at 1 holding the
            // row that left.
            //
            // This condition used to be `top == 0`, which is what
            // `alacritty_terminal` does (`grid::scroll_up` pushes only when
            // `region.start == 0`) and what `docs/plans/done/
            // TERMINAL_RENDERING_CONFIDENCE.md` recorded — from a measurement
            // that only covered `top == 0`, where the two rules agree. The
            // driver issues no region with a non-zero top, so nothing it does
            // changes; what changed is that the model no longer certifies
            // "scroll from row one to discard a row without banking it", which
            // is a repair this work considered and the model would have approved.
            self.scrollback.push(removed);
            self.cursor.1 = bottom.saturating_sub(1);
        } else {
            self.cursor.1 = self.cursor.1.saturating_add(1).min(self.height - 1);
        }
    }

    fn bank_written_screen_and_clear(&mut self) {
        let rows = self
            .screen_written
            .iter()
            .rposition(|written| *written)
            .map_or(0, |last| last + 1);
        self.scrollback
            .extend(self.screen.iter().take(rows).cloned());
        for row in &mut self.screen {
            row.fill(Cell::blank());
        }
        self.screen_written.fill(false);
    }

    /// Append a zero-width mark to the cell the cursor sits after.
    ///
    /// Walks back over a double-width character's continuation column so the
    /// mark lands on the base it belongs to.
    ///
    /// With nothing before it — the cursor at column zero, or freshly moved
    /// there — the mark is discarded, which is what `vt100` does: a combining
    /// mark is a modification of a base, and there is no base to modify.
    ///
    /// Giving it a column of its own — on the grounds that keeping the text
    /// matters more than placing it — puts every later column on the row one to
    /// the right of where the terminal puts it, and no fixture that writes a base
    /// before the mark can see the difference. An oracle whose whole job is to
    /// certify a column model cannot buy text preservation with a column that
    /// does not exist: where this emulator and the terminal differ, this one is
    /// wrong by definition.
    fn attach_mark(&mut self, mark: char) {
        let row = self.cursor.1 as usize;
        let mut column = self.cursor.0;
        while column > 0 {
            column -= 1;
            if self.screen[row][column as usize].base.is_some() {
                self.screen[row][column as usize].marks.push(mark);
                return;
            }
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
                // A control character that reached here draws nothing and
                // moves nothing; treating it as zero-width would attach it to
                // the previous cell as if it were a combining mark.
                _ if character.is_control() => {}
                _ if UnicodeWidthChar::width(character) == Some(0) => {
                    // Combines onto the character before it rather than
                    // occupying a cell. The cursor does not advance, which is
                    // what a real terminal does and what makes the column
                    // count agree with `str_width`.
                    self.attach_mark(character);
                }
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
                    self.screen_written[self.cursor.1 as usize] = true;
                    self.screen[self.cursor.1 as usize][self.cursor.0 as usize] =
                        Cell::of(character);
                    for offset in 1..character_width {
                        let column = self.cursor.0 + offset;
                        if column < self.width {
                            self.screen[self.cursor.1 as usize][column as usize] =
                                Cell::continuation();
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
            TermOp::MoveUp(rows) => {
                let (top, bottom) = self.scroll_region;
                let minimum = if self.cursor.1 >= top && self.cursor.1 < bottom {
                    top
                } else {
                    0
                };
                self.cursor.1 = self.cursor.1.saturating_sub(*rows).max(minimum);
            }
            TermOp::MoveToColumn(column) => self.cursor.0 = (*column).min(self.width - 1),
            TermOp::SetScrollRegion { top, bottom } => {
                // A one-row band encodes equal DECSTBM bounds, which tmux ignores.
                if top.saturating_add(1) < *bottom && *bottom <= self.height {
                    self.scroll_region = (*top, *bottom);
                    self.cursor = (0, 0);
                }
            }
            TermOp::ResetScrollRegion => {
                self.scroll_region = (0, self.height);
                self.cursor = (0, 0);
            }
            TermOp::ClearVisible => {
                self.bank_written_screen_and_clear();
                self.cursor = (0, 0);
            }
            TermOp::ClearVisibleAndScrollback => {
                for row in &mut self.screen {
                    row.fill(Cell::blank());
                }
                self.screen_written.fill(false);
                self.scrollback.clear();
                self.cursor = (0, 0);
                self.scroll_region = (0, self.height);
            }
            TermOp::Newline => self.newline(),
            TermOp::ClearFromCursorDown => {
                // At home, tmux banks through the last used row; explicitly
                // written spaces count, but fully erased rows do not.
                // Other cursor positions only erase, and other emulators have
                // not been measured.
                if self.cursor == (0, 0) {
                    self.bank_written_screen_and_clear();
                    return Ok(());
                }
                for cell in &mut self.screen[self.cursor.1 as usize][self.cursor.0 as usize..] {
                    *cell = Cell::blank();
                }
                for row in self.screen.iter_mut().skip(self.cursor.1 as usize + 1) {
                    row.fill(Cell::blank());
                }
                if self.cursor.0 == 0 {
                    self.screen_written[self.cursor.1 as usize] = false;
                }
                self.screen_written[self.cursor.1 as usize + 1..].fill(false);
            }
            TermOp::ClearLine => {
                // `ClearType::CurrentLine` erases the ENTIRE row (`ESC[2K`),
                // not just the cells from the cursor right.
                self.screen[self.cursor.1 as usize].fill(Cell::blank());
                self.screen_written[self.cursor.1 as usize] = false;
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
    use crate::backend::{Backend, ClearMode, TerminalCommand};
    use crate::render::{Region, RenderLine};

    /// R21. This emulator is used as an oracle for geometry, so where it
    /// disagrees with a real terminal it certifies the wrong answer. It stored
    /// one scalar per cell and advanced by `width.max(1)`, so a combining mark
    /// took a column of its own: `e` + U+0301 left the cursor at column 3
    /// where `vt100` leaves it at 2, and where `str_width` says 1.
    ///
    /// Checked against `vt100` rather than against a number written here —
    /// an independent emulator is the only thing that makes this an oracle
    /// test rather than a restatement.
    #[test]
    fn combining_marks_agree_with_an_independent_emulator() {
        let cases = [
            ("e\u{301}x", "a combining acute"),
            ("a\u{300}\u{301}b", "two marks on one base"),
            ("界\u{301}x", "a mark on a double-width base"),
            ("plain", "no marks at all"),
            ("界界", "double-width only"),
            // F07. Every case above puts a base before the mark, so all of
            // them take the walk-back branch and none reaches the one where
            // there is nothing to combine with. That branch invented a column.
            ("\u{301}x", "a leading mark"),
            ("\u{301}\u{300}x", "two leading marks"),
            ("\u{301}", "a leading mark and nothing else"),
            (
                "ab\r\u{301}x",
                "a mark after a carriage return to column zero",
            ),
            ("ab\r\n\u{301}x", "a mark at the start of the next row"),
            // `\r\n`, not a bare `\n`: this emulator moves to column zero on a
            // line feed, where `vt100` moves down and stays in place. That
            // divergence is real but unreachable — `TerminalCommand::NewLine`
            // writes `\r\n` (see `backend.rs`), so nothing Pluto renders
            // produces a bare line feed. Stated here so the next reader can
            // tell a deliberate limit from an untested branch.
        ];

        for (text, label) in cases {
            let mut ours = VirtualTerminal::new(20, 3);
            ours.write_text(text);

            let mut parser = vt100::Parser::new(3, 20, 0);
            parser.process(text.as_bytes());

            assert_eq!(
                ours.cursor().0,
                parser.screen().cursor_position().1,
                "{label}: column disagrees with vt100 for {text:?}"
            );
            assert_eq!(
                ours.visible_lines()[0].trim_end(),
                parser
                    .screen()
                    .contents()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim_end(),
                "{label}: contents disagree with vt100 for {text:?}"
            );
        }
    }

    /// And the same number the layout uses: an oracle that disagrees with the
    /// width function the code under test consults is measuring something
    /// else.
    #[test]
    fn a_written_row_is_as_wide_as_str_width_says() {
        for text in [
            "e\u{301}x",
            "a\u{300}\u{301}b",
            "界x",
            "plain",
            // The leading-mark branch, where the invented cell put the cursor
            // a column past what `str_width` reports.
            "\u{301}x",
            "\u{301}\u{300}x",
        ] {
            let mut terminal = VirtualTerminal::new(20, 3);
            terminal.write_text(text);

            assert_eq!(
                terminal.cursor().0 as usize,
                crate::geometry::str_width(text) as usize,
                "{text:?}"
            );
        }
    }

    /// F07. A mark with nothing before it is discarded, and the text after it
    /// starts at column zero.
    ///
    /// Keeping the mark in a cell of its own — on the grounds that losing text
    /// is worse than misplacing it — is wrong for an oracle: the invented cell
    /// shifts every later column on the row, certifying a column model no
    /// terminal implements. `vt100` drops the mark; so does this.
    #[test]
    fn a_leading_combining_mark_is_discarded_rather_than_given_a_column() {
        let mut terminal = VirtualTerminal::new(20, 3);

        terminal.write_text("\u{301}a");

        assert_eq!(terminal.visible_lines()[0].trim_end(), "a");
        assert_eq!(terminal.cursor().0, 1);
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
    fn display_clear_banks_only_the_prefix_through_the_last_written_row() {
        let mut terminal = VirtualTerminal::new(8, 4);
        terminal
            .write(&RenderLine::new(Region::Cement, "r0"))
            .unwrap();
        terminal.command(TerminalCommand::NewLine).unwrap();
        terminal
            .write(&RenderLine::new(Region::Cement, "r1"))
            .unwrap();
        terminal.command(TerminalCommand::ClearVisible).unwrap();

        assert_eq!(terminal.scrollback_lines(), ["r0      ", "r1      "]);
        assert_eq!(terminal.visible_lines(), ["        "; 4]);
        assert_eq!(terminal.cursor(), (0, 0));
    }

    #[test]
    fn display_clear_preserves_blank_rows_inside_an_explicitly_written_prefix() {
        let mut terminal = VirtualTerminal::new(8, 4);
        terminal
            .write(&RenderLine::new(Region::Cement, "r0"))
            .unwrap();
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 3 })
            .unwrap();
        terminal
            .write(&RenderLine::new(Region::Cement, "   "))
            .unwrap();
        terminal.command(TerminalCommand::ClearVisible).unwrap();

        assert_eq!(
            terminal.scrollback_lines(),
            ["r0      ", "        ", "        ", "        "]
        );
        assert_eq!(terminal.visible_lines(), ["        "; 4]);
    }

    #[test]
    fn clear_from_home_banks_the_written_prefix_not_the_blank_tail() {
        let mut terminal = VirtualTerminal::new(8, 4);
        terminal
            .write(&RenderLine::new(Region::Cement, "r0"))
            .unwrap();
        terminal.command(TerminalCommand::NewLine).unwrap();
        terminal
            .write(&RenderLine::new(Region::Cement, "r1"))
            .unwrap();
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 0 })
            .unwrap();
        terminal
            .command(TerminalCommand::Clear(ClearMode::FromCursorDown))
            .unwrap();

        assert_eq!(terminal.scrollback_lines(), ["r0      ", "r1      "]);
        assert_eq!(terminal.visible_lines(), ["        "; 4]);
        assert_eq!(terminal.cursor(), (0, 0));
    }

    #[test]
    fn display_clear_does_not_bank_fully_erased_tail_rows() {
        for clear in [ClearMode::CurrentLine, ClearMode::FromCursorDown] {
            let mut terminal = VirtualTerminal::new(8, 4);
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row: 3 })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, "X"))
                .unwrap();
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row: 3 })
                .unwrap();
            terminal.command(TerminalCommand::Clear(clear)).unwrap();
            terminal.command(TerminalCommand::ClearVisible).unwrap();
            assert!(terminal.scrollback_lines().is_empty(), "{clear:?}");
        }
    }

    #[test]
    fn partial_erase_keeps_blank_prefix_but_discards_later_used_rows() {
        let mut terminal = VirtualTerminal::new(8, 4);
        for row in [2, 3] {
            terminal
                .command(TerminalCommand::MoveTo { column: 5, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, "X"))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::MoveTo { column: 3, row: 2 })
            .unwrap();
        terminal
            .command(TerminalCommand::Clear(ClearMode::FromCursorDown))
            .unwrap();
        terminal.command(TerminalCommand::ClearVisible).unwrap();
        assert_eq!(terminal.scrollback_lines(), ["        "; 3]);
    }

    #[test]
    fn resize_discards_clipped_row_usage_and_does_not_mark_padded_rows_used() {
        let mut terminal = VirtualTerminal::new(8, 4);
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 3 })
            .unwrap();
        terminal
            .write(&RenderLine::new(Region::Cement, "X"))
            .unwrap();
        terminal.resize(8, 2);
        terminal.resize(8, 4);
        terminal.command(TerminalCommand::ClearVisible).unwrap();
        assert!(terminal.scrollback_lines().is_empty());
    }

    #[test]
    fn a_one_row_scroll_region_advances_past_its_bottom_without_banking() {
        let mut terminal = VirtualTerminal::new(8, 4);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("r{row}")))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::SetScrollRegion { top: 0, bottom: 1 })
            .unwrap();
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 0 })
            .unwrap();
        terminal.command(TerminalCommand::NewLine).unwrap();

        assert!(terminal.scrollback_lines().is_empty());
        assert_eq!(
            terminal.visible_lines(),
            ["r0      ", "r1      ", "r2      ", "r3      "]
        );
        assert_eq!(terminal.cursor(), (0, 1));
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
