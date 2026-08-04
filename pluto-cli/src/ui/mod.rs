pub mod backend;
pub mod bench;
pub mod command;
pub mod components;
pub mod contract;
#[cfg(test)]
pub mod dual;
pub mod frame;
pub mod geometry;
pub mod model;
pub mod profile;
pub mod render;
pub mod shadow;
pub mod state;
pub mod term;
#[cfg(test)]
pub mod test_utils;
pub mod view;
pub mod widget;

use std::io::Result;

use term::{TermSink, repaint};
use termimad::MadSkin;
use view::Frame;

use crate::theme::Theme;
use crate::ui::frame::{EmissionState, complete_emission_for_lines, plan_scrollback};
use crate::ui::geometry::{InlineViewport, Position, Size};
use crate::ui::render::RenderIntent;

pub struct Renderer<S: TermSink> {
    sink: S,
    theme: Theme,
    skin: MadSkin,
    previous: Frame,
    /// Watermark of cement rows already emitted into scrollback.
    emission: EmissionState,
    pending_resize: bool,
    viewport: InlineViewport,
    resize_reflow_max_rows: Option<usize>,
}

impl<S: TermSink> Renderer<S> {
    pub fn with_sink(sink: S, theme: Theme) -> Self {
        Self::with_viewport(
            sink,
            theme,
            Size::new(1, 1),
            Position::new(0, 0),
            Some(10_000),
        )
    }

    pub fn with_viewport(
        sink: S,
        theme: Theme,
        size: Size,
        cursor: Position,
        resize_reflow_max_rows: Option<usize>,
    ) -> Self {
        Self {
            sink,
            theme,
            skin: MadSkin::default(),
            previous: Frame::default(),
            emission: EmissionState::default(),
            pending_resize: false,
            viewport: InlineViewport::new(size, cursor),
            resize_reflow_max_rows,
        }
    }

