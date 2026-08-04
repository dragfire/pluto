//! Terminal operations and their production/test sinks.

use std::io::{BufWriter, Result, Stdout, Write, stdout};

use crossterm::{cursor, queue, terminal};
use unicode_width::UnicodeWidthChar;

use crate::ui::backend::{Backend, ClearMode, TerminalCommand};
use crate::ui::render::{RenderLine, encode_line};
use crate::ui::view::Frame;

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
    /// Clear the entire current line (used by the surgical diff repaint to
    /// erase stale trailing text on an in-place-rewritten row).
    ClearLine,
    /// Advance to the start of the next line (CR + LF); at the bottom this
    /// scrolls the region into scrollback. Constructed by the `Backend`
    /// adapter for the new pipeline.
    Newline,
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
            TermOp::BeginSynchronizedUpdate => {
                queue!(self.out, terminal::BeginSynchronizedUpdate)
            }
            TermOp::EndSynchronizedUpdate => {
                queue!(self.out, terminal::EndSynchronizedUpdate)
            }
            TermOp::HideCursor => queue!(self.out, cursor::Hide),
            TermOp::ShowCursor => queue!(self.out, cursor::Show),
            TermOp::MoveTo { column, row } => queue!(self.out, cursor::MoveTo(*column, *row)),
            TermOp::MoveUp(rows) => queue!(self.out, cursor::MoveUp(*rows)),
            TermOp::MoveToColumn(column) => queue!(self.out, cursor::MoveToColumn(*column)),
            TermOp::SetScrollRegion { top, bottom } => {
                write!(self.out, "\x1b[{};{}r", top.saturating_add(1), bottom)
            }
            TermOp::ResetScrollRegion => write!(self.out, "\x1b[r"),
            TermOp::ClearVisible => {
                queue!(
                    self.out,
                    cursor::MoveTo(0, 0),
                    terminal::Clear(terminal::ClearType::All),
                    cursor::MoveTo(0, 0)
                )
            }
            TermOp::ClearVisibleAndScrollback => {
                write!(self.out, "\x1b[r\x1b[0m")?;
                queue!(
                    self.out,
                    cursor::MoveTo(0, 0),
                    terminal::Clear(terminal::ClearType::All),
                    terminal::Clear(terminal::ClearType::Purge),
                    cursor::MoveTo(0, 0)
                )
            }
            TermOp::Newline => write!(self.out, "\r\n"),
            TermOp::ClearFromCursorDown => {
                queue!(
                    self.out,
                    terminal::Clear(terminal::ClearType::FromCursorDown)
                )
            }
            TermOp::ClearLine => {
                queue!(self.out, terminal::Clear(terminal::ClearType::CurrentLine))
            }
            TermOp::Write(text) => write!(self.out, "{text}"),
        }
    }

    fn flush(&mut self) -> Result<()> {
        self.out.flush()
    }
}

/// A `TermSink` that forwards every op to the real terminal AND to an
/// in-memory shadow terminal (runtime dual-path shadow mode). The legacy
/// renderer draws through this so the production stdout path is unchanged
/// while a faithful `VirtualTerminal` oracle captures the same op stream.
pub struct TeeSink {
    stdout: StdoutSink,
    shadow: VirtualTerminal,
}

impl TeeSink {
    /// Wrap a real stdout sink with a shadow terminal of the given size.
    pub fn new(stdout: StdoutSink, shadow: VirtualTerminal) -> Self {
        Self { stdout, shadow }
    }

    /// The in-memory terminal capturing the exact ops sent to stdout.
    pub fn shadow(&self) -> &VirtualTerminal {
        &self.shadow
    }

    /// Mutable access for runtime resize.
    pub fn shadow_mut(&mut self) -> &mut VirtualTerminal {
        &mut self.shadow
    }
}

impl TermSink for TeeSink {
    fn exec(&mut self, op: &TermOp) -> Result<()> {
        self.stdout.exec(op)?;
        self.shadow.exec(op)
    }

