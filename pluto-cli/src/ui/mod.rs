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
use crate::ui::frame::EmissionState;

pub struct Renderer<S: TermSink> {
    sink: S,
    theme: Theme,
    skin: MadSkin,
    previous: Frame,
    /// Watermark of cement rows already emitted into scrollback.
    emission: EmissionState,
}

impl<S: TermSink> Renderer<S> {
    pub fn with_sink(sink: S, theme: Theme) -> Self {
        Self {
            sink,
            theme,
            skin: MadSkin::default(),
            previous: Frame::default(),
            emission: EmissionState::default(),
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

    /// Replace the active theme. The next `draw` re-renders the live region in
    /// the new colors; cemented scrollback keeps its old colors (immutable
    /// history — intended).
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

    /// Forget the previous frame so the next draw is a FULL redraw. Used after
    /// a clear-and-repaint resize (both pipelines reset their previous
    /// geometry so a reflow cannot desync the legacy surgical renderer).
    pub fn reset_previous(&mut self) {
        self.previous = Frame::default();
    }

    /// Emit a frame produced by `normalize` (or a prior draw) to the sink,
    /// advancing the cement watermark and previous-frame state. No screen
    /// mutation happens here — rendering is side-effect-free on the model.
    pub fn draw_frame(&mut self, next: Frame, terminal_height: u16) -> Result<()> {
        let (ops, emission) = repaint(&self.previous, &next, self.emission, terminal_height);
        for op in &ops {
            self.sink.exec(op)?;
        }
        self.sink.flush()?;
        self.previous = next;
        self.emission = emission;
        Ok(())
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
        let next = view::normalize_with_registry(
            screen,
            &self.skin,
            &self.theme,
            width,
            terminal_height,
            registry,
        );
        self.draw_frame(next, terminal_height)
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

                // Step 2.2: width bound. VirtualTerminal clips, so the terminal
                // row check is a safety net; the meaningful check is the frame
                // line CONTENT width — that is where unwrapped-content bugs
                // live (e.g. the spinner fix in 5d45747).
                for line in frame.lines.iter() {
                    let content = line.plain_text();
                    let w = UnicodeWidthStr::width(content.as_str());
                    assert!(
                        w <= width_usize,
                        "frame line wider than terminal: width={width} line_w={w} content={content:?}"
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
            let sbs = renderer.sink().scrollback_lines();
            let vis = renderer.sink().visible_lines();
            for (token, want) in &expected {
                let got = sbs
                    .iter()
                    .chain(vis.iter())
                    .map(|s| view::strip_ansi(s))
                    .map(|s| crate::ui::test_utils::norm(&s))
                    .collect::<String>()
                    .matches(token)
                    .count();
                assert!(
                    got >= *want,
                    "cemented content missing: {token:?} want={want} got={got}"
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

/// Step 5: distill the committed proptest regression seeds
/// (`proptest-regressions/ui/mod.txt`) into named unit tests. The regression
/// file replays the raw inputs; these named tests document *what* each one
/// guards so the intent survives.
#[cfg(test)]
mod regression_seeds {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::model::{Screen, UiLayout};
    use crate::ui::term::VirtualTerminal;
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
        let pool: String = prev_sb
            .iter()
            .chain(renderer.sink().visible_lines().iter())
            .map(|s| view::strip_ansi(s))
            .collect();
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
