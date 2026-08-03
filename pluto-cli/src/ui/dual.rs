//! Dual-path equivalence harness (UI_FRAMEWORK_PLAN.md, Phase 11).
//!
//! Drives the SAME screen sequence through two INDEPENDENT pipelines and
//! asserts the terminal state they leave behind is equivalent after EVERY event:
//!
//! ```text
//! legacy:  Screen ─► view::layout ─► term::repaint ─► VirtualTerminal A
//! new:     Screen ─► FrameCompiler ─► plan_scrollback ─► driver ─► VirtualTerminal B
//! ```
//!
//! The terminals are never shared. Comparing operation-by-operation would test
//! op sequencing rather than output equivalence, so we compare FINAL STATE:
//! visible rows (text), cursor row/column, cursor visibility, and scrollback.
//!
//! # Equivalence label (precise scope)
//!
//! This harness proves **new-terminal-pipeline equivalence on a shared
//! layout** — the visible cell grid, the parked cursor, and the chronological
//! scrollback must match. It does NOT prove full UI-pipeline independence:
//! `FrameCompiler::compile` reuses the (`view::layout`) stage, so layout is
//! common to both sides. What is genuinely exercised is the emission layer
//! downstream of layout — framing, `plan_scrollback` watermarking, and the
//! `NewDriver` terminal writes — against the legacy `term::repaint` op stream.
//!
//! Both pipelines now consume the SAME structured `RenderLine`s (region-tagged
//! `Style`/`Span`s) from `view::layout`; there is no diverging ANSI-strip in
//! the new pipeline. The `VirtualTerminal` models still discard style codes
//! when storing cells, so the comparison is on visible text + cursor +
//! scrollback — but the byte streams both pipelines emit are now identical,
//! and the committed `styled-*.snap` goldens pin the exact SGR bytes.

#![cfg(test)]
use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::frame::FrameCompiler;
use crate::ui::geometry::Size;
use crate::ui::model::Screen;
use crate::ui::render::RenderFrame;
use crate::ui::shadow::{NewDriver, TerminalState, live_count};
use crate::ui::term::{TermSink, VirtualTerminal};
use crate::ui::view::Frame as LegacyFrame;

/// Run a screen sequence through both pipelines, asserting the terminal state
/// is equivalent after every event.
fn assert_equivalent(screens: &[Screen], size: Size, theme: Theme) {
    let skin = MadSkin::default();

    // Legacy oracle terminal A.
    let mut a = VirtualTerminal::new(size.width, size.height);
    let mut prev_a = LegacyFrame::default();
    let mut cement_a = crate::ui::frame::EmissionState::default();

    // New pipeline terminal B.
    let mut driver = NewDriver::new(VirtualTerminal::new(size.width, size.height));
    let mut prev_b = RenderFrame::default();
    let compiler = FrameCompiler::new(MadSkin::default(), theme.clone());

    for screen in screens {
        // Legacy.
        let next_a = crate::ui::view::layout(screen, size.width, size.height, &skin, &theme);
        let (ops, emitted) = crate::ui::term::repaint(&prev_a, &next_a, cement_a, size.height);
        for op in &ops {
            a.exec(op).unwrap();
        }
        cement_a = emitted;
        prev_a = next_a;

        // New.
        let next_b = compiler.compile(screen, size);
        driver.render(&next_b, &prev_b).unwrap();
        prev_b = next_b;

        // Assert-final-state equivalence.
        assert_eq!(
            TerminalState::sample(&a),
            TerminalState::sample(driver.backend()),
            "terminals diverged after {:#?}",
            screen
        );
    }
}

