//! Terminal backend (UI_FRAMEWORK_PLAN.md, Phase 4 & 10). The UI never touches
//! Crossterm directly; it writes structured `RenderLine`s and semantic
//! `TerminalCommand`s to a `Backend`. The Crossterm implementation encodes them
//! to bytes; the test implementation is a pure in-memory model.

use std::io::{BufWriter, Write};

use crate::ui::render::{RenderLine, encode_line};

/// The rendering policy a backend runs under. The current product behaviour is
/// main-buffer natural scrollback; alternate-screen is a future policy, not
/// something generic render code keeps implicitly.
#[allow(dead_code)] // TODO(framework, phase 10): alternate-screen policy for the production stdout backend
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenMode {
    MainBufferScrollback,
    AlternateScreen,
}

/// Static terminal capabilities the renderer can query to adapt. Not yet
/// consumed: capability detection is deferred until the production stdout
/// backend (phase 10) needs to adapt to the real terminal.
#[allow(dead_code)] // TODO(framework, phase 10): consumed by capability-adaptive rendering
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCapabilities {
    pub true_color: bool,
    pub unicode: bool,
    pub alternate_screen: bool,
    pub mouse: bool,
}

impl Default for TerminalCapabilities {
    fn default() -> Self {
        Self {
            true_color: true,
            unicode: true,
            alternate_screen: false,
            mouse: false,
        }
    }
}