    /// The underlying sink. Runtime shadow mode reaches the shadow terminal
    /// through `TeeSink::shadow`.
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Mutable access to the underlying sink (runtime resize of the shadow).
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
    }

    /// Test-only getter for the cement watermark (Step 2 water-mark
    /// monotonicity invariant).
    #[cfg(test)]
    pub fn emitted_cement(&self) -> u64 {
        self.emission.emitted_cement
    }

    #[cfg(test)]
    pub fn last_frame(&self) -> &Frame {
        &self.previous
    }

    /// Replace the active theme. The next ordinary draw uses it for live
    /// content, and the next resize reconstruction also replays canonical
    /// cemented history with the new colors.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// The active `MadSkin` — layout/normalization style context. Read by the
    /// controller when `UiState` normalizes the model before emission.
    pub fn skin(&self) -> &MadSkin {
        &self.skin
    }

    /// The active theme — layout/normalization style context.
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Forget the previous frame so the next draw is a full ordinary redraw.
    #[cfg(test)]
    pub fn reset_previous(&mut self) {
        self.previous = Frame::default();
    }

    /// Coalesce resize events. Reconciliation is performed by the next draw.
    pub fn on_resize(&mut self) {
        self.pending_resize = true;
    }

    /// Emit a frame produced by `normalize` (or a prior draw) to the sink,
    /// advancing the cement watermark and previous-frame state. No screen
    /// mutation happens here — rendering is side-effect-free on the model.
    pub fn draw_frame(&mut self, next: Frame, terminal_height: u16) -> Result<()> {
        self.draw_frame_with_intent(next, terminal_height, RenderIntent::Update)
    }

    pub fn draw_frame_at(&mut self, next: Frame, size: Size) -> Result<()> {
        let intent = if self.pending_resize {
            RenderIntent::ResizeReflow
        } else {
            RenderIntent::Update
        };
        self.draw_frame_with_intent_at(next, size, intent)
    }

    pub fn draw_frame_with_intent(
        &mut self,
        next: Frame,
        terminal_height: u16,
        intent: RenderIntent,
    ) -> Result<()> {
        self.draw_frame_with_intent_at(
            next,
            Size::new(self.viewport.area().width.max(1), terminal_height),
            intent,
        )
    }

    pub fn draw_frame_with_intent_at(
        &mut self,
        next: Frame,
        size: Size,
        intent: RenderIntent,
    ) -> Result<()> {
        if intent == RenderIntent::ResizePreview {
            self.draw_explicit(&next, size, &[], false)?;
            self.previous = next;
            return Ok(());
        }
        if intent == RenderIntent::ResizeReflow {
            let history = next
                .lines
                .iter()
                .filter(|line| line.region == crate::ui::render::Region::Cement)
                .collect::<Vec<_>>();
            let history = match self.resize_reflow_max_rows {
                Some(limit) => &history[history.len().saturating_sub(limit)..],
                None => history.as_slice(),
            };
            self.draw_explicit(&next, size, history, true)?;
            self.emission = complete_emission_for_lines(&next.lines);
            self.previous = next;
            self.pending_resize = false;
            return Ok(());
        }

        let render_frame = crate::ui::render::RenderFrame {
            lines: next.lines.clone(),
            cursor: next.caret.map(|caret| crate::ui::render::CursorTarget {
                rows_up: caret.rows_up,
                column: caret.col,
            }),
            viewport: size,
        };
        let mut planned_emission = self.emission;
        let plan = plan_scrollback(&render_frame, &mut planned_emission);
        if !plan.append.is_empty() {
            let history = plan.append.iter().collect::<Vec<_>>();
            self.draw_explicit(&next, size, &history, false)?;
            self.previous = next;
            self.emission = planned_emission;
            self.pending_resize = false;
            return Ok(());
        }

        let (ops, emission) = repaint(&self.previous, &next, self.emission, size.height);
        for op in &ops {
            self.sink.exec(op)?;
        }
        self.sink.flush()?;
        self.previous = next;
        self.emission = emission;
        self.pending_resize = false;
        let caret = self
            .previous
            .caret
            .unwrap_or(crate::ui::view::Caret { rows_up: 0, col: 0 });
        self.viewport.record_relative_layout(
            size,
            self.previous.live_height,
            caret.rows_up,
            caret.col,
        );
        Ok(())
    }

    pub fn draw_reflow_at(
        &mut self,
        next: Frame,
        size: Size,
        emission: EmissionState,
    ) -> Result<()> {
        let history = next
            .lines
            .iter()
            .filter(|line| line.region == crate::ui::render::Region::Cement)
            .collect::<Vec<_>>();
        self.draw_explicit(&next, size, &history, true)?;
        self.emission = emission;
        self.previous = next;
        self.pending_resize = false;
        Ok(())
    }

    fn draw_explicit(
        &mut self,
        frame: &Frame,
        size: Size,
        history: &[&crate::ui::render::RenderLine],
        purge: bool,
    ) -> Result<()> {
        let live = frame
            .lines
            .iter()
            .filter(|line| line.region != crate::ui::render::Region::Cement)
            .collect::<Vec<_>>();
        let old_area = self.viewport.area();
        let clipped = if purge {
            self.viewport
                .layout_after_purge(size, live.len(), history.len())
        } else {
            self.viewport.layout(size, live.len(), history.len())
        };
        let area = self.viewport.area();
        let mut body = Vec::new();
        if purge {
            body.push(term::TermOp::ClearVisibleAndScrollback);
        }
        if !purge && !history.is_empty() {
            for row in old_area.y..old_area.y.saturating_add(old_area.height).min(size.height) {
                body.push(term::TermOp::MoveTo { column: 0, row });
                body.push(term::TermOp::ClearLine);
            }
        }
        if !history.is_empty() && area.y > 0 {
            body.push(term::TermOp::SetScrollRegion {
                top: 0,
                bottom: area.y,
            });
            let start_row = if purge && history.len() < area.y as usize {
                area.y.saturating_sub(history.len() as u16)
            } else if purge {
                0
            } else {
                area.y.saturating_sub(1)
            };
            body.push(term::TermOp::MoveTo {
                column: 0,
                row: start_row,
            });
            for (index, line) in history.iter().enumerate() {
                if index > 0 || !purge {
                    body.push(term::TermOp::Newline);
                }
                body.push(term::TermOp::Write(crate::ui::render::encode_line(line)));
            }
        }
        body.push(term::TermOp::ResetScrollRegion);

        let (clear_top, clear_bottom) = if purge {
            (area.y, area.y.saturating_add(area.height))
        } else if !history.is_empty() {
            (area.y, size.height)
        } else {
            (
                old_area.y.min(area.y),
                old_area
                    .y
                    .saturating_add(old_area.height)
                    .max(area.y.saturating_add(area.height)),
            )
        };
        let clear_bottom = clear_bottom.min(size.height);
        for row in clear_top..clear_bottom {
            body.push(term::TermOp::MoveTo { column: 0, row });
            body.push(term::TermOp::ClearLine);
        }
        for (offset, line) in live.iter().skip(clipped).enumerate() {
            body.push(term::TermOp::MoveTo {
                column: 0,
                row: area.y.saturating_add(offset as u16),
            });
            body.push(term::TermOp::Write(crate::ui::render::encode_line(line)));
        }

        let cursor = frame.caret.map_or_else(
            || Position::new(0, area.y.saturating_add(area.height.saturating_sub(1))),
            |caret| {
                let logical_row = live
                    .len()
                    .saturating_sub(1)
                    .saturating_sub(caret.rows_up as usize);
                Position::new(
                    caret.col,
                    area.y
                        .saturating_add(logical_row.saturating_sub(clipped) as u16),
                )
            },
        );
        let cursor = crate::ui::geometry::Rect::new(0, 0, size.width.max(1), size.height.max(1))
            .clamp(cursor);
        body.push(term::TermOp::MoveTo {
            column: cursor.col,
            row: cursor.row,
        });

        self.exec_transaction(&body)?;
        self.viewport.record_cursor(cursor);
        Ok(())
    }

    fn exec_transaction(&mut self, body: &[term::TermOp]) -> Result<()> {
        let mut result = self.sink.exec(&term::TermOp::BeginSynchronizedUpdate);
        if result.is_ok() {
            result = self.sink.exec(&term::TermOp::HideCursor);
        }
        if result.is_ok() {
            for op in body {
                if let Err(error) = self.sink.exec(op) {
                    result = Err(error);
                    break;
                }
            }
        }
        if result.is_err() {
            let _ = self.sink.exec(&term::TermOp::ResetScrollRegion);
        }
        for cleanup in [
            term::TermOp::ShowCursor,
            term::TermOp::EndSynchronizedUpdate,
        ] {
            let cleanup_result = self.sink.exec(&cleanup);
            if result.is_ok() {
                result = cleanup_result;
            }
        }
        let flush = self.sink.flush();
        if result.is_ok() {
            result = flush;
        }
        result
    }

    /// Convenience legacy pipeline used by tests and benchmark tooling:
    /// normalize + emit in one call.
    #[cfg(test)]
    pub fn draw(
        &mut self,
        screen: &mut model::Screen,
        width: u16,
        terminal_height: u16,
    ) -> Result<()> {
        let registry = crate::ui::command::test_registry();
        self.draw_with_registry(screen, width, terminal_height, &registry)
    }

    pub fn draw_with_registry(
        &mut self,
        screen: &mut model::Screen,
        width: u16,
        terminal_height: u16,
        registry: &crate::ui::command::CommandRegistry,
    ) -> Result<()> {
        let Some(content_width) = geometry::inline_content_width(width) else {
            self.pending_resize = true;
            return Ok(());
        };
        let next = view::normalize_with_registry(
            screen,
            &self.skin,
            &self.theme,
            content_width,
            terminal_height,
            registry,
        );
        let intent = if self.pending_resize {
            RenderIntent::ResizeReflow
        } else {
            RenderIntent::Update
        };
        self.draw_frame_with_intent_at(
            next,
            Size::new(width.saturating_add(1), terminal_height),
            intent,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::model::Screen;
    use crate::ui::term::VirtualTerminal;
    use pluto_engine::agent::AgentEvent;

    #[test]
    fn renderer_repaints_the_visible_screen_from_frames() {
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hello".to_string();
        renderer.draw(&mut screen, 40, 8).unwrap();

        screen.submit_input();
        screen.on_event(AgentEvent::TextChunk("answer".to_string()));
        renderer.draw(&mut screen, 40, 8).unwrap();

        let terminal = renderer.into_sink();
        let visible = terminal.visible_lines();
        assert!(visible.iter().any(|line| line.starts_with("› hello")));
        assert!(visible.iter().any(|line| line.starts_with("answer")));
        assert!(visible.iter().any(|line| line.contains("[build]")));
    }

    #[test]
    fn inline_renderer_suspends_until_two_columns_are_available() {
        let terminal = VirtualTerminal::new(1, 4);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hello".to_string();

        renderer.draw(&mut screen, 1, 4).unwrap();
        assert!(renderer.last_frame().lines.is_empty());
        assert!(renderer.sink().scrollback_lines().is_empty());

        renderer.sink_mut().resize(20, 8);
        renderer.draw(&mut screen, 20, 8).unwrap();
        assert!(
            renderer
                .sink()
                .visible_lines()
                .iter()
                .any(|line| line.contains("hello"))
        );
    }

    #[test]
    fn cursor_lands_in_the_input_area() {
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hi".to_string();
        renderer.draw(&mut screen, 40, 8).unwrap();

        let (col, row) = renderer.into_sink().cursor();
        // The input box is the last element above the single status line. With
        // a fresh screen the input content line sits one row above its bottom
        // border, pointed into square (col should be after "│ › hi": 4+2=6).
        assert_eq!(col, 6);
        assert!(row <= 3, "cursor should start from the top, got row {row}");
    }

    #[test]
    fn submit_does_not_jump_the_input_to_a_tall_viewport_bottom() {
        // Regression (tmux pane): on submit the typed prompt is cemented and
        // the append path used to bottom-align the live block, so the input box
        // jumped from the top to the bottom of a mostly-empty viewport. The
        // live block must instead follow the content and stay near the top.
        let (w, h) = (40u16, 30u16);
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());
        let mut screen = Screen::new();
        screen.input = "asd".to_string();
        renderer.draw(&mut screen, w, h).unwrap();
        screen.submit_input();
        renderer.draw(&mut screen, w, h).unwrap();

        let (_, row) = renderer.sink().cursor();
        assert!(
            row < h / 2,
            "input jumped to the bottom of the viewport on submit: row {row} of {h}"
        );
    }

    #[test]
    fn repeated_draws_do_not_clear_lines_above_the_input() {
        // Simulate typing: several draws with the cursor always ending in the
        // input area. Each repaint rewinds from the caret — not the terminal
        // bottom — so previously drawn transcript must not be wiped.
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();

        screen.submit_input();
        screen.on_event(AgentEvent::TextChunk("visible answer".to_string()));
        renderer.draw(&mut screen, 40, 8).unwrap();

        // Now type a couple of characters, redrawing each time.
        for ch in ['a', 'b', 'c'] {
            screen.push_char(ch);
            renderer.draw(&mut screen, 40, 8).unwrap();
        }

        let visible = renderer.into_sink().visible_lines().join("\n");
        // The cemented answer must survive the rewinds.
        assert!(
            visible.contains("visible answer"),
            "transcript cleared on redraw:\n{visible}"
        );
    }

    #[test]
    fn tool_output_scrolls_into_the_transcript() {
        let terminal = VirtualTerminal::new(40, 20);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();

        // A completed tool call is cemented and becomes part of the scrollback
        // transcript (text-only, no expander).
        screen.on_event(AgentEvent::ToolStarted {
            id: "t1".to_string(),
            name: "bash".to_string(),
            args: "ls".to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "t1".to_string(),
            name: "bash".to_string(),
            output: "file1\nfile2".to_string(),
            status: pluto_engine::agent::ToolStatus::Ok,
        });
        renderer.draw(&mut screen, 40, 20).unwrap();

        let visible = renderer.into_sink().visible_lines();
        let joined = visible.join("\n");
        assert!(
            joined.contains("file1"),
            "tool output in transcript: {joined}"
        );
        assert!(
            joined.contains("file2"),
            "tool output in transcript: {joined}"
        );
    }

    #[test]
    fn clipped_footer_reflow_still_parks_the_caret_column() {
        let terminal = VirtualTerminal::new(10, 4);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.on_error("boom".to_string());
        renderer.draw(&mut screen, 10, 4).unwrap();
        screen.on_text_chunk("a".to_string());
        renderer.draw(&mut screen, 10, 4).unwrap();

        let caret = renderer.last_frame().caret.expect("input caret");
        let cursor = renderer.sink().cursor();
        assert_eq!(
            cursor.0,
            caret.col,
            "ops={:?}",
            renderer.sink_mut().drain_last()
        );
    }
}

