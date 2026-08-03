//! Runtime dual-path shadow mode (UI_FRAMEWORK_PLAN.md, Phase 9).
//!
//! The legacy renderer stays the live oracle. In shadow mode the legacy
//! pipeline draws through a `TeeSink` so its exact op stream also lands in a
//! shadow `VirtualTerminal` (A). Independently, the new pipeline
//! (`FrameCompiler` + `ScrollbackPlanner` + `NewDriver`) renders the SAME
//! normalized screen into a second shadow `VirtualTerminal` (B). Every frame
//! the two shadow terminals are compared — visible rows, cursor, cursor
//! visibility, scrollback — and any divergence is logged as structured
//! diagnostics while the legacy output remains authoritative.
//!
//! ```text
//!                    ┌────────────────────► TeeSink ──► stdout (authoritative)
//! Screen ─ normalize ─┤
//!                    └────────────────────► VirtualTerminal A ─┐
//!                     FrameCompiler ─► NewDriver ─► VirtualTerminal B ─┤ compare
//! ```

use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::backend::{Backend, ClearMode, TerminalCommand};
use crate::ui::command::CommandRegistry;
use crate::ui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use crate::ui::geometry::Size;
use crate::ui::model::Screen;
use crate::ui::render::{Region, RenderFrame, RenderLine, encode_line};
use crate::ui::term::VirtualTerminal;

/// Renders a compiled frame onto any `Backend` through the new pipeline. This
/// is a plain full redraw (rewind → clear down → emit append++live_tail →
/// park), deliberately simpler than the legacy surgical diff; shadow mode only
/// asserts that both paths converge to the same terminal state, not that they
/// rewrite identically.
///
/// The driver is generic over the terminal boundary: line content goes through
/// `Backend::write` (one structured `RenderLine` per body row, advanced with
/// `TerminalCommand::NewLine` between rows — never after the final row), while
/// cursor/screen state goes through `Backend::command`. The runtime shadow
/// binds it to `VirtualTerminal`; a `CrosstermBackend` is the production shape.
pub struct NewDriver<B> {
    backend: B,
    emission: EmissionState,
}

