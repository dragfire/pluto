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
use crate::ui::frame::{EmissionState, FrameCompiler, complete_emission_state, plan_scrollback};
use crate::ui::geometry::{InlineViewport, Position, Size};
use crate::ui::model::Screen;
use crate::ui::render::{Region, RenderFrame, RenderIntent, RenderLine, encode_line};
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
    pending_resize: bool,
    viewport: InlineViewport,
    resize_reflow_max_rows: Option<usize>,
}

impl<B: Backend> NewDriver<B> {
    pub fn new(backend: B) -> Self {
        Self::with_viewport(backend, Size::new(1, 1), Position::new(0, 0), Some(10_000))
    }

    pub fn with_viewport(
        backend: B,
        size: Size,
        cursor: Position,
        resize_reflow_max_rows: Option<usize>,
    ) -> Self {
        Self {
            backend,
            emission: EmissionState::default(),
            pending_resize: false,
            viewport: InlineViewport::new(size, cursor),
            resize_reflow_max_rows,
        }
    }

    /// The backend this driver renders into, for shadow sampling.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutable backend access for runtime resize.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Coalesce resize events. Reconciliation is performed by the next render.
    pub fn on_resize(&mut self) {
        self.pending_resize = true;
    }

    pub fn render(&mut self, frame: &RenderFrame, prev: &RenderFrame) -> Result<(), B::Error> {
        self.render_with_intent(
            frame,
            prev,
            if self.pending_resize {
                RenderIntent::ResizeReflow
            } else {
                RenderIntent::Update
            },
            self.resize_reflow_max_rows,
        )
    }

    pub fn render_with_intent(
        &mut self,
        frame: &RenderFrame,
        prev: &RenderFrame,
        intent: RenderIntent,
        resize_reflow_max_rows: Option<usize>,
    ) -> Result<(), B::Error> {
        self.resize_reflow_max_rows = resize_reflow_max_rows;
        let intent = if self.pending_resize && intent == RenderIntent::Update {
            RenderIntent::ResizeReflow
        } else {
            intent
        };
        if intent == RenderIntent::ResizePreview {
            return self.render_explicit(frame, &[], false);
        }
        if intent == RenderIntent::ResizeReflow {
            let history = frame
                .lines
                .iter()
                .filter(|line| line.region == Region::Cement)
                .collect::<Vec<_>>();
            let history = match self.resize_reflow_max_rows {
                Some(limit) => &history[history.len().saturating_sub(limit)..],
                None => history.as_slice(),
            };
            let result = self.render_explicit(frame, history, true);
            if result.is_ok() {
                self.emission = complete_emission_state(frame);
                self.pending_resize = false;
            }
            return result;
        }

        let mut next_emission = self.emission;
        let plan = plan_scrollback(frame, &mut next_emission);

        let prev_live = live_lines(prev);
        let next_live = live_lines(frame);
        let surgical = plan.append.is_empty()
            && prev_live.len() == next_live.len()
            && next_live.len() <= frame.viewport.height as usize
            && prev.cursor.is_some()
            && frame.cursor.is_some();

        if surgical {
            self.transaction(|this| this.render_surgical(frame, prev, prev_live, next_live))?;
        } else if plan.append.is_empty() {
            self.transaction(|this| this.render_full(frame, prev, &plan))?;
        } else {
            self.render_explicit(frame, &plan.append.iter().collect::<Vec<_>>(), false)?;
        }

        self.emission = next_emission;
        self.pending_resize = false;
        if plan.append.is_empty() {
            let cursor = frame.cursor.unwrap_or(crate::ui::render::CursorTarget {
                rows_up: 0,
                column: 0,
            });
            self.viewport.record_relative_layout(
                frame.viewport,
                next_live.len(),
                cursor.rows_up,
                cursor.column,
            );
        }
        Ok(())
    }

    pub fn render_reflow_with_emission(
        &mut self,
        frame: &RenderFrame,
        emission: EmissionState,
    ) -> Result<(), B::Error> {
        let history = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
            .collect::<Vec<_>>();
        let result = self.render_explicit(frame, &history, true);
        if result.is_ok() {
            self.emission = emission;
            self.pending_resize = false;
        }
        result
    }