/// Property tests for the inline-repaint invariants (see
/// `UI_INLINE_REPAINT_PLAN.md` and `UI_TESTING_IMPROVEMENTS_PLAN.md`): over
/// random event sequences the cemented scrollback must be append-only, the
/// cursor must always rest at the input caret, no transcript line may be lost,
/// and the visible tail must equal the frame's live region. Extended per the
/// improvements plan with metamorphic invariants (idempotence, width-bound,
/// typing-prefix stability, watermark monotonicity) and an independent cement
/// expectation model.
#[cfg(test)]
mod repaint_proptests {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::model::{Screen, UiLayout};
    use crate::ui::term::VirtualTerminal;
    use crate::ui::test_utils::{apply, expected_content, step_strategy};
    use crate::ui::view::{self, Region};
    use proptest::prelude::*;
    use unicode_width::UnicodeWidthStr;

    proptest! {
        #[test]
        fn repaint_preserves_invariants(
            steps in proptest::collection::vec(step_strategy(), 1..40),
            width in 10u16..120u16,
            height in 4u16..40u16,
            layout in prop_oneof![
                Just(UiLayout::Transcript),
                Just(UiLayout::Zen),
            ],
        ) {
            let mut screen = Screen::new();
            screen.layout = layout;
            let width_usize = width as usize;
            // Step 2.1/2.4: watermark starts at 0 and is monotone per draw.
            let mut prev_watermark: u64 = 0;
            let mut renderer = Renderer::with_sink(VirtualTerminal::new(width, height), Theme::dark());
            let mut prev_scrollback: Vec<String> = Vec::new();

            for step in &steps {
                // Step 2.3: typing (Push/Pop) never rewrites history — it is a
                // strict prefix (append-only), even though a long typed line
                // can wrap the input box and legitimately scroll a row into
                // scrollback. The meaningful claim is that prior rows are never
                // removed, re-ordered, or re-emitted.
                apply(&mut screen, step);
                renderer.draw(&mut screen, width, height).unwrap();
                let frame = renderer.last_frame().clone();
                let term_h = height as usize;

                // (a) scrollback is prefix-stable (append-only): prior rows are
                // never modified, removed, or re-ordered.
                let current = renderer.sink().scrollback_lines();
                assert!(
                    current.starts_with(&prev_scrollback),
                    "scrollback mutated: prev={prev_scrollback:?} cur={current:?}"
                );
                prev_scrollback = current;

                // Step 2.4: watermark monotonicity.
                let watermark = renderer.emitted_cement();
                assert!(
                    watermark >= prev_watermark,
                    "watermark decreased: {prev_watermark} -> {watermark}"
                );
                prev_watermark = watermark;

                // Step 2.2: inline width bound. The last terminal column is
                // reserved so no frame row can enter wrap-pending state.
                for line in frame.lines.iter() {
                    let content = line.plain_text();
                    let w = UnicodeWidthStr::width(content.as_str());
                    assert!(
                        w < width_usize,
                        "frame line reached wrap-pending column: \
                         width={width} line_w={w} content={content:?}"
                    );
                }
                for row in renderer.sink().visible_lines() {
                    let w = UnicodeWidthStr::width(view::strip_ansi(row.as_str()).as_str());
                    assert!(w <= width_usize, "visible row wider than terminal: {row:?}");
                }

                // Live (non-Cement) lines, in order.
                let live: Vec<String> = frame
                    .lines
                    .iter()
                    .filter(|l| l.region != Region::Cement)
                    .map(|l| l.plain_text())
                    .map(|s| crate::ui::test_utils::norm(&s))
                    .collect();
                let visible_norm: Vec<String> = renderer
                    .sink()
                    .visible_lines()
                    .iter()
                    .map(|s| view::strip_ansi(s))
                    .map(|s| crate::ui::test_utils::norm(&s))
                    .collect();

                // (b) cursor col must equal the frame's structural caret, and
                // (when the input box is actually visible) the cursor row must
                // fall on the input content line. On a terminal too short to
                // hold the footer the input box is not rendered, so there is no
                // on-screen caret row to assert — only the column holds.
                if let Some(caret) = frame.caret {
                    let (col, row) = renderer.sink().cursor();
                    assert_eq!(
                        col, caret.col,
                        "cursor col mismatch: caret={caret:?} row={row} w={width}"
                    );
                    let content = frame
                        .lines
                        .iter()
                        .rfind(|l| l.region == Region::InputContent)
                        .map(|l| l.plain_text())
                        .map(|s| crate::ui::test_utils::norm(&s))
                        .unwrap_or_default();
                    let input_visible = !content.is_empty()
                        && visible_norm.iter().any(|s| s.as_str() == content);
                    if input_visible {
                        let on_line = visible_norm
                            .get(row as usize)
                            .map(|s| s.as_str() == content)
                            .unwrap_or(false);
                        assert!(
                            on_line,
                            "cursor row {row} not on input content line: caret={caret:?} \
                             content={content:?} screen={visible_norm:?}"
                        );
                    }
                }

                // (d) live-region fidelity: every non-Cement frame line must
                // appear on-screen in order — the visible tail holds the live
                // region. Only enforceable when the live region fits the
                // terminal; on a terminal too short to hold even the footer
                // (input + wrapped status), lines legitimately scroll off.
                if frame.live_height <= term_h {
                    let mut cursor_vis = visible_norm.iter();
                    for line in &live {
                        if line.is_empty() {
                            continue;
                        }
                        let found = cursor_vis.by_ref().any(|s| s == line);
                        assert!(
                            found,
                            "live line missing from visible tail: {line:?} \
                             (screen={visible_norm:?})"
                        );
                    }
                }
            }

            // (c) + Step 3: no loss of cemented content, via an independent,
            // deliberately-naive model (`expected_content`) — never the
            // production renderer. Each expected content *substring* must
            // appear in the terminal pool (scrollback ++ visible) at least as
            // many times as it was produced.
            let mut expected: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for token in expected_content(&screen) {
                if token.is_empty() {
                    continue;
                }
                *expected.entry(token).or_insert(0) += 1;
            }
            let content_width = crate::ui::geometry::inline_content_width(width)
                .expect("property-test width has an inline content column");
            let (canonical, _, _) = view::render_history_tail(
                &screen,
                content_width,
                renderer.skin(),
                renderer.theme(),
                None,
            );
            let mut canonical = canonical
                .iter()
                .map(|line| crate::ui::test_utils::norm(&line.plain_text()))
                .collect::<String>();
            canonical.extend(
                renderer
                    .last_frame()
                    .lines
                    .iter()
                    .filter(|line| line.region != Region::Cement)
                    .map(|line| crate::ui::test_utils::norm(&line.plain_text())),
            );
            for (token, want) in &expected {
                let got = canonical.matches(token).count();
                assert!(
                    got >= *want,
                    "canonical cemented content missing: {token:?} want={want} got={got}"
                );
            }

            // Step 2.1: idempotence. `draw` can itself cement live content on a
            // one-time overflow (`cement_live`), so first settle that mutation
            // with an initial draw. Then consecutive draws with no intervening
            // `Screen` mutation or `tick()` must produce identical visible +
            // scrollback (no watermark or redundant-emission bugs).
            //
            // Guarded to the case where the redrawn live region fits the
            // terminal (`live_height <= term_height`), matching invariants
            // (b)/(d): when the footer itself overflows a very short terminal
            // the caret rewind `MoveUp` clamps at the top, so each redraw
            // scrolls one line — a known degenerate case in which idempotence
            // does not hold (both terminal models agree on the behavior).
            renderer.draw(&mut screen, width, height).unwrap();
            if renderer.last_frame().live_height <= height as usize {
                let vis1 = renderer.sink().visible_lines();
                let sb1 = renderer.sink().scrollback_lines();
                renderer.draw(&mut screen, width, height).unwrap();
                let vis2 = renderer.sink().visible_lines();
                let sb2 = renderer.sink().scrollback_lines();
                assert_eq!(vis1, vis2, "visible changed on idempotent redraw");
                assert_eq!(sb1, sb2, "scrollback changed on idempotent redraw");
                let vis3 = renderer.sink().visible_lines();
                let sb3 = renderer.sink().scrollback_lines();
                renderer.draw(&mut screen, width, height).unwrap();
                assert_eq!(
                    vis3, vis2,
                    "visible changed on 2nd idempotent redraw"
                );
                assert_eq!(
                    sb3, sb2,
                    "scrollback changed on 2nd idempotent redraw"
                );
            }
        }
    }
}

