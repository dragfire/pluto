//! Terminal backend. The UI never touches
//! Crossterm directly; it writes structured `RenderLine`s and semantic
//! `TerminalCommand`s to a `Backend`. The Crossterm implementation encodes them
//! to bytes; the test implementation is a pure in-memory model.

use std::io::{BufWriter, Write};

use crate::render::{RenderLine, encode_line};

/// Semantic terminal operations. The backend translates these into ANSI /
/// Crossterm operations. Line content is carried exclusively through
/// `Backend::write` as structured `RenderLine`s (span + style), never as
/// opaque pre-styled strings and never in a command.
///
/// Ordinary surgical updates retain relative movement. Resize previews and
/// reconstruction use absolute movement plus an explicit scroll region so
/// finalized history cannot push the live viewport through the main buffer.
#[derive(Debug, Clone, PartialEq)]
pub enum TerminalCommand {
    BeginSynchronizedUpdate,
    EndSynchronizedUpdate,
    HideCursor,
    ShowCursor,
    /// Move to a zero-based absolute cell.
    MoveTo {
        column: u16,
        row: u16,
    },
    /// Move up `rows` lines from the current cursor row.
    MoveUp(u16),
    /// Move to an absolute column within the current row.
    MoveToColumn(u16),
    /// Advance with a real CRLF; at the bottom this scrolls the region into
    /// scrollback. A cursor-only CNL sequence is not sufficient for the
    /// natural-scroll main-buffer contract. Emitted between body lines, never
    /// after the final line.
    NewLine,
    /// Set DECSTBM margins. `bottom` is the zero-based exclusive row bound.
    SetScrollRegion {
        top: u16,
        bottom: u16,
    },
    ResetScrollRegion,
    ClearVisible,
    ClearVisibleAndScrollback,
    Clear(ClearMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearMode {
    /// Erase from the cursor to the end of the display (`ESC[J`).
    ///
    /// Not usable for repainting the main buffer. Issued at the home cell it
    /// erases the whole display, and a terminal performs that by moving the
    /// visible rows into scrollback rather than discarding them — so a repaint
    /// that rewinds to row zero appends a copy of the screen to the transcript
    /// every frame. Sweep the rows the repaint actually owns with
    /// `CurrentLine` instead; `VirtualTerminal` models the scrollback move so
    /// the driver tests can see the difference.
    FromCursorDown,
    /// Erase a row before a surgical in-place rewrite, preventing stale tail
    /// cells when the replacement is shorter.
    CurrentLine,
}

/// The terminal boundary the UI renders to. Line content flows through
/// `write`, cursor/screen state through `command`, and buffered output is
/// committed with `flush`. The driver never queries size — frames arrive
/// pre-compiled with explicit dimensions, and the controller reads the real
/// terminal size directly.
pub trait Backend {
    /// `Debug` so a failure can be reported. Without it a backend error can
    /// only be propagated or dropped, and the driver's best-effort cleanup
    /// path has nothing to say when it drops one.
    type Error: std::fmt::Debug;

    /// Perform a non-text cursor/screen operation.
    fn command(&mut self, command: TerminalCommand) -> Result<(), Self::Error>;

    /// Write one styled line at the current cursor position.
    fn write(&mut self, line: &RenderLine) -> Result<(), Self::Error>;

    /// Flush any buffered bytes/state.
    fn flush(&mut self) -> Result<(), Self::Error>;
}

/// Real production backend onto the current terminal. Encodes semantic
/// `TerminalCommand`s into ANSI/Crossterm operations on the given writer.
///
/// Constructed by the normal runtime path and also exercised by integration
/// tests over an in-memory writer (`CrosstermBackend<Vec<u8>>`).
#[derive(Debug)]
pub struct CrosstermBackend<W: Write> {
    out: BufWriter<W>,
    synchronized: bool,
    status: Option<crate::program_status::Report>,
}

impl CrosstermBackend<std::io::Stdout> {
    /// Production: bound to the real terminal.
    pub fn new() -> Self {
        Self::with_writer(std::io::stdout())
    }
}

impl Default for CrosstermBackend<std::io::Stdout> {
    fn default() -> Self {
        Self::new()
    }
}

impl<W: Write> CrosstermBackend<W> {
    /// Backend over an explicit writer (tests, pipes).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_writer(writer: W) -> Self {
        Self {
            out: BufWriter::new(writer),
            synchronized: false,
            status: None,
        }
    }

    /// Emit outside a frame transaction, retaining cleanup for unwinding exits.
    pub fn program_status(&mut self, report: crate::program_status::Report) -> std::io::Result<()> {
        if self.synchronized {
            return Err(std::io::Error::other(
                "status requested during synchronized update",
            ));
        }
        self.status = Some(report);
        if let Some(report) = &self.status {
            self.out.write_all(report.as_bytes())?;
        }
        self.out.flush()
    }

    pub fn clear_program_status(&mut self) -> std::io::Result<()> {
        if let Some(report) = self.status.take() {
            if self.synchronized {
                self.out.write_all(b"\x1b[?2026l")?;
                self.synchronized = false;
            }
            self.out.write_all(report.clear_bytes())?;
            self.out.flush()?;
        }
        Ok(())
    }
}

impl<W: Write> Drop for CrosstermBackend<W> {
    fn drop(&mut self) {
        if let Err(error) = self.clear_program_status() {
            tracing::debug!(%error, "could not clear terminal program status");
        }
    }
}

type BError = std::io::Error;

impl<W: Write> Backend for CrosstermBackend<W> {
    type Error = BError;