    fn render_explicit(
        &mut self,
        frame: &RenderFrame,
        history: &[&RenderLine],
        purge: bool,
    ) -> Result<(), B::Error> {
        let live = live_lines(frame);
        let old_area = self.viewport.area();
        let clipped = if purge {
            self.viewport
                .layout_after_purge(frame.viewport, live.len(), history.len())
        } else {
            self.viewport
                .layout(frame.viewport, live.len(), history.len())
        };
        let area = self.viewport.area();

        self.transaction(|this| {
            if purge {
                this.backend
                    .command(TerminalCommand::ClearVisibleAndScrollback)?;
            }

            if !purge && !history.is_empty() {
                for row in old_area.y
                    ..old_area
                        .y
                        .saturating_add(old_area.height)
                        .min(frame.viewport.height)
                {
                    this.backend
                        .command(TerminalCommand::MoveTo { column: 0, row })?;
                    this.backend
                        .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
                }
            }

            if !history.is_empty() && area.y > 0 {
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: area.y,
                })?;
                let start_row = if purge && history.len() < area.y as usize {
                    area.y.saturating_sub(history.len() as u16)
                } else if purge {
                    0
                } else {
                    area.y.saturating_sub(1)
                };
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: start_row,
                })?;
                for (index, line) in history.iter().enumerate() {
                    if index > 0 || !purge {
                        this.backend.command(TerminalCommand::NewLine)?;
                    }
                    this.backend.write(line)?;
                }
            }
            this.backend.command(TerminalCommand::ResetScrollRegion)?;

            let (clear_top, clear_bottom) = if purge {
                (area.y, area.y.saturating_add(area.height))
            } else if !history.is_empty() {
                // Top-anchored live block: sweep every volatile row from the
                // current live top down to the terminal bottom so stale rows
                // (the previous frame's live block or earlier blank space)
                // never linger below the newly-placed block. Rows above
                // `area.y` (the cement transcript) are preserved.
                (area.y, frame.viewport.height)
            } else {
                (
                    old_area.y.min(area.y),
                    old_area
                        .y
                        .saturating_add(old_area.height)
                        .max(area.y.saturating_add(area.height)),
                )
            };
            let clear_bottom = clear_bottom.min(frame.viewport.height);
            for row in clear_top..clear_bottom {
                this.backend
                    .command(TerminalCommand::MoveTo { column: 0, row })?;
                this.backend
                    .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
            }

            for (row_offset, line) in live.iter().skip(clipped).enumerate() {
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: area.y.saturating_add(row_offset as u16),
                })?;
                this.backend.write(line)?;
            }
            this.park_absolute(frame, live.len(), clipped)
        })
    }

    fn transaction(
        &mut self,
        action: impl FnOnce(&mut Self) -> Result<(), B::Error>,
    ) -> Result<(), B::Error> {
        let mut result = self
            .backend
            .command(TerminalCommand::BeginSynchronizedUpdate);
        if result.is_ok() {
            result = self.backend.command(TerminalCommand::HideCursor);
        }
        if result.is_ok() {
            result = action(self);
        }

        if result.is_err() {
            let _ = self.backend.command(TerminalCommand::ResetScrollRegion);
        }
        for command in [
            TerminalCommand::ShowCursor,
            TerminalCommand::EndSynchronizedUpdate,
        ] {
            let cleanup = self.backend.command(command);
            if result.is_ok() {
                result = cleanup;
            }
        }
        let flush = self.backend.flush();
        if result.is_ok() {
            result = flush;
        }
        result
    }

    fn park_absolute(
        &mut self,
        frame: &RenderFrame,
        live_rows: usize,
        clipped: usize,
    ) -> Result<(), B::Error> {
        let area = self.viewport.area();
        let position = frame.cursor.map_or_else(
            || Position::new(0, area.y.saturating_add(area.height.saturating_sub(1))),
            |cursor| {
                let logical_row = live_rows
                    .saturating_sub(1)
                    .saturating_sub(cursor.rows_up as usize);
                let visible_row = logical_row.saturating_sub(clipped);
                Position::new(cursor.column, area.y.saturating_add(visible_row as u16))
            },
        );
        let position = crate::ui::geometry::Rect::new(
            0,
            0,
            frame.viewport.width.max(1),
            frame.viewport.height.max(1),
        )
        .clamp(position);
        self.backend.command(TerminalCommand::MoveTo {
            column: position.col,
            row: position.row,
        })?;
        self.viewport.record_cursor(position);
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
        let rewind = live_top_to_caret(prev);
        self.backend.command(TerminalCommand::MoveToColumn(0))?;
        if rewind > 0 {
            self.backend.command(TerminalCommand::MoveUp(rewind))?;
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

fn live_top_to_caret(frame: &RenderFrame) -> u16 {
    frame
        .cursor
        .map(|cursor| {
            live_count(frame)
                .saturating_sub(1)
                .saturating_sub(cursor.rows_up as usize) as u16
        })
        .unwrap_or_else(|| live_count(frame).saturating_sub(1) as u16)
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

    /// Resize shadow B and mark its next render for reconciliation.
    pub fn on_resize(&mut self, width: u16, height: u16) {
        self.driver.backend_mut().resize(width, height);
        self.driver.on_resize();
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
        self.observe_with_intent(screen, size, legacy, registry, RenderIntent::Update);
    }

    pub fn observe_with_intent(
        &mut self,
        screen: &Screen,
        size: Size,
        legacy: &VirtualTerminal,
        registry: &CommandRegistry,
        intent: RenderIntent,
    ) {
        let frame = self.compiler.compile_with_registry(screen, size, registry);
        if let Err(error) =
            self.driver
                .render_with_intent(&frame, &self.prev_b, intent, Some(10_000))
        {
            tracing::error!(
                error = %error,
                event = self.frames,
                "new pipeline failed to render shadow B; skipping comparison",
            );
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

    pub fn observe_reflow_layout(
        &mut self,
        frame: crate::ui::view::Frame,
        emission: EmissionState,
        size: Size,
        legacy: &VirtualTerminal,
    ) {
        let frame = self.compiler.compile_layout(frame, size);
        if let Err(error) = self.driver.render_reflow_with_emission(&frame, emission) {
            tracing::error!(error = %error, event = self.frames, "shadow reflow failed");
            self.frames += 1;
            return;
        }
        self.prev_b = frame;
        self.compare(legacy, size);
    }

    fn compare(&mut self, legacy: &VirtualTerminal, size: Size) {
        let a = TerminalState::sample(legacy);
        let b = TerminalState::sample(self.driver.backend());
        if a != b {
            self.divergences += 1;
            tracing::error!(
                event = self.frames,
                width = size.width,
                height = size.height,
                legacy = ?a,
                new = ?b,
                "shadow divergence after resize reflow",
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
    use crate::ui::backend::{Backend, TerminalCommand, test::TestBackend};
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

    /// A pending-resize reconciliation must not diverge; the comparison
    /// includes terminal dimensions.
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

        // Resize both terminal models, mark both renderers, then re-render.
        renderer.sink_mut().resize(w2, h2);
        renderer.on_resize();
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
        assert_eq!(
            backend.commands.last(),
            Some(&TerminalCommand::EndSynchronizedUpdate)
        );
    }

    /// Resize emits new cement IDs once but never replays cement that was
    /// already emitted before SIGWINCH.
    #[test]
    fn resize_reconciliation_emits_new_cement_without_replaying_context() {
        fn line(region: Region, text: &str, cement_id: Option<u64>) -> RenderLine {
            RenderLine {
                cement_id,
                ..RenderLine::new(region, text)
            }
        }

        let size = crate::ui::geometry::Size::new(40, 3);
        let initial = RenderFrame {
            lines: vec![
                line(Region::Cement, "old-visible", Some(1)),
                line(Region::Live, "live-1", None),
                line(Region::Live, "live-2", None),
            ],
            cursor: Some(crate::ui::render::CursorTarget {
                rows_up: 0,
                column: 0,
            }),
            viewport: size,
        };
        let mut driver = NewDriver::new(VirtualTerminal::new(size.width, size.height));
        driver.render(&initial, &RenderFrame::default()).unwrap();

        let resized = RenderFrame {
            lines: vec![
                line(Region::Cement, "old-visible", Some(1)),
                line(Region::Cement, "new-1", Some(2)),
                line(Region::Cement, "new-2", Some(3)),
                line(Region::Cement, "new-3", Some(4)),
                line(Region::Live, "live-1", None),
                line(Region::Live, "live-2", None),
            ],
            cursor: Some(crate::ui::render::CursorTarget {
                rows_up: 0,
                column: 0,
            }),
            viewport: size,
        };
        driver.on_resize();
        driver.render(&resized, &initial).unwrap();
        driver.render(&resized, &resized).unwrap();

        let rows = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .collect::<Vec<_>>();
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("old-visible"))
                .count(),
            1,
            "old visible context was replayed: {rows:?}"
        );
        for expected in ["new-1", "new-2", "new-3"] {
            assert_eq!(
                rows.iter().filter(|row| row.contains(expected)).count(),
                1,
                "{expected} was lost or duplicated: {rows:?}"
            );
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Boundary {
        Command(TerminalCommand),
        Write,
        Flush,
    }

    #[derive(Default)]
    struct FailingBackend {
        boundaries: Vec<Boundary>,
        fail_at: Option<usize>,
        failed: bool,
    }

    impl FailingBackend {
        fn failing_at(fail_at: usize) -> Self {
            Self {
                fail_at: Some(fail_at),
                ..Self::default()
            }
        }

        fn visit(&mut self, boundary: Boundary) -> std::io::Result<()> {
            let index = self.boundaries.len();
            self.boundaries.push(boundary);
            if self.fail_at == Some(index) && !self.failed {
                self.failed = true;
                return Err(std::io::Error::other(format!("injected-{index}")));
            }
            Ok(())
        }
    }

    impl Backend for FailingBackend {
        type Error = std::io::Error;

        fn command(&mut self, command: TerminalCommand) -> Result<(), Self::Error> {
            self.visit(Boundary::Command(command))
        }

        fn write(&mut self, _line: &RenderLine) -> Result<(), Self::Error> {
            self.visit(Boundary::Write)
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.visit(Boundary::Flush)
        }
    }

    fn cleanup_reflow_frame() -> RenderFrame {
        RenderFrame {
            lines: vec![
                RenderLine {
                    cement_id: Some(1),
                    ..RenderLine::new(Region::Cement, "history")
                },
                RenderLine::new(Region::Live, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            cursor: Some(crate::ui::render::CursorTarget {
                rows_up: 1,
                column: 2,
            }),
            viewport: Size::new(40, 8),
        }
    }

    #[test]
    fn every_reflow_backend_failure_attempts_terminal_cleanup() {
        let frame = cleanup_reflow_frame();
        let mut successful = NewDriver::with_viewport(
            FailingBackend::default(),
            frame.viewport,
            crate::ui::geometry::Position::new(0, 0),
            Some(10_000),
        );
        successful
            .render_reflow_with_emission(&frame, crate::ui::frame::complete_emission_state(&frame))
            .unwrap();
        let boundary_count = successful.backend().boundaries.len();

        for fail_at in 0..boundary_count {
            let mut driver = NewDriver::with_viewport(
                FailingBackend::failing_at(fail_at),
                frame.viewport,
                crate::ui::geometry::Position::new(0, 0),
                Some(10_000),
            );
            let error = driver
                .render_reflow_with_emission(
                    &frame,
                    crate::ui::frame::complete_emission_state(&frame),
                )
                .unwrap_err();
            assert_eq!(error.to_string(), format!("injected-{fail_at}"));

            let boundaries = &driver.backend().boundaries;
            assert!(
                boundaries.iter().any(|boundary| {
                    matches!(
                        boundary,
                        Boundary::Command(TerminalCommand::ResetScrollRegion)
                    )
                }),
                "failure {fail_at} never attempted margin cleanup: {boundaries:?}"
            );
            assert!(
                boundaries.iter().any(|boundary| {
                    matches!(boundary, Boundary::Command(TerminalCommand::ShowCursor))
                }),
                "failure {fail_at} never attempted cursor cleanup: {boundaries:?}"
            );
            assert!(
                boundaries.iter().any(|boundary| {
                    matches!(
                        boundary,
                        Boundary::Command(TerminalCommand::EndSynchronizedUpdate)
                    )
                }),
                "failure {fail_at} never attempted synchronized-update cleanup: {boundaries:?}"
            );
        }
    }
}