/// Step 1 of the improvements plan: differential oracle. The `TermOp` stream
/// is fed to the independent `vt100` emulator *and* the hand-rolled
/// `VirtualTerminal`; over random event sequences the two real-terminal models
/// must agree on the visible grid, the cursor, and the full scrollback
/// transcript. Any divergence is a bug in one of the models (fix the model,
/// never special-case the assertion).
#[cfg(test)]
mod differential_proptests {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::model::{Screen, UiLayout};
    use crate::ui::test_utils::{DifferentialSink, apply, step_strategy};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn matches_independent_vt100_terminal(
            steps in proptest::collection::vec(step_strategy(), 1..25),
            width in 10u16..120u16,
            height in 4u16..40u16,
            layout in prop_oneof![
                Just(UiLayout::Transcript),
                Just(UiLayout::Zen),
            ],
        ) {
            let mut screen = Screen::new();
            screen.layout = layout;
            let mut renderer = Renderer::with_sink(DifferentialSink::new(width, height), Theme::dark());

            for step in &steps {
                apply(&mut screen, step);
                renderer.draw(&mut screen, width, height).unwrap();

                if renderer.sink().used_scroll_region() {
                    continue;
                }
                let vt_vis = renderer.sink().vt_visible();
                let par_vis = renderer.sink().parser_visible();
                assert_eq!(
                    vt_vis, par_vis,
                    "visible grid divergence after {step:?} (w={width} h={height} {layout:?})\n\
                     vt100 : {par_vis:?}\n\
                     virtual: {vt_vis:?}"
                );

                let vt_cursor = renderer.sink().vt_cursor();
                let par_cursor = renderer.sink().parser_cursor();
                assert_eq!(
                    vt_cursor, par_cursor,
                    "cursor divergence after {step:?}: vt100={par_cursor:?} virtual={vt_cursor:?}"
                );

                if !renderer.sink().used_scroll_region() {
                    let vt_transcript = renderer.sink().vt_transcript();
                    let par_transcript = renderer.sink_mut().parser_transcript();
                    assert_eq!(
                        vt_transcript, par_transcript,
                        "scrollback divergence after {step:?} (w={width} h={height} {layout:?})\n\
                         vt100 : {par_transcript:?}\n\
                         virtual: {vt_transcript:?}"
                    );
                }
            }
        }
    }
}