impl<B: Backend> NewDriver<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            emission: EmissionState::default(),
        }
    }

    /// The backend this driver renders into, for shadow sampling.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutable backend access (runtime clear-and-repaint resize).
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn render(&mut self, frame: &RenderFrame, prev: &RenderFrame) -> Result<(), B::Error> {
        let plan = plan_scrollback(frame, &mut self.emission);

        self.backend.command(TerminalCommand::HideCursor)?;

        let prev_live = live_lines(prev);
        let next_live = live_lines(frame);
        let surgical = plan.append.is_empty()
            && prev_live.len() == next_live.len()
            && next_live.len() <= frame.viewport.height as usize
            && prev.cursor.is_some()
            && frame.cursor.is_some();

        if surgical {
            self.render_surgical(frame, prev, prev_live, next_live)?;
        } else {
            self.render_full(frame, prev, &plan)?;
        }

        self.backend.command(TerminalCommand::ShowCursor)?;
        self.backend.flush()?;
        Ok(())
    }

    fn render_full(
        &mut self,
        frame: &RenderFrame,
        prev: &RenderFrame,
        plan: &crate::ui::render::ScrollbackPlan,
    ) -> Result<(), B::Error> {
        // 1. Rewind to the top of the live body (distance derived from `prev`'s
        //    caret, mirroring legacy repaint_full).
        let prev_live = live_count(prev);
        let rewind = match prev.cursor {
            Some(c) => prev_live
                .saturating_sub(1)
                .saturating_sub(c.rows_up as usize),
            None => prev_live.saturating_sub(1),
        };
        self.backend.command(TerminalCommand::MoveToColumn(0))?;
        if rewind > 0 {
            self.backend
                .command(TerminalCommand::MoveUp(rewind as u16))?;
        }
        self.backend
            .command(TerminalCommand::Clear(ClearMode::FromCursorDown))?;

        // 2. Emit the body in terminal order (new cement then live tail): one
        //    structured line per row, advancing between rows — never after the
        //    final row, so the terminal cursor rests on the last body row.
        let body: Vec<&RenderLine> = plan.append.iter().chain(plan.live_tail.iter()).collect();
        for (idx, line) in body.iter().enumerate() {
            if idx > 0 {
                self.backend.command(TerminalCommand::NewLine)?;
            }
            self.backend.write(line)?;
        }

        self.park(frame)?;
        Ok(())
    }

    fn render_surgical(
        &mut self,
        frame: &RenderFrame,
        prev: &RenderFrame,
        prev_live: &[RenderLine],
        next_live: &[RenderLine],
    ) -> Result<(), B::Error> {
        let first_changed = prev_live
            .iter()
            .zip(next_live)
            .position(|(left, right)| encode_line(left) != encode_line(right))
            .unwrap_or(next_live.len());
        let rewind = prev
            .cursor
            .map(|cursor| {
                prev_live
                    .len()
                    .saturating_sub(1)
                    .saturating_sub(cursor.rows_up as usize)
            })
            .unwrap_or(0);
        if rewind > 0 {
            self.backend
                .command(TerminalCommand::MoveUp(rewind as u16))?;
        }
        self.backend.command(TerminalCommand::MoveToColumn(0))?;

        let advance_to_first = first_changed.min(next_live.len().saturating_sub(1));
        for _ in 0..advance_to_first {
            self.backend.command(TerminalCommand::NewLine)?;
        }
        for (index, line) in next_live.iter().enumerate().skip(first_changed) {
            if prev_live.get(index) != Some(line) {
                self.backend
                    .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
                self.backend.write(line)?;
            }
            if index + 1 < next_live.len() {
                self.backend.command(TerminalCommand::NewLine)?;
            }
        }
        self.park(frame)?;
        Ok(())
    }

    fn park(&mut self, frame: &RenderFrame) -> Result<(), B::Error> {
        if let Some(c) = frame.cursor {
            if c.rows_up > 0 {
                self.backend.command(TerminalCommand::MoveUp(c.rows_up))?;
            }
            self.backend
                .command(TerminalCommand::MoveToColumn(c.column))?;
        }
        Ok(())
    }
}

fn live_lines(frame: &RenderFrame) -> &[RenderLine] {
    let first_live = frame
        .lines
        .iter()
        .position(|line| line.region != Region::Cement)
        .unwrap_or(frame.lines.len());
    let live = &frame.lines[first_live..];
    debug_assert!(live.iter().all(|line| line.region != Region::Cement));
    live
}

/// Count of non-cemented (live) lines in a frame.
pub fn live_count(frame: &RenderFrame) -> usize {
    frame
        .lines
        .iter()
        .filter(|l| l.region != Region::Cement)
        .count()
}

/// Final terminal state snapshot used for shadow comparison: terminal
/// dimensions, visible rows, cursor, cursor visibility, and scrollback.
#[derive(Debug, PartialEq, Eq)]
pub struct TerminalState {
    pub dimensions: (u16, u16),
    pub visible: Vec<String>,
    pub cursor: (u16, u16),
    pub cursor_hidden: bool,
    pub scrollback: Vec<String>,
}

impl TerminalState {
    pub fn sample(term: &VirtualTerminal) -> Self {
        Self {
            dimensions: term.dimensions(),
            visible: term.visible_lines(),
            cursor: term.cursor(),
            cursor_hidden: term.cursor_hidden(),
            scrollback: term.scrollback_lines(),
        }
    }
}

/// Index of the first visible row where `a` and `b` differ, or `None` when the
/// visible regions are equal. Used to keep divergence logs targeted.
fn first_visible_diff(a: &[String], b: &[String]) -> Option<usize> {
    a.iter()
        .zip(b.iter())
        .position(|(x, y)| x != y)
        .or_else(|| (a.len() != b.len()).then_some(a.len().min(b.len())))
}

/// Read-only snapshot of the runtime shadow controller's counters. Plain DTO;
/// produced by `ShadowController::diagnostics`. Consumed by tests today and by
/// the dev-only diagnostic surface; nothing in the ordinary status-line
/// rendering reads it, so the bin build silences the otherwise-dead surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // dev-only diagnostic surface
pub struct ShadowDiagnostics {
    /// Frames observed so far (the frame index in divergence logs).
    pub frames: u64,
    /// Number of frames that diverged between the two shadow terminals.
    pub divergences: u64,
}

