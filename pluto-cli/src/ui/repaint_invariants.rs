//! Generative sweep over the repaint pipeline.
//!
//! These are the properties `regression_seeds` cannot express: each named seed
//! there guards one failure that was already found, while this searches the
//! (step sequence × width × height × layout × activity detail × experiment) space
//! that produced them. The
//! sweep was lost in "remove legacy UI pipeline" because it was written against
//! the deleted `Renderer::with_sink`; the invariants themselves were never
//! legacy, and three of them each corresponded to a bug that shipped afterwards
//! (an over-tall live block duplicating its body into scrollback, a stuck
//! watermark re-emitting the session header, and unbounded headline width).
//!
//! Any failure found here gets distilled into a named `regression_seeds` test,
//! per the rule in `AGENTS.md` — the seed documents *what* it guards, this
//! documents *how* it was found.

use proptest::prelude::*;
use unicode_width::UnicodeWidthStr;

use crate::ui::experiments::{Experiment, Experiments};
use crate::ui::screen::{ActivityDetail, Screen, UiLayout};
use crate::ui::test_utils::{Fixture, apply, norm, step_strategy};
use crate::ui::view;
use pluto_tui::driver::FrameDriver;
use pluto_tui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use pluto_tui::geometry::{Size, inline_content_width};
use pluto_tui::render::{Region, RenderFrame};
use pluto_tui::term::VirtualTerminal;
use pluto_tui::theme::Theme;