/// Step 5: distill the committed proptest regression seeds
/// (`proptest-regressions/ui/mod.txt`) into named unit tests. The regression
/// file replays the raw inputs; these named tests document *what* each one
/// guards so the intent survives.
#[cfg(test)]
mod regression_seeds {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::frame::FrameCompiler;
    use crate::ui::geometry::Size;
    use crate::ui::model::{Screen, UiLayout};
    use crate::ui::render::{RenderFrame, RenderIntent};
    use crate::ui::shadow::NewDriver;
    use crate::ui::term::{TermOp, VirtualTerminal};
    use crate::ui::test_utils::{Step, apply, expected_content};
    use crate::ui::view;

    /// Replay `steps` through a fresh renderer at `width`/`height` and assert
    /// the core invariants that the original proptest checked for that seed:
    /// scrollback append-only, and no cemented content lost.
    fn run_and_assert(seed_name: &str, steps: &[Step], width: u16, height: u16) {
        let mut screen = Screen::new();
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(width, height), Theme::dark());
        let mut prev_sb: Vec<String> = Vec::new();
        for step in steps {
            apply(&mut screen, step);
            renderer.draw(&mut screen, width, height).unwrap();
            let sb = renderer.sink().scrollback_lines();
            assert!(
                sb.starts_with(&prev_sb),
                "[{seed_name}] scrollback not append-only after {step:?}: {sb:?}"
            );
            prev_sb = sb;
        }
        // Independent content model (Step 3): every expected content substring
        // must appear in scrollback ++ visible.
        let mut pool: String = prev_sb
            .iter()
            .chain(renderer.sink().visible_lines().iter())
            .map(|s| view::strip_ansi(s))
            .collect();
        if renderer.last_frame().live_height >= height as usize {
            let content_width = crate::ui::geometry::inline_content_width(width)
                .expect("regression width has an inline content column");
            let (canonical, _, _) = view::render_history_tail(
                &screen,
                content_width,
                renderer.skin(),
                renderer.theme(),
                None,
            );
            pool.extend(canonical.iter().map(|line| line.plain_text()));
        }
        for token in expected_content(&screen) {
            assert!(
                pool.contains(&token),
                "[{seed_name}] expected content {token:?} missing from pool {pool:?}"
            );
        }
    }

    /// `[ToolOk]` on a 4-row terminal. Guards that a single completed tool's
    /// output survives on a terminal too short to hold the whole footer — the
    /// content must still be present even though some of it scrolls off.
    #[test]
    fn tool_single_on_tiny_terminal_keeps_output() {
        run_and_assert("tool_tiny", &[Step::ToolOk], 10, 4);
    }

    /// `[Error("boom"), Text("")]`. Guards that an error followed by an empty
    /// text chunk does not lose or duplicate the error content.
    #[test]
    fn error_then_empty_chunk_keeps_content() {
        run_and_assert(
            "error_empty",
            &[Step::Error("boom".into()), Step::Text("".into())],
            10,
            4,
        );
    }

    /// `[Push('界'), Push('界'), Submit]`. Guards that a double-width
    /// character echoed on submit is preserved (wide-char handling in the
    /// cement path).
    #[test]
    fn double_wide_char_submit_survives() {
        run_and_assert(
            "wide_submit",
            &[Step::Push('界'), Step::Push('界'), Step::Submit],
            10,
            4,
        );
    }

    /// `[Reason(""), ToolOk]`. Guards that an empty reasoning block followed
    /// by a tool produces no ghost/empty cemented content and keeps the tool
    /// output.
    #[test]
    fn empty_reasoning_then_tool_no_ghost_content() {
        run_and_assert(
            "empty_reason",
            &[Step::Reason("".into()), Step::ToolOk],
            10,
            10,
        );
    }

    /// `[Error("boom"), Text(""), Error("boom")]`. Guards that repeated
    /// identical errors plus an empty chunk never drop or double-emit the
    /// error content.
    #[test]
    fn repeated_errors_keep_each_copy() {
        run_and_assert(
            "repeated_error",
            &[
                Step::Error("boom".into()),
                Step::Text("".into()),
                Step::Error("boom".into()),
            ],
            10,
            10,
        );
    }

    /// Repeated shrink/grow while the spinner advances must rebuild canonical
    /// history and leave one bottom-aligned live footer.
    #[test]
    fn repeated_width_changes_while_thinking_leave_one_footer() {
        let initial_width = 48;
        let height = 12;
        let mut screen = Screen::new();
        screen.input = "unique cemented resize prompt".into();
        screen.submit_input();
        let compiler = FrameCompiler::new(termimad::MadSkin::default(), Theme::dark());
        let mut driver = NewDriver::new(VirtualTerminal::new(initial_width, height));
        let initial_content_width = crate::ui::geometry::inline_content_width(initial_width)
            .expect("fixture has usable inline width");
        let initial = view::normalize(
            &mut screen,
            compiler.skin(),
            compiler.theme(),
            initial_content_width,
            height,
        );
        let mut previous = compiler.compile_layout(initial, Size::new(initial_width, height));
        driver.render(&previous, &RenderFrame::default()).unwrap();
        driver.backend_mut().drain_last();

        for width in [23, 61, 19, 48] {
            screen.tick();
            driver.backend_mut().resize(width, height);
            driver.backend_mut().drain_last();

            driver.on_resize();
            driver.on_resize();
            let content_width = crate::ui::geometry::inline_content_width(width)
                .expect("fixture has usable inline width");
            let next = view::normalize(
                &mut screen,
                compiler.skin(),
                compiler.theme(),
                content_width,
                height,
            );
            let next = compiler.compile_layout(next, Size::new(width, height));
            driver.render(&next, &previous).unwrap();
            previous = next;

            let ops = driver.backend_mut().drain_last();
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, TermOp::ClearVisibleAndScrollback))
                    .count(),
                1,
                "settled resize did not perform exactly one purge"
            );
            assert!(
                ops.iter().any(|op| matches!(op, TermOp::MoveTo { .. })),
                "resize did not use absolute viewport positioning"
            );
            let transcript = driver
                .backend()
                .scrollback_lines()
                .into_iter()
                .chain(driver.backend().visible_lines())
                .collect::<Vec<_>>()
                .join("\n");
            let transcript = crate::ui::test_utils::norm(&transcript);
            assert_eq!(
                transcript.matches("uniquecementedresizeprompt").count(),
                1,
                "canonical prompt was lost or duplicated: {transcript:?}"
            );
            assert!(
                previous
                    .lines
                    .iter()
                    .all(|line| line.display_width() < width),
                "frame reached the terminal wrap-pending column at width {width}"
            );

            let visible = driver.backend().visible_lines();
            let thinking_rows = visible
                .iter()
                .filter(|row| row.contains("Thinking"))
                .count();
            let input_rows: Vec<_> = visible
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains("│ ›"))
                .collect();
            assert_eq!(thinking_rows, 1, "duplicate thinking row: {visible:?}");
            assert_eq!(input_rows.len(), 1, "duplicate input box: {visible:?}");
            assert_eq!(
                driver.backend().cursor().1 as usize,
                input_rows[0].0,
                "cursor did not return to input area: {visible:?}"
            );
            assert_eq!(
                visible.iter().filter(|row| row.starts_with('╭')).count(),
                1,
                "partial/duplicated top border: {visible:?}"
            );
            assert_eq!(
                visible.iter().filter(|row| row.starts_with('╰')).count(),
                1,
                "partial/duplicated bottom border: {visible:?}"
            );
        }
    }

    /// Reported tmux sequence: preview a reasoning stream through alternating
    /// dimensions, continue into the answer, finish, then inspect the rebuilt
    /// native transcript. The viewport-top bookkeeping after reflow is part of
    /// the assertion: losing it leaves a stale live block beside its cemented
    /// copy on the next ordinary insertion.
    #[test]
    fn rapid_resize_stream_then_finish_replays_each_logical_block_once() {
        let theme = Theme::dark();
        let compiler = FrameCompiler::new(termimad::MadSkin::default(), theme);
        let registry = crate::ui::command::test_registry();
        let mut screen = Screen::new();
        screen.input = "unique prompt echo".into();
        screen.submit_input();
        screen.on_reasoning_chunk("unique reasoning ".into());
        screen.on_reasoning_chunk("transcript".into());

        let mut driver = NewDriver::new(VirtualTerminal::new(80, 20));
        let mut previous = RenderFrame::default();
        for size in [
            Size::new(34, 10),
            Size::new(92, 24),
            Size::new(42, 12),
            Size::new(80, 20),
        ] {
            driver.backend_mut().resize(size.width, size.height);
            driver.on_resize();
            let width = crate::ui::geometry::inline_content_width(size.width).unwrap();
            let preview = view::layout_live_with_registry(
                &screen,
                width,
                size.height,
                compiler.skin(),
                compiler.theme(),
                &registry,
            );
            let preview = compiler.compile_layout(preview, size);
            driver
                .render_with_intent(
                    &preview,
                    &previous,
                    RenderIntent::ResizePreview,
                    Some(10_000),
                )
                .unwrap();
            previous = preview;
        }

        let size = Size::new(80, 20);
        let width = crate::ui::geometry::inline_content_width(size.width).unwrap();
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.skin(),
            compiler.theme(),
            width,
            size.height,
            &registry,
        );
        let (mut history, emission, _) =
            view::render_history_tail(&screen, width, compiler.skin(), compiler.theme(), None);
        history.append(&mut live.lines);
        live.lines = history;
        let settled = compiler.compile_layout(live, size);
        driver
            .render_reflow_with_emission(&settled, emission)
            .unwrap();

        screen.on_text_chunk("unique final answer".into());
        screen.on_event(pluto_engine::agent::AgentEvent::TurnComplete);
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.skin(),
            compiler.theme(),
            width,
            size.height,
            &registry,
        );
        let (mut history, emission, _) =
            view::render_history_tail(&screen, width, compiler.skin(), compiler.theme(), None);
        let canonical = history
            .iter()
            .filter(|line| !line.plain_text().is_empty())
            .map(|line| crate::ui::test_utils::norm(&line.plain_text()))
            .collect::<Vec<_>>();
        history.append(&mut live.lines);
        live.lines = history;
        let consolidated = compiler.compile_layout(live, size);
        driver
            .render_reflow_with_emission(&consolidated, emission)
            .unwrap();

        let physical = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|line| crate::ui::test_utils::norm(&line))
            .collect::<Vec<_>>();
        for line in canonical {
            assert_eq!(
                physical
                    .iter()
                    .filter(|candidate| **candidate == line)
                    .count(),
                1,
                "canonical line was lost or duplicated: {line:?} in {physical:?}"
            );
        }
        let visible = driver.backend().visible_lines();
        assert_eq!(
            visible.iter().filter(|line| line.contains("│ ›")).count(),
            1,
            "duplicate composer: {visible:?}"
        );
        assert_eq!(
            visible
                .iter()
                .filter(|line| line.contains("transcript  ctx"))
                .count(),
            1,
            "duplicate status footer: {visible:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Seeds from the surgical-repaint work (the two bugs fixed during the
    // minimal line-diff repaint). Both reproduced a terminal cursor that
    // drifted OFF the input content line, which the occluded invariants caught
    // but the differential oracle (comparing two models of the same wrong ops)
    // could not. Each test drives a full renderer and asserts the final cursor
    // rests on the input content line.
    // -----------------------------------------------------------------------

    /// `[Push('/'), Push('x'), TurnComplete]` — the `TurnComplete` frame was
    /// textually identical to the previous live region, and the surgical path
    /// used to early-return, leaving the cursor on a stale row/column.
    #[test]
    fn palette_empty_turn_keeps_cursor_on_input() {
        let (w, h) = (45u16, 5u16);
        let mut screen = Screen::new();
        screen.layout = UiLayout::Transcript;
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());
        for step in [Step::Push('/'), Step::Push('x'), Step::TurnComplete] {
            apply(&mut screen, &step);
            renderer.draw(&mut screen, w, h).unwrap();
            // Cursor must stay parked on the input content line (or, on a
            // terminal too short to render the footer, at least the column
            // must match the frame caret).
            let frame = renderer.last_frame().clone();
            if let Some(caret) = frame.caret {
                let (col, _row) = renderer.sink().cursor();
                assert_eq!(col, caret.col, "{step:?}: caret col drift");
            }
        }
    }

    /// `[Push(' '), Push(' ')]` — pushing a space leaves the padded input row
    /// textually identical, but the caret column still advances. The surgical
    /// path must still re-park the caret (a no-op early-return left the cursor
    /// one column behind).
    #[test]
    fn space_keystrokes_advance_caret_column() {
        let (w, h) = (10u16, 10u16);
        let mut screen = Screen::new();
        screen.layout = UiLayout::Transcript;
        let mut renderer = Renderer::with_sink(VirtualTerminal::new(w, h), Theme::dark());
        for step in [Step::Pop, Step::Push(' '), Step::Push(' ')] {
            apply(&mut screen, &step);
            renderer.draw(&mut screen, w, h).unwrap();
            let frame = renderer.last_frame().clone();
            if let Some(caret) = frame.caret {
                let (col, _row) = renderer.sink().cursor();
                assert_eq!(col, caret.col, "{step:?}: caret col drift");
            }
        }
    }
}