/// Runtime shadow controller: owns the new-pipeline shadow terminal B, renders
/// the normalized screen into it every frame, and compares it against the
/// legacy shadow terminal A (captured by `TeeSink`). Divergence never
/// terminates the run and never touches stdout; it is logged as structured
/// diagnostics and counted for a dev-only diagnostic surface.
pub struct ShadowController {
    compiler: FrameCompiler,
    driver: NewDriver<VirtualTerminal>,
    prev_b: RenderFrame,
    /// Frames observed so far (the frame index in divergence logs).
    frames: u64,
    /// Number of frames that diverged between the two shadow terminals.
    divergences: u64,
}

impl ShadowController {
    pub fn new(theme: Theme, width: u16, height: u16) -> Self {
        Self {
            compiler: FrameCompiler::new(MadSkin::default(), theme),
            driver: NewDriver::new(VirtualTerminal::new(width, height)),
            prev_b: RenderFrame::default(),
            frames: 0,
            divergences: 0,
        }
    }

    /// Replace the active theme for the new pipeline.
    pub fn set_theme(&mut self, theme: Theme) {
        self.compiler.set_theme(theme);
    }

    /// Handle a clear-and-repaint resize: resize shadow B and forget previous
    /// geometry so the next render is a full redraw. `legacy` shadow A must be
    /// resized by the caller through `TeeSink::shadow_mut` beforehand.
    pub fn on_resize(&mut self, width: u16, height: u16) {
        self.driver.backend_mut().resize(width, height);
        self.prev_b = RenderFrame::default();
    }

    /// Divergence counters since creation. Diagnostic only — never shown in the
    /// ordinary status-line rendering; tests assert on it, and a dev-only
    /// diagnostic surface reads it.
    #[cfg_attr(not(test), allow(dead_code))] // dev-only diagnostic surface
    pub fn diagnostics(&self) -> ShadowDiagnostics {
        ShadowDiagnostics {
            frames: self.frames,
            divergences: self.divergences,
        }
    }

    /// Render the (already normalized, possibly cemented) screen through the
    /// new pipeline into shadow B, then compare with the legacy shadow A. A
    /// render failure is logged and the comparison is skipped — shadow mode
    /// must never terminate the run.
    pub fn observe(
        &mut self,
        screen: &Screen,
        size: Size,
        legacy: &VirtualTerminal,
        registry: &CommandRegistry,
    ) {
        let frame = self.compiler.compile_with_registry(screen, size, registry);
        if let Err(error) = self.driver.render(&frame, &self.prev_b) {
            tracing::error!(
                error = %error,
                event = self.frames,
                "new pipeline failed to render shadow B; skipping comparison",
            );
            self.prev_b = RenderFrame::default();
            self.frames += 1;
            return;
        }
        self.prev_b = frame;

        let a = TerminalState::sample(legacy);
        let b = TerminalState::sample(self.driver.backend());
        if a != b {
            self.divergences += 1;
            let legacy_row =
                first_visible_diff(&a.visible, &b.visible).and_then(|i| a.visible.get(i).cloned());
            let shadow_row =
                first_visible_diff(&a.visible, &b.visible).and_then(|i| b.visible.get(i).cloned());
            tracing::error!(
                event = self.frames,
                width = size.width,
                height = size.height,
                legacy_dimensions = ?a.dimensions,
                shadow_dimensions = ?b.dimensions,
                legacy_cursor = ?a.cursor,
                shadow_cursor = ?b.cursor,
                legacy_cursor_hidden = a.cursor_hidden,
                shadow_cursor_hidden = b.cursor_hidden,
                legacy_scrollback_rows = a.scrollback.len(),
                shadow_scrollback_rows = b.scrollback.len(),
                legacy_first_diff_row = legacy_row.as_deref().unwrap_or(""),
                shadow_first_diff_row = shadow_row.as_deref().unwrap_or(""),
                legacy_total = ?a,
                shadow_total = ?b,
                "shadow divergence: legacy and new pipelines disagree",
            );
        }
        self.frames += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{NewDriver, ShadowController};
    use crate::theme::Theme;
    use crate::ui::Renderer;
    use crate::ui::backend::{TerminalCommand, test::TestBackend};
    use crate::ui::geometry::Size;
    use crate::ui::model::Screen;
    use crate::ui::render::{Region, RenderFrame, RenderLine};
    use crate::ui::term::VirtualTerminal;

    /// Render `screen` through the legacy pipeline into a shadow terminal (the
    /// "legacy shadow A" a `TeeSink` would capture) and return the renderer
    /// holding it.
    fn draw_legacy(screen: &mut Screen, width: u16, height: u16) -> Renderer<VirtualTerminal> {
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(width, height), Theme::dark());
        renderer.draw(screen, width, height).unwrap();
        renderer
    }