/// Semantic terminal operations. The backend translates these into ANSI /
/// Crossterm operations. Line content is carried exclusively through
/// `Backend::write` as structured `RenderLine`s (span + style), never as
/// opaque pre-styled strings and never in a command.
///
/// Cursor movement is relative (`MoveUp` / `MoveToColumn` / `NewLine`), never
/// absolute-row, because on a natural-scroll main buffer the frame compiler
/// only knows the caret's distance up from the last live row (see
/// `render::CursorTarget`); the absolute row would shift as lines scroll. This
/// mirrors the language the legacy `TermOp` renderer already proved under
/// proptest.
#[derive(Debug, Clone, PartialEq)]
pub enum TerminalCommand {
    HideCursor,
    ShowCursor,
    /// Move up `rows` lines from the current cursor row.
    MoveUp(u16),
    /// Move to an absolute column within the current row.
    MoveToColumn(u16),
    /// Advance with a real CRLF; at the bottom this scrolls the region into
    /// scrollback. A cursor-only CNL sequence is not sufficient for the
    /// natural-scroll main-buffer contract. Emitted between body lines, never
    /// after the final line.
    NewLine,
    Clear(ClearMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearMode {
    FromCursorDown,
    /// Mirror of the legacy surgical `ClearLine`: the new driver only does
    /// full redraws (`FromCursorDown`), so single-line clears are not emitted.
    #[allow(dead_code)] // TODO(framework): surgical/in-place emission in the new driver
    CurrentLine,
}

/// The terminal boundary the UI renders to. Line content flows through
/// `write`, cursor/screen state through `command`, and buffered output is
/// committed with `flush`. The driver never queries size — frames arrive
/// pre-compiled with explicit dimensions, and the controller reads the real
/// terminal size directly.
pub trait Backend {
    type Error;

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
pub struct CrosstermBackend<W: Write> {
    out: BufWriter<W>,
}

impl CrosstermBackend<std::io::Stdout> {
    /// Production: bound to the real terminal.
    pub fn new() -> Self {
        Self {
            out: BufWriter::new(std::io::stdout()),
        }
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
            TerminalCommand::HideCursor => queue!(self.out, cursor::Hide)?,
            TerminalCommand::ShowCursor => queue!(self.out, cursor::Show)?,
            TerminalCommand::MoveUp(rows) => queue!(self.out, cursor::MoveUp(rows))?,
            TerminalCommand::MoveToColumn(column) => {
                queue!(self.out, cursor::MoveToColumn(column))?
            }
            // CNL (`CSI 1 E`) only moves the cursor on some terminals; it does
            // not reliably perform the LF scroll operation needed by the main
            // buffer. Use the same CRLF vocabulary as the legacy renderer.
            TerminalCommand::NewLine => write!(self.out, "\r\n")?,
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
    use crate::ui::render::{Region, RenderLine};

    fn encoded(ops: &[TerminalCommand], line: Option<&RenderLine>) -> String {
        let mut backend = CrosstermBackend::with_writer(Vec::new());
        for op in ops {
            backend.command(op.clone()).unwrap();
        }
        if let Some(line) = line {
            backend.write(line).unwrap();
        }
        backend.flush().unwrap();
        let bytes = backend.out.into_inner().unwrap();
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

    /// Integration: the new driver drives the real Crossterm encoder end to
    /// end. Three body lines must produce exactly two CRLF advances and no
    /// trailing advance after the final line — the byte stream shows the full
    /// semantic sequence (hide → clear → write/NewLine/write → show).
    #[test]
    fn new_driver_renders_structured_lines_through_crossterm_backend() {
        use crate::ui::render::{Region, RenderFrame, RenderLine};
        use crate::ui::shadow::NewDriver;

        let backend = CrosstermBackend::with_writer(Vec::new());
        let mut driver = NewDriver::new(backend);
        let frame = RenderFrame {
            lines: vec![
                RenderLine::new(Region::Live, "alpha"),
                RenderLine::new(Region::Live, "beta"),
                RenderLine::new(Region::Live, "gamma"),
            ],
            cursor: None,
            viewport: crate::ui::geometry::Size::new(40, 3),
        };
        driver.render(&frame, &RenderFrame::default()).unwrap();

        // render() flushed, so the bytes live in the inner writer.
        let bytes = std::mem::take(driver.backend_mut().out.get_mut());
        let rendered = String::from_utf8_lossy(&bytes).into_owned();
        assert!(rendered.contains("\x1b[?25l"), "hide cursor: {rendered:?}");
        assert!(rendered.contains("alpha"), "body line 1: {rendered:?}");
        assert!(rendered.contains("beta"), "body line 2: {rendered:?}");
        assert!(rendered.contains("gamma"), "body line 3: {rendered:?}");
        assert_eq!(rendered.matches("\r\n").count(), 2);
        assert!(
            rendered.ends_with("gamma\x1b[?25h"),
            "no advance after the final line: {rendered:?}"
        );
    }

    /// Protocol-boundary regression: the bytes emitted by the real backend
    /// must make an independent terminal emulator scroll rows into scrollback.
    /// Testing only `Backend<VirtualTerminal>` would miss a cursor-only
    /// newline encoding that looks like a scrolling newline to the model.
    #[test]
    fn new_driver_scrolls_cemented_rows_in_vt100() {
        use crate::ui::render::{Region, RenderFrame, RenderLine};
        use crate::ui::shadow::NewDriver;

        let backend = CrosstermBackend::with_writer(Vec::new());
        let mut driver = NewDriver::new(backend);
        let frame = RenderFrame {
            lines: ["cement-1", "cement-2", "cement-3", "live-1", "live-2"]
                .into_iter()
                .map(|text| RenderLine::new(Region::Live, text))
                .collect(),
            cursor: None,
            viewport: crate::ui::geometry::Size::new(40, 3),
        };
        driver.render(&frame, &RenderFrame::default()).unwrap();

        let bytes = std::mem::take(driver.backend_mut().out.get_mut());
        let mut parser = vt100::Parser::new(3, 40, 32);
        parser.process(&bytes);

        parser.screen_mut().set_scrollback(usize::MAX);
        assert!(
            parser.screen().scrollback() > 0,
            "body rows did not enter scrollback; bytes={bytes:?}"
        );
    }
}

/// In-memory backend that records the semantic write stream — the target for
/// UI tests that must not touch a real terminal.
#[cfg(test)]
pub mod test {
    use super::{Backend, TerminalCommand};
    use crate::ui::render::Region;
    use crate::ui::render::{RenderLine, encode_line};

    /// Records the exact lines + display widths it received.
    #[derive(Clone, Default)]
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

    #[test]
    fn backend_is_mode_explicit() {
        use super::ScreenMode;
        assert_ne!(
            ScreenMode::MainBufferScrollback,
            ScreenMode::AlternateScreen
        );
    }
}