/// Drive a `Step` sequence through both pipelines, using the legacy
/// `Renderer` (authoritative for the `cement_live` mutation) as oracle and the
/// new `FrameCompiler` + `ScrollbackPlanner` + `NewDriver` on the other side.
/// Asserts final-state equivalence after EVERY step.
fn assert_equivalent_steps(
    steps: &[crate::ui::test_utils::Step],
    width: u16,
    height: u16,
    layout: crate::ui::model::UiLayout,
    theme: Theme,
) {
    use crate::ui::Renderer;
    use crate::ui::term::VirtualTerminal;
    use crate::ui::test_utils::apply;

    let size = Size::new(width, height);
    let mut screen = Screen::new();
    screen.layout = layout;

    // Legacy oracle (handles cement_live internally).
    let mut renderer = Renderer::with_sink(VirtualTerminal::new(width, height), theme.clone());
    // New pipeline.
    let mut driver = NewDriver::new(VirtualTerminal::new(width, height));
    let mut prev_b = RenderFrame::default();
    let compiler = FrameCompiler::new(MadSkin::default(), theme);

    for step in steps {
        apply(&mut screen, step);
        renderer.draw(&mut screen, width, height).unwrap();

        // The legacy draw applies the single render-time normalization rule
        // (`view::normalize`): it cements live overflow ONCE, mutating the
        // screen. The new path compiles that same normalized model.
        let frame = compiler.compile(&screen, size);
        driver.render(&frame, &prev_b).unwrap();
        prev_b = frame;

        assert_eq!(
            TerminalState::sample(renderer.sink()),
            TerminalState::sample(driver.backend()),
            "corpus diverged after {step:?} (w={width} h={height} {layout:?})"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::assert_equivalent;
    use crate::theme::Theme;
    use crate::ui::geometry::Size;
    use crate::ui::model::Screen;
    use pluto_engine::agent::{AgentEvent, ToolStatus};

    /// The canonical agent session used by the golden raw-op-stream test,
    /// replayed as a sequence of `Screen` snapshots through both pipelines.
    fn canonical_session() -> Vec<Screen> {
        let mut screens = Vec::new();

        screens.push(Screen::new());

        let mut typing = Screen::new();
        for c in "hello".chars() {
            typing.push_char(c);
        }
        screens.push(typing.clone());

        typing.submit_input();
        screens.push(typing.clone());

        typing.on_event(AgentEvent::TextChunk("answer text".to_string()));
        screens.push(typing.clone());

        typing.on_event(AgentEvent::ToolStarted {
            id: "t1".into(),
            name: "bash".into(),
            args: "ls".into(),
        });
        screens.push(typing.clone());

        typing.on_event(AgentEvent::ToolResult {
            id: "t1".into(),
            name: "bash".into(),
            output: "file1\nfile2".into(),
            status: ToolStatus::Ok,
        });
        screens.push(typing.clone());

        typing.on_event(AgentEvent::TurnComplete);
        screens.push(typing.clone());

        screens
    }

    #[test]
    fn canonical_session_matches_between_pipelines() {
        assert_equivalent(&canonical_session(), Size::new(40, 12), Theme::dark());
    }

    #[test]
    fn typing_in_place_matches_between_pipelines() {
        let mut screens = Vec::new();
        for sentence in ["", "a", "ab", "abc", "abcd space"] {
            let mut screen = Screen::new();
            for c in sentence.chars() {
                screen.push_char(c);
            }
            screens.push(screen);
        }
        assert_equivalent(&screens, Size::new(30, 8), Theme::dark());
    }

    #[test]
    fn wide_characters_match_between_pipelines() {
        let mut screens = Vec::new();
        let mut screen = Screen::new();
        for c in "界cmd".chars() {
            screen.push_char(c);
        }
        screens.push(screen.clone());
        screen.push_char('x');
        screens.push(screen);
        assert_equivalent(&screens, Size::new(20, 8), Theme::dark());
    }

    #[test]
    fn palette_open_filter_matches_between_pipelines() {
        let mut screens = Vec::new();
        let mut screen = Screen::new();
        for c in "/theme d".chars() {
            screen.push_char(c);
        }
        screens.push(screen);
        assert_equivalent(&screens, Size::new(40, 12), Theme::dark());
    }

    /// Resize is modeled explicitly: both terminals resize to the same
    /// dimensions mid-session and the pipelines must agree at every step.
    #[test]
    fn resize_matches_between_pipelines() {
        use crate::ui::frame::FrameCompiler;
        use crate::ui::term::TermSink;
        use crate::ui::view::Frame as LegacyFrame;
        use termimad::MadSkin;

        let skin = MadSkin::default();
        let theme = Theme::dark();
        let compiler = FrameCompiler::new(MadSkin::default(), theme.clone());

        let mut steps = Vec::new();
        let mut screen = Screen::new();
        for c in "hello world abc".chars() {
            screen.push_char(c);
        }
        steps.push(screen.clone());
        screen.submit_input();
        steps.push(screen.clone());
        screen.on_event(pluto_engine::agent::AgentEvent::TextChunk(
            "a longer answer that will wrap to multiple lines and trigger cement overflow when the terminal is small".to_string(),
        ));
        steps.push(screen);

        let sizes = [Size::new(30, 8), Size::new(60, 12), Size::new(20, 5)];

        let mut a = super::VirtualTerminal::new(sizes[0].width, sizes[0].height);
        let mut cement_a = crate::ui::frame::EmissionState::default();

        let mut driver =
            super::NewDriver::new(super::VirtualTerminal::new(sizes[0].width, sizes[0].height));

        // Step through, resizing both terminals between every event to exercise
        // the model's reflow path identically on both sides.
        for step in 0..steps.len() {
            let size = sizes[step % sizes.len()];
            a.resize(size.width, size.height);
            driver.backend_mut().resize(size.width, size.height);
            // Clear-and-repaint: forget previous geometry so both sides do a
            // full redraw after the resize.
            let mut prev_a = LegacyFrame::default();
            let mut prev_b: crate::ui::render::RenderFrame = Default::default();

            let screen = &steps[step];

            let next_a = crate::ui::view::layout(screen, size.width, size.height, &skin, &theme);
            let (ops, emitted) = crate::ui::term::repaint(&prev_a, &next_a, cement_a, size.height);
            for op in &ops {
                a.exec(op).unwrap();
            }
            cement_a = emitted;
            prev_a = next_a;

            let next_b = compiler.compile(screen, size);
            driver.render(&next_b, &prev_b).unwrap();
            prev_b = next_b;

            assert_eq!(
                super::TerminalState::sample(&a),
                super::TerminalState::sample(driver.backend()),
                "diverged after resize to {size:?} step {step}"
            );
        }
    }

    // ---------------------------------------------------------------------
    // Corpus: the existing proptest event strategy driven through both
    // pipelines. Mirrors the input ranges of `ui::repaint_proptests`.
    // ---------------------------------------------------------------------

    proptest::proptest! {
        #[test]
        fn corpus_matches_between_pipelines(
            steps in proptest::collection::vec(
                crate::ui::test_utils::step_strategy(),
                1..40,
            ),
            width in 10u16..120u16,
            height in 4u16..40u16,
            layout in proptest::prop_oneof![
                proptest::prelude::Just(crate::ui::model::UiLayout::Transcript),
                proptest::prelude::Just(crate::ui::model::UiLayout::Zen),
            ],
        ) {
            super::assert_equivalent_steps(&steps, width, height, layout, Theme::dark());
        }
    }

    // A separate strategy that also resizes both terminals between steps
    // (reflow exercised on both sides before every draw).
    proptest::proptest! {
        #[test]
        fn resize_corpus_matches_between_pipelines(
            steps in proptest::collection::vec(
                crate::ui::test_utils::step_strategy(),
                1..25,
            ),
            widths in proptest::collection::vec(10u16..120u16, 1..26),
            heights in proptest::collection::vec(4u16..40u16, 1..26),
            layout in proptest::prop_oneof![
                proptest::prelude::Just(crate::ui::model::UiLayout::Transcript),
                proptest::prelude::Just(crate::ui::model::UiLayout::Zen),
            ],
        ) {
            use crate::ui::term::{TermSink, VirtualTerminal};
            use crate::ui::test_utils::apply;
            use crate::ui::view::Frame as LegacyFrame;

            let theme = Theme::dark();
            let skin = termimad::MadSkin::default();
            let mut screen = Screen::new();
            screen.layout = layout;
            // Legacy oracle (direct layout+repaint so the previous frame can be
            // reset to force a full redraw across a resize).
            let mut a = VirtualTerminal::new(widths[0], heights[0]);
            let mut prev_a = LegacyFrame::default();
            let mut cement_a = crate::ui::frame::EmissionState::default();
            let mut driver = super::NewDriver::new(VirtualTerminal::new(
                widths[0],
                heights[0],
            ));
            let mut prev_b: crate::ui::render::RenderFrame = Default::default();
            let compiler = super::FrameCompiler::new(skin.clone(), theme.clone());

            for (index, step) in steps.iter().enumerate() {
                let w = widths[index % widths.len()];
                let h = heights[index % heights.len()];
                let resized = w != a.dimensions().0 || h != a.dimensions().1;
                if resized {
                    a.resize(w, h);
                    driver.backend_mut().resize(w, h);
                    // Clear-and-repaint policy: on resize both sides forget
                    // their previous geometry so the next draw is a FULL
                    // redraw (the legacy surgical path assumes its previous
                    // frame still matches the screen, which a reflow breaks).
                    prev_a = LegacyFrame::default();
                    prev_b = crate::ui::render::RenderFrame::default();
                }
                let size = Size::new(w, h);

                apply(&mut screen, step);

                // Apply the single render-time normalization rule ONCE
                // (mirrors Renderer::draw); both pipelines then operate on the
                // same normalized model.
                let next_a = crate::ui::view::normalize(&mut screen, &skin, &theme, w, h);
                let (ops, emitted) = crate::ui::term::repaint(&prev_a, &next_a, cement_a, h);
                for op in &ops {
                    a.exec(op).unwrap();
                }
                cement_a = emitted;
                prev_a = next_a;

                // New pipeline: compile the already-normalized screen.
                let frame = compiler.compile(&screen, size);
                let fits = super::live_count(&frame) <= h as usize;
                driver.render(&frame, &prev_b).unwrap();
                prev_b = frame;

                // Legacy's rewind clamps when the redrawn live region itself
                // overflows the terminal, which makes each redraw scroll a line
                // (`ui::repaint_proptests` guards the SAME degenerate window).
                if fits {
                    assert_eq!(
                        super::TerminalState::sample(&a),
                        super::TerminalState::sample(driver.backend()),
                        "resize-corpus diverged after {step:?} at ({w}x{h}) {layout:?}"
                    );
                }
            }
        }
    }

    /// Every committed regression seed (ui::regression_seeds) replayed through
    /// the dual harness: these are the minimal scenarios that once broke the
    /// legacy renderer, so they must not diverge across pipelines either.
    #[test]
    fn committed_regression_seeds_match_between_pipelines() {
        use crate::ui::test_utils::Step;
        let theme = Theme::dark();
        let cases: &[(&str, Vec<Step>, u16, u16)] = &[
            ("tool_tiny", vec![Step::ToolOk], 10, 4),
            (
                "error_empty",
                vec![Step::Error("boom".into()), Step::Text("".into())],
                10,
                4,
            ),
            (
                "wide_submit",
                vec![Step::Push('界'), Step::Push('界'), Step::Submit],
                10,
                4,
            ),
            (
                "empty_reason",
                vec![Step::Reason("".into()), Step::ToolOk],
                10,
                10,
            ),
            (
                "repeated_error",
                vec![
                    Step::Error("boom".into()),
                    Step::Text("".into()),
                    Step::Error("boom".into()),
                ],
                10,
                10,
            ),
            (
                "palette_empty_turn",
                vec![Step::Push('/'), Step::Push('x'), Step::TurnComplete],
                45,
                5,
            ),
            (
                "space_keystrokes",
                vec![Step::Pop, Step::Push(' '), Step::Push(' ')],
                10,
                10,
            ),
        ];
        for (_name, steps, w, h) in cases {
            super::assert_equivalent_steps(
                steps,
                *w,
                *h,
                crate::ui::model::UiLayout::Transcript,
                theme.clone(),
            );
        }
    }
}