    /// A screen rendered identically through both paths reports zero
    /// divergences (dimensions, visible rows, cursor, visibility, scrollback).
    #[test]
    fn identical_legacy_terminals_do_not_diverge() {
        let width = 40;
        let height = 12;
        let mut controller = ShadowController::new(Theme::dark(), width, height);
        let mut screen = Screen::new();
        for c in "hello".chars() {
            screen.push_char(c);
        }
        let renderer = draw_legacy(&mut screen, width, height);
        let registry = crate::ui::command::test_registry();
        controller.observe(
            &screen,
            Size::new(width, height),
            renderer.sink(),
            &registry,
        );
        assert_eq!(controller.diagnostics().divergences, 0);
    }

    /// A clear-and-repaint resize must not diverge: both shadow terminals are
    /// resized to the same dimensions and the next frame is a full redraw on
    /// both pipelines; the comparison includes terminal dimensions.
    #[test]
    fn resize_does_not_diverge() {
        let (w1, h1) = (40, 12);
        let (w2, h2) = (60, 16);
        let mut controller = ShadowController::new(Theme::dark(), w1, h1);
        let mut screen = Screen::new();
        for c in "hello world resize".chars() {
            screen.push_char(c);
        }
        screen.submit_input();

        let mut renderer = draw_legacy(&mut screen, w1, h1);
        let registry = crate::ui::command::test_registry();
        controller.observe(&screen, Size::new(w1, h1), renderer.sink(), &registry);
        assert_eq!(controller.diagnostics().divergences, 0);

        // Clear-and-repaint on both sides (legacy renderer + shadow A via the
        // TeeSink path, shadow B via the controller), then re-render.
        renderer.sink_mut().resize(w2, h2);
        renderer.reset_previous();
        controller.on_resize(w2, h2);
        renderer.draw(&mut screen, w2, h2).unwrap();
        controller.observe(&screen, Size::new(w2, h2), renderer.sink(), &registry);
        assert_eq!(controller.diagnostics().divergences, 0);
    }

    /// Three body lines emit exactly two `NewLine` commands — one between each
    /// adjacent pair — and the driver never advances after the final line.
    /// Line content is carried through `Backend::write`, one structured
    /// `RenderLine` per row, in order.
    #[test]
    fn driver_advances_between_body_lines_only() {
        let frame = RenderFrame {
            lines: vec![
                RenderLine::new(Region::Live, "alpha"),
                RenderLine::new(Region::Live, "beta"),
                RenderLine::new(Region::Live, "gamma"),
            ],
            cursor: None,
            viewport: crate::ui::geometry::Size::new(80, 24),
        };
        let mut driver = NewDriver::new(TestBackend::new());
        driver.render(&frame, &RenderFrame::default()).unwrap();

        let backend = driver.backend();
        let texts: Vec<String> = backend
            .lines
            .iter()
            .map(|l| l.spans[0].text().to_string())
            .collect();
        assert_eq!(texts, vec!["alpha", "beta", "gamma"]);
        let newlines = backend
            .commands
            .iter()
            .filter(|c| matches!(c, TerminalCommand::NewLine))
            .count();
        assert_eq!(newlines, 2, "one advance per line boundary");
        // The rewind/clear prefix is followed by the writes; the park+show
        // suffix trails the last write, so nothing advances past it.
        assert_eq!(backend.commands.last(), Some(&TerminalCommand::ShowCursor));
    }
}