proptest! {
    #[test]
    fn repaint_preserves_scrollback_watermark_width_and_live_fidelity(
        steps in proptest::collection::vec(step_strategy(), 1..40),
        width in 10u16..120u16,
        height in 4u16..40u16,
        layout in prop_oneof![Just(UiLayout::Transcript), Just(UiLayout::Zen)],
        // The rail only exists in compact, so a sweep fixed to the default
        // (verbose) could never reach the rail invariant below.
        detail in prop_oneof![
            Just(ActivityDetail::Compact),
            Just(ActivityDetail::Verbose),
        ],
        // Each shipped experiment gets one representative arm. The gate is
        // intentionally not a power set: individual flags need coverage before
        // combinations are useful, and all combinations multiply an already
        // broad layout/step sweep.
        experiments in prop_oneof![
            Just(Experiments::default()),
            Just(Experiments::with(&[Experiment::PhasedLlmLive])),
            Just(Experiments::with(&[Experiment::TerminalBlocks])),
            Just(Experiments::with(&[Experiment::UnifiedPickers])),
            Just(Experiments::with(&[Experiment::PaletteGroups])),
            Just(Experiments::with(&[Experiment::StateBand])),
        ],
    ) {
        let size = Size::new(width, height);
        let content_width =
            inline_content_width(width).expect("width strategy starts at 10");
        let mut screen = Screen::new();
        screen.layout = layout;
        screen.set_activity_detail(detail);
        screen.set_experiments(experiments);
        let compiler = FrameCompiler::new(Theme::dark());
        let mut driver = FrameDriver::new(VirtualTerminal::new(width, height));

        // Mirror of the driver's watermark. `plan_scrollback` is the
        // planner under test, so tracking our own copy asserts the
        // invariant where it lives rather than reaching into the driver.
        let mut watermark = EmissionState::default();
        let mut previous = RenderFrame::default();
        let mut previous_scrollback: Vec<String> = Vec::new();
        let mut fixture = Fixture::default();
        // Every cement row the model has ever declared. Scrollback is
        // permanent, so a row that reaches it must have been cement in the
        // frame that emitted it; live rows are redrawn, never durable.
        let mut declared_cement: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        for (seq, step) in steps.iter().enumerate() {
            apply(&mut screen, step, seq, &mut fixture);
            let frame = compiler.compile_layout(
                view::normalize(&mut screen, compiler.theme(), content_width, height),
                size,
            );

            // (7) A call id occupies at most one rail row, across cemented
            // receipts and the live rail together. Cement is never revised,
            // so a call cemented mid-flight whose result then lands in a
            // fresh rail renders twice — once frozen at `•`, once at `✓`.
            // Three of these in one turn is what shipped.
            let mut rows_by_id: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for (id, _) in screen.transcript().rail_rows() {
                *rows_by_id.entry(id).or_default() += 1;
            }
            if let Some((id, count)) = rows_by_id.iter().find(|&(_, count)| *count > 1) {
                prop_assert!(
                    false,
                    "call {id:?} occupies {count} rail rows after {step:?}: {:?}",
                    screen.transcript().rail_rows()
                );
            }

            // (8) Cement ids are unique and strictly increasing. Nothing
            // above notices a repeat: the rows still render, still append,
            // and still only carry cement. But `expanded_items` is keyed by
            // this id, so two items sharing one id means a single `/expand`
            // gives both a companion — or gives the wrong one. Found by
            // mutation, not by a shipped bug: freezing `next_cement_id`
            // passed the whole sweep and all of `regression_seeds`.
            let mut highest: Option<u64> = None;
            for item in screen.cemented() {
                prop_assert!(
                    highest.is_none_or(|previous| item.id > previous),
                    "cement id {} does not exceed {:?} after {step:?}: {:?}",
                    item.id,
                    highest,
                    screen.cemented().iter().map(|item| item.id).collect::<Vec<_>>()
                );
                highest = Some(item.id);
            }

            let before = watermark;
            let _ = plan_scrollback(&frame, &mut watermark);
            // (2) The append-once watermark never rewinds. A decrease
            // means a cement block is eligible for a second emission.
            prop_assert!(
                watermark.emitted_cement >= before.emitted_cement,
                "watermark rewound: {} -> {}",
                before.emitted_cement,
                watermark.emitted_cement
            );

            // (3) The final terminal column stays free: writing it puts
            // xterm-compatible terminals into wrap-pending state, where a
            // later resize reflows volatile rows into native scrollback.
            for line in &frame.lines {
                let rendered = line.plain_text();
                let rendered_width = UnicodeWidthStr::width(rendered.as_str());
                prop_assert!(
                    rendered_width < width as usize,
                    "frame line reached the wrap-pending column: \
                     width={width} line_width={rendered_width} content={rendered:?}"
                );
            }

            for line in frame.lines.iter().filter(|l| l.region == Region::Cement) {
                declared_cement.insert(norm(&line.plain_text()));
            }

            driver.render(&frame, &previous).expect("virtual terminal render");

            // (6) Only cement reaches scrollback. A live row that scrolls
            // into native history can never be reclaimed by the next
            // frame's rewind, so the block is repainted below its own
            // leaked rows — this is what `7c2249e` fixed, and the reason
            // an over-tall live block must route to the clipping path.
            for row in driver.backend().scrollback_lines() {
                let row = norm(&row);
                if row.is_empty() {
                    continue;
                }
                prop_assert!(
                    declared_cement.contains(&row),
                    "non-cement row leaked into scrollback after {step:?}: {row:?}"
                );
            }

            // (1) Scrollback is append-only: rows already emitted are
            // never modified, removed, or re-ordered.
            let scrollback = driver.backend().scrollback_lines();
            prop_assert!(
                scrollback.starts_with(previous_scrollback.as_slice()),
                "scrollback mutated after {step:?}:\n prev={previous_scrollback:?}\n cur={scrollback:?}"
            );
            previous_scrollback = scrollback;

            for row in driver.backend().visible_lines() {
                let row_width = UnicodeWidthStr::width(row.trim_end());
                prop_assert!(
                    row_width <= width as usize,
                    "visible row wider than the terminal: {row:?}"
                );
            }

            // (5) Live-region fidelity: every non-cement line is on screen,
            // in order. Only checkable when the live block fits — a block
            // taller than the viewport is legitimately clipped, which is
            // the behavior `render_explicit` exists to provide.
            if frame.lines.iter().filter(|l| l.region != Region::Cement).count()
                <= height as usize
            {
                let visible = driver
                    .backend()
                    .visible_lines()
                    .iter()
                    .map(|row| norm(row))
                    .collect::<Vec<_>>();
                let mut cursor = visible.iter();
                for line in frame.lines.iter().filter(|l| l.region != Region::Cement) {
                    let expected = norm(&line.plain_text());
                    if expected.is_empty() {
                        continue;
                    }
                    prop_assert!(
                        cursor.by_ref().any(|row| row == &expected),
                        "live line missing from the terminal after {step:?}: \
                         {expected:?} not found in order within {visible:?}"
                    );
                }
            }

            previous = frame;
        }
    }
}