    /// Write one styled line from the current cursor position. The structured
    /// `RenderLine` is encoded here; geometry is invariant to the styling.
    fn write(&mut self, line: &RenderLine) -> Result<(), Self::Error> {
        write!(self.out, "{}", encode_line(line))
    }

    /// Translate a semantic command into Crossterm (ANSI) operations.
    fn command(&mut self, command: TerminalCommand) -> Result<(), Self::Error> {
        use crossterm::{cursor, queue, terminal};
        match command {
            TerminalCommand::BeginSynchronizedUpdate => {
                self.synchronized = true;
                queue!(self.out, terminal::BeginSynchronizedUpdate)?
            }
            TerminalCommand::EndSynchronizedUpdate => {
                queue!(self.out, terminal::EndSynchronizedUpdate)?;
                self.synchronized = false;
            }
            TerminalCommand::HideCursor => queue!(self.out, cursor::Hide)?,
            TerminalCommand::ShowCursor => queue!(self.out, cursor::Show)?,
            TerminalCommand::MoveTo { column, row } => {
                queue!(self.out, cursor::MoveTo(column, row))?
            }
            TerminalCommand::MoveUp(rows) => queue!(self.out, cursor::MoveUp(rows))?,
            TerminalCommand::MoveToColumn(column) => {
                queue!(self.out, cursor::MoveToColumn(column))?
            }
            // CNL (`CSI 1 E`) only moves the cursor on some terminals; it does
            // not reliably perform the LF scroll operation needed by the main
            // buffer. Use the same CRLF vocabulary as the legacy renderer.
            TerminalCommand::NewLine => write!(self.out, "\r\n")?,
            TerminalCommand::SetScrollRegion { top, bottom } => {
                write!(self.out, "\x1b[{};{}r", top.saturating_add(1), bottom)?
            }
            TerminalCommand::ResetScrollRegion => write!(self.out, "\x1b[r")?,
            TerminalCommand::ClearVisible => queue!(
                self.out,
                cursor::MoveTo(0, 0),
                terminal::Clear(terminal::ClearType::All),
                cursor::MoveTo(0, 0)
            )?,
            TerminalCommand::ClearVisibleAndScrollback => {
                write!(self.out, "\x1b[r\x1b[0m")?;
                queue!(
                    self.out,
                    cursor::MoveTo(0, 0),
                    terminal::Clear(terminal::ClearType::All),
                    terminal::Clear(terminal::ClearType::Purge),
                    cursor::MoveTo(0, 0)
                )?
            }
            TerminalCommand::Clear(ClearMode::FromCursorDown) => queue!(
                self.out,
                terminal::Clear(terminal::ClearType::FromCursorDown)
            )?,
            TerminalCommand::Clear(ClearMode::CurrentLine) => {
                queue!(self.out, terminal::Clear(terminal::ClearType::CurrentLine))?
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.out.flush()
    }
}

#[cfg(test)]
mod encoder_tests {
    use super::{Backend, ClearMode, CrosstermBackend, TerminalCommand};
    use crate::driver::FrameDriver;
    use crate::geometry::Size;
    use crate::render::{Region, RenderFrame, RenderLine};

    fn encoded(ops: &[TerminalCommand], line: Option<&RenderLine>) -> String {
        let mut backend = CrosstermBackend::with_writer(Vec::new());
        for op in ops {
            backend.command(op.clone()).unwrap();
        }
        if let Some(line) = line {
            backend.write(line).unwrap();
        }
        backend.flush().unwrap();
        let bytes = std::mem::take(backend.out.get_mut());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn cursor_commands_encode_to_ansi() {
        let rendered = encoded(
            &[
                TerminalCommand::HideCursor,
                TerminalCommand::MoveUp(3),
                TerminalCommand::MoveToColumn(5),
                TerminalCommand::ShowCursor,
            ],
            None,
        );
        assert!(rendered.contains("\x1b[?25l"), "hide cursor: {rendered:?}");
        assert!(rendered.contains("\x1b[?25h"), "show cursor: {rendered:?}");
        assert!(rendered.contains("\x1b["), "move uses ANSI: {rendered:?}");
        assert!(!rendered.is_empty());
    }

    #[test]
    fn newline_encodes_to_scrolling_crlf() {
        let rendered = encoded(&[TerminalCommand::NewLine], None);
        assert_eq!(rendered, "\r\n");
    }

    #[test]
    fn clear_encodes_by_mode() {
        let from_down = encoded(&[TerminalCommand::Clear(ClearMode::FromCursorDown)], None);
        assert!(from_down.contains("\x1b["), "clear: {from_down:?}");
        let line = encoded(&[TerminalCommand::Clear(ClearMode::CurrentLine)], None);
        assert!(!line.is_empty());
    }

    #[test]
    fn line_write_is_plain_for_unstyled_text() {
        let line = RenderLine::new(Region::Live, "payload");
        assert_eq!(encoded(&[], Some(&line)), "payload");
    }

    /// Integration: the frame driver drives the real Crossterm encoder end to
    /// end. Three body lines must produce exactly two CRLF advances and no
    /// trailing advance after the final line — the byte stream shows the full
    /// semantic sequence (hide → clear → write/NewLine/write → show).
    #[test]
    fn new_driver_renders_structured_lines_through_crossterm_backend() {
        let backend = CrosstermBackend::with_writer(Vec::new());
        let mut driver = FrameDriver::new(backend);
        let frame = RenderFrame {
            lines: vec![
                RenderLine::new(Region::Live, "alpha"),
                RenderLine::new(Region::Live, "beta"),
                RenderLine::new(Region::Live, "gamma"),
            ],
            cursor: None,
            viewport: Size::new(40, 3),
        };
        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();

        // render() flushed, so the bytes live in the inner writer.
        let bytes = std::mem::take(driver.backend_mut().out.get_mut());
        let rendered = String::from_utf8_lossy(&bytes).into_owned();
        assert!(rendered.contains("\x1b[?25l"), "hide cursor: {rendered:?}");
        assert!(rendered.contains("alpha"), "body line 1: {rendered:?}");
        assert!(rendered.contains("beta"), "body line 2: {rendered:?}");
        assert!(rendered.contains("gamma"), "body line 3: {rendered:?}");
        assert_eq!(rendered.matches("\r\n").count(), 2);
        assert!(
            rendered.contains("gamma\x1b[?25h\x1b[?2026l"),
            "no advance after the final line: {rendered:?}"
        );
    }

    /// Protocol-boundary regression: `TerminalCommand::NewLine` must encode as
    /// a genuine scrolling advance, so that emitting more rows than the screen
    /// holds makes an independent terminal emulator push the overflow into
    /// scrollback. Testing only `Backend<VirtualTerminal>` would miss a
    /// cursor-only newline encoding that looks like a scrolling newline to the
    /// model.
    ///
    /// Driven at the encoder, not through the driver: which rows the driver
    /// *chooses* to advance through is a dispatch decision (only cement may
    /// scroll — see `regression_seeds::overtall_unsplittable_stream_leaks_no_live_rows_into_scrollback`),
    /// and this test is about the byte encoding alone.
    #[test]
    fn newline_command_scrolls_rows_into_vt100_scrollback() {
        let mut backend = CrosstermBackend::with_writer(Vec::new());
        for (index, text) in ["cement-1", "cement-2", "cement-3", "cement-4", "cement-5"]
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                backend.command(TerminalCommand::NewLine).unwrap();
            }
            backend
                .write(&RenderLine::new(Region::Cement, text))
                .unwrap();
        }
        backend.flush().unwrap();

        let bytes = std::mem::take(backend.out.get_mut());
        let mut parser = vt100::Parser::new(3, 40, 32);
        parser.process(&bytes);

        parser.screen_mut().set_scrollback(usize::MAX);
        assert!(
            parser.screen().scrollback() > 0,
            "body rows did not enter scrollback; bytes={bytes:?}"
        );
    }

    #[test]
    fn explicit_resize_protocol_has_exact_ansi_encoding() {
        let bytes = encoded(
            &[
                TerminalCommand::BeginSynchronizedUpdate,
                TerminalCommand::HideCursor,
                TerminalCommand::MoveTo { column: 4, row: 2 },
                TerminalCommand::SetScrollRegion { top: 0, bottom: 7 },
                TerminalCommand::ResetScrollRegion,
                TerminalCommand::ClearVisibleAndScrollback,
                TerminalCommand::ShowCursor,
                TerminalCommand::EndSynchronizedUpdate,
            ],
            None,
        );
        assert_eq!(
            bytes,
            concat!(
                "\u{1b}[?2026h",
                "\u{1b}[?25l",
                "\u{1b}[3;5H",
                "\u{1b}[1;7r",
                "\u{1b}[r",
                "\u{1b}[r\u{1b}[0m\u{1b}[1;1H\u{1b}[2J\u{1b}[3J\u{1b}[1;1H",
                "\u{1b}[?25h",
                "\u{1b}[?2026l",
            )
        );
    }
}

/// In-memory backend that records the semantic write stream — the target for
/// UI tests that must not touch a real terminal.
#[cfg(test)]
pub mod test {
    use super::{Backend, TerminalCommand};
    use crate::render::Region;
    use crate::render::{RenderLine, encode_line};

    /// Records the exact lines + display widths it received.
    #[derive(Debug, Clone, Default)]
    pub struct TestBackend {
        pub lines: Vec<RenderLine>,
        pub commands: Vec<TerminalCommand>,
    }

    impl TestBackend {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl Backend for TestBackend {
        type Error = std::io::Error;

        fn write(&mut self, line: &RenderLine) -> Result<(), Self::Error> {
            self.lines.push(line.clone());
            Ok(())
        }

        fn command(&mut self, command: TerminalCommand) -> Result<(), Self::Error> {
            self.commands.push(command);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[test]
    fn test_backend_records_styled_lines_semantically() {
        let mut backend = TestBackend::new();
        let line = RenderLine::new(Region::Live, "hi").clone();
        backend.write(&line).unwrap();
        assert_eq!(backend.lines.len(), 1);
        // No ANSI leak into the recorded model; encoding is a separate step.
        assert_eq!(encode_line(&backend.lines[0]), "hi");
    }
}