    fn flush(&mut self) -> Result<()> {
        self.stdout.flush()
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
/// Cemented rows are emitted once using an `(id, row count)` watermark and
/// scroll naturally into the terminal's scrollback. The row count permits a
/// separator to be appended to the latest id after its content was emitted.
/// The live (non-Cement) tail is redrawn every frame, so the transcript scrolls
/// like Claude/Codex while the prompt stays pinned at the bottom.
pub fn repaint(
    prev: &Frame,
    next: &Frame,
    emission: crate::ui::frame::EmissionState,
    terminal_height: u16,
) -> (Vec<TermOp>, crate::ui::frame::EmissionState) {
    let mut ops = vec![TermOp::HideCursor];

    let (new_cement, next_emission) = unemitted_cement(&next.lines, emission);
    let has_new_cement = !new_cement.is_empty();

    // Surgical path (hot path — typing): no new cement, same live height, a
    // known caret both frames, and the live region fits the terminal → only
    // rows whose text changed are rewritten in place, in order, advancing
    // row-by-row. Unchanged rows (status, chrome, palette, live content above
    // the input) are never cleared or rewritten, which is what makes typing
    // feel smooth on a real terminal.
    //
    // The in-place `\r\n`/rewrite geometry is only valid when the live region
    // occupies `live_height` terminal rows that don't scroll mid-write; on a
    // terminal too short to hold the footer the region overflows and every row
    // shifts, so we fall back to the full clear+rewrite.
    let prev_live = live_texts(prev);
    let next_live = live_texts(next);
    let surgical = !has_new_cement
        && prev.live_height == next.live_height
        && prev.live_height <= terminal_height as usize
        && prev.caret.is_some()
        && next.caret.is_some();

    if surgical {
        repaint_surgical(prev, next, &prev_live, &next_live, &mut ops);
    } else {
        repaint_full(prev, next, &new_cement, &mut ops);
    }

    ops.push(TermOp::ShowCursor);

    (ops, next_emission)
}

fn unemitted_cement(
    lines: &[crate::ui::render::RenderLine],
    emission: crate::ui::frame::EmissionState,
) -> (
    Vec<&crate::ui::render::RenderLine>,
    crate::ui::frame::EmissionState,
) {
    use crate::ui::render::Region;

    let mut append = Vec::new();
    let mut current_id = None;
    let mut row_within_id = 0usize;
    let mut final_state = emission;
    for line in lines.iter().filter(|line| line.region == Region::Cement) {
        let id = line.cement_id.unwrap_or(0);
        if current_id != Some(id) {
            current_id = Some(id);
            row_within_id = 0;
        }
        if id > emission.emitted_cement
            || (id == emission.emitted_cement && row_within_id >= emission.emitted_rows)
        {
            append.push(line);
        }
        row_within_id += 1;
        if id > final_state.emitted_cement {
            final_state = crate::ui::frame::EmissionState {
                emitted_cement: id,
                emitted_rows: row_within_id,
            };
        } else if id == final_state.emitted_cement {
            final_state.emitted_rows = final_state.emitted_rows.max(row_within_id);
        }
    }
    (append, final_state)
}

/// The live (non-Cement) rows of a frame, in order, encoded to their terminal
/// bytes for one-to-one diffing against another frame of equal `live_height`.
/// Lines carry full style, so a row whose style changed (but not its text) is
/// still detected as changed and rewritten.
fn live_texts(frame: &Frame) -> Vec<String> {
    use crate::ui::view::Region;
    frame
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .map(encode_line)
        .collect()
}

/// In-place surgical redraw. Steps from the top of the live region down to the
/// bottom, rewriting only rows whose text changed (ClearLine erases stale
/// trailing text first) and advancing with `\r\n` between rows. Rows above the
/// current one are passed over untouched. Emits nothing when the live region is
/// unchanged — the previous frame already left it (and the caret) in place.
fn repaint_surgical(
    prev: &Frame,
    next: &Frame,
    prev_live: &[String],
    next_live: &[String],
    ops: &mut Vec<TermOp>,
) {
    let first_changed = prev_live
        .iter()
        .zip(next_live)
        .position(|(a, b)| a != b)
        .unwrap_or(next_live.len());

    let rewind = prev
        .caret
        .map(|caret| {
            prev.live_height
                .saturating_sub(1)
                .saturating_sub(caret.rows_up as usize) as u16
        })
        .unwrap_or(0);
    if rewind > 0 {
        ops.push(TermOp::MoveUp(rewind));
    }
    ops.push(TermOp::MoveToColumn(0));

    // Advance to the first changed row (unchanged rows above are passed over
    // with `\r\n`, never rewritten), then clear+rewrite each changed row down
    // to the bottom, advancing between rows. The total advance is exactly
    // `len - 1` `\r\n`, so the cursor rests on the LAST live row (never past
    // it, which would scroll the region).
    //
    // We always traverse all the way to the bottom (even when nothing changed)
    // so the cursor ends on the last live row and the shared `park` below can
    // move it up by `rows_up`. Note: a row's text can be textually identical
    // while the caret column moves (space-padded input rows), so we can never
    // skip the parking step just because no row changed.
    let advance_to_first = first_changed.min(next_live.len().saturating_sub(1));
    for _ in 0..advance_to_first {
        ops.push(TermOp::Write("\r\n".to_string()));
    }
    for (index, text) in next_live.iter().enumerate().skip(first_changed) {
        let changed = prev_live.get(index) != Some(text);
        if changed {
            ops.push(TermOp::ClearLine);
            ops.push(TermOp::Write(text.to_string()));
        }
        if index + 1 < next_live.len() {
            ops.push(TermOp::Write("\r\n".to_string()));
        }
    }

    // Park the visible cursor at the input caret: after the in-place rewrite
    // the terminal cursor rests at the end of the last live row (the bottom of
    // the body), so moving up by `rows_up` lands it on the caret line.
    park(next, ops);
}

/// Park the visible cursor at the input caret as a suffix to a body rewrite.
fn park(next: &Frame, ops: &mut Vec<TermOp>) {
    if let Some(caret) = next.caret {
        if caret.rows_up > 0 {
            ops.push(TermOp::MoveUp(caret.rows_up));
        }
        ops.push(TermOp::MoveToColumn(caret.col));
    }
}

/// Full redraw: rewind to the top of the live region, clear everything below,
/// then write the entire live tail plus any newly-emitted cement. Used on
/// structural changes (new cement, live-height change, no caret, first frame).
fn repaint_full(
    prev: &Frame,
    next: &Frame,
    new_cement: &[&crate::ui::render::RenderLine],
    ops: &mut Vec<TermOp>,
) {
    use crate::ui::view::Region;
    // Back to column 0 BEFORE rewinding, so `ClearFromCursorDown` clears each
    // live row from its left edge (matches the original full-redraw ordering).
    ops.push(TermOp::MoveToColumn(0));
    let rewind = live_top_to_caret(prev);
    if rewind > 0 {
        ops.push(TermOp::MoveUp(rewind));
    }
    ops.push(TermOp::ClearFromCursorDown);

    let mut body = String::new();
    let mut wrote_line = false;
    let mut cement_index = 0usize;
    for line in &next.lines {
        let text = match line.region {
            Region::Cement => {
                if new_cement.get(cement_index).copied() != Some(line) {
                    continue;
                }
                cement_index += 1;
                encode_line(line)
            }
            _ => encode_line(line),
        };
        if wrote_line {
            body.push_str("\r\n");
        }
        body.push_str(&text);
        wrote_line = true;
    }
    if wrote_line {
        ops.push(TermOp::Write(body));
    }

    // Park the visible cursor at the input caret (after the body write the
    // terminal cursor rests on the bottom live line; move up by `rows_up`).
    park(next, ops);
}

pub(crate) fn live_top_to_caret(frame: &Frame) -> u16 {
    frame
        .caret
        .map(|caret| {
            frame
                .live_height
                .saturating_sub(1)
                .saturating_sub(caret.rows_up as usize) as u16
        })
        .unwrap_or_else(|| frame.live_height.saturating_sub(1) as u16)
}

/// An in-memory terminal emulator. Production role: the shadow terminal that
/// captures the exact op stream a renderer sends to stdout (runtime dual-path
/// shadow mode) and the oracle for the differential test harness. Mirrors
/// real-terminal semantics: natural main-buffer scrollback, double-width char
/// folding, cursor visibility, and clear/scroll ops.
#[derive(Debug, Clone)]
pub struct VirtualTerminal {
    width: u16,
    height: u16,
    cursor: (u16, u16),
    screen: Vec<Vec<char>>,
    scrollback: Vec<Vec<char>>,
    cursor_hidden: bool,
    scroll_region: (u16, u16),
    /// Ops executed since the last `drain_last()` call — used by the renderer
    /// profiling/assertion harness to inspect per-draw redraw volume.
    #[cfg(test)]
    last_ops: Vec<TermOp>,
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
            #[cfg(test)]
            last_ops: Vec::new(),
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

    /// Ops executed since the previous `drain_last()` call, cleared.
    #[cfg(test)]
    pub fn drain_last(&mut self) -> Vec<TermOp> {
        std::mem::take(&mut self.last_ops)
    }

    /// Current terminal dimensions `(width, height)`. Part of the runtime
    /// shadow comparison so a resize divergence between the pipelines surfaces.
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
                    let character_width = UnicodeWidthChar::width(character).unwrap_or(0) as u16;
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
}

impl TermSink for VirtualTerminal {
    fn exec(&mut self, op: &TermOp) -> Result<()> {
        #[cfg(test)]
        self.last_ops.push(op.clone());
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

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Production `Backend` adapter so the new pipeline's driver can target the
/// same `VirtualTerminal` model the legacy renderer drives through `TermSink`.
/// Each semantic `TerminalCommand` translates to the matching `TermOp`; line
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
    use super::{TermOp, TermSink, VirtualTerminal, repaint};
    use crate::ui::backend::{Backend, TerminalCommand};
    use crate::ui::frame::EmissionState;
    use crate::ui::render::{Region, RenderLine};
    use crate::ui::view::Frame;

    /// Test helper: a `RenderLine` with a plain single text span and optional
    /// cement id (mirrors the legacy `Line::new` the old tests used).
    fn line(region: Region, text: &str, cement_id: Option<u64>) -> RenderLine {
        RenderLine {
            cement_id,
            ..RenderLine::new(region, text)
        }
    }

    #[test]
    fn only_unemitted_cement_is_written_once() {
        let cement = |id: u64, text: &str| line(Region::Cement, text, Some(id));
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
        let (ops, emitted) = repaint(
            &previous,
            &next,
            EmissionState {
                emitted_cement: 1,
                emitted_rows: 1,
            },
            20,
        );
        assert_eq!(emitted.emitted_cement, 2);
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
    fn separator_added_to_an_emitted_cement_id_is_written_once() {
        let cement = |id: u64, text: &str| line(Region::Cement, text, Some(id));
        let previous = Frame {
            lines: vec![cement(1, "answer")],
            live_height: 0,
            ..Frame::default()
        };
        let next = Frame {
            lines: vec![
                cement(1, "answer"),
                cement(1, ""),
                cement(2, "› next prompt"),
            ],
            live_height: 0,
            ..Frame::default()
        };
        let initial = EmissionState {
            emitted_cement: 1,
            emitted_rows: 1,
        };

        let (ops, emitted) = repaint(&previous, &next, initial, 20);
        assert!(
            ops.iter()
                .any(|op| matches!(op, TermOp::Write(body) if body == "\r\n› next prompt"))
        );

        let (repeat_ops, repeat_emitted) = repaint(&next, &next, emitted, 20);
        assert_eq!(repeat_emitted, emitted);
        assert!(!repeat_ops.iter().any(|op| matches!(op, TermOp::Write(_))));
    }

    #[test]
    fn repaint_writes_live_region_and_advances_emitted_watermark() {
        let next = Frame {
            lines: vec![line(Region::Cement, "cemented", Some(5))],
            live_height: 0,
            ..Frame::default()
        };
        let (ops, emitted) = repaint(&Frame::default(), &next, EmissionState::default(), 20);
        assert_eq!(emitted.emitted_cement, 5);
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
                line(Region::Live, "r", None),
                line(Region::Live, "inputtop", None),
                line(Region::InputChrome, "┤", None),
                line(Region::InputContent, "│ > ", None),
                line(Region::Status, "s", None),
            ],
            live_height: 5,
            caret: Some(caret),
            ..Frame::default()
        };
        let next = Frame {
            lines: vec![
                line(Region::Status, "s2", None),
                line(Region::InputChrome, "┤", None),
                line(Region::InputContent, "│ > a", None),
            ],
            live_height: 3,
            ..Frame::default()
        };
        let (ops, _) = repaint(&previous, &next, EmissionState::default(), 20);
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

    // -----------------------------------------------------------------------
    // Surgical (in-place) repaint path. The hot path for typing: only rows
    // whose text changed are rewritten; unchanged status/chrome/palette rows are
    // left untouched. GEOMETRY is the crux: the surgical `\r\n` traversal plus
    // the final park must put the cursor on the input caret line exactly as the
    // full path does.
    // -----------------------------------------------------------------------

    fn surgical_frame(
        live: u16,
        caret_rows_up: u16,
        caret_col: u16,
        texts: Vec<(&str, Region)>,
    ) -> Frame {
        Frame {
            lines: texts.into_iter().map(|(t, r)| line(r, t, None)).collect(),
            live_height: live as usize,
            caret: Some(crate::ui::view::Caret {
                rows_up: caret_rows_up,
                col: caret_col,
            }),
            ..Frame::default()
        }
    }

    #[test]
    fn surgical_rewrites_only_changed_row_in_place() {
        // Two identical-height live regions where only the input content row
        // (index 2) differs. The status and chrome rows must NOT be rewritten.
        let prev = surgical_frame(
            5,
            2,
            4,
            vec![
                ("chrome-a", Region::InputChrome),
                ("chrome-top", Region::InputChrome),
                ("│ ›  ", Region::InputContent),
                ("chrome-bot", Region::InputChrome),
                ("status", Region::Status),
            ],
        );
        let next = surgical_frame(
            5,
            2,
            5,
            vec![
                ("chrome-a", Region::InputChrome),
                ("chrome-top", Region::InputChrome),
                ("│ › a", Region::InputContent),
                ("chrome-bot", Region::InputChrome),
                ("status", Region::Status),
            ],
        );
        let (ops, _) = repaint(&prev, &next, EmissionState::default(), 20);
        // The changed row is rewritten via ClearLine + a Write of its text.
        let writes: Vec<&TermOp> = ops
            .iter()
            .filter(|o| matches!(o, TermOp::Write(_)))
            .collect();
        assert!(
            writes
                .iter()
                .any(|o| matches!(o, TermOp::Write(t) if t.contains("│ › a"))),
            "changed input row not rewritten: {ops:?}"
        );
        // Unchanged rows must NOT be re-written (no Write of chrome/status text).
        for unchanged in ["chrome-a", "chrome-top", "chrome-bot", "status"] {
            assert!(
                !ops.iter()
                    .any(|o| { matches!(o, TermOp::Write(t) if t.contains(unchanged)) }),
                "unchanged row {unchanged:?} rewritten: {ops:?}"
            );
        }
        // ClearLine must be issued for the in-place erase.
        assert!(ops.iter().any(|o| matches!(o, TermOp::ClearLine)));
        // The full-region clear must NOT be used on the surgical path.
        assert!(!ops.iter().any(|o| matches!(o, TermOp::ClearFromCursorDown)));
    }

    #[test]
    fn surgical_parks_cursor_on_input_line() {
        // Same live height, caret rows_up=1 → after the in-place rewrite the
        // cursor must rest on the LAST live row before parking.
        let prev = surgical_frame(
            3,
            1,
            4,
            vec![
                ("line", Region::InputContent),
                ("bot", Region::InputChrome),
                ("status", Region::Status),
            ],
        );
        let next = surgical_frame(
            3,
            1,
            5,
            vec![
                ("line a", Region::InputContent),
                ("bot", Region::InputChrome),
                ("status", Region::Status),
            ],
        );
        let (ops, _) = repaint(&prev, &next, EmissionState::default(), 20);
        // Park: MoveUp(rows_up=1) then MoveToColumn(col=5) must be the tail,
        // following the body writes.
        assert!(ops.iter().any(|o| matches!(o, TermOp::MoveUp(1))));
        let last = ops.last().unwrap();
        assert!(matches!(last, TermOp::ShowCursor));
        assert!(
            ops.iter().any(|o| matches!(o, TermOp::MoveToColumn(5))),
            "caret col not parked: {ops:?}"
        );
    }

    #[test]
    fn surgical_identical_live_region_only_repositions_caret() {
        // When the live region is textually identical but the caret column
        // moves (space-padded input), no row is rewritten, but the caret is
        // still re-parked. Regression for the [Pop, Push(' ')] proptest seed
        // where the old no-op early-return left the cursor on the wrong column.
        let prev = surgical_frame(
            5,
            2,
            4,
            vec![
                ("chrome-a", Region::InputChrome),
                ("chrome-top", Region::InputChrome),
                ("│ ›      ", Region::InputContent),
                ("chrome-bot", Region::InputChrome),
                ("status", Region::Status),
            ],
        );
        let next = surgical_frame(
            5,
            2,
            5,
            vec![
                ("chrome-a", Region::InputChrome),
                ("chrome-top", Region::InputChrome),
                ("│ ›      ", Region::InputContent),
                ("chrome-bot", Region::InputChrome),
                ("status", Region::Status),
            ],
        );
        let (ops, _) = repaint(&prev, &next, EmissionState::default(), 20);
        // No changed row → no ClearLine (nothing erased/rewritten).
        assert!(!ops.iter().any(|o| matches!(o, TermOp::ClearLine)));
        // But the caret must still land on the new column.
        assert!(ops.iter().any(|o| matches!(o, TermOp::MoveToColumn(5))));
    }

    #[test]
    fn surgical_falls_back_to_full_when_live_region_overflows_terminal() {
        // live_height exceeds terminal_height → the in-place traversal would
        // scroll; must fall back to the full clear+rewrite path.
        let prev = surgical_frame(20, 10, 4, vec![("row", Region::InputContent)]);
        let next = surgical_frame(20, 10, 5, vec![("row a", Region::InputContent)]);
        let (ops, _) = repaint(&prev, &next, EmissionState::default(), 10);
        assert!(
            ops.iter().any(|o| matches!(o, TermOp::ClearFromCursorDown)),
            "expected full-path clear, got: {ops:?}"
        );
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

        // Reference: the legacy CRLF write.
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
