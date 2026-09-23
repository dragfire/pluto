//! Generative sweep over the repaint pipeline.
//!
//! These are the properties `regression_seeds` cannot express: each named seed
//! there guards one failure that was already found, while this searches the
//! (step sequence × width × height × layout × activity detail × experiment) space
//! that produced them.
//!
//! The properties are independent of the harness they happen to be driven
//! through. Replacing the renderer is a reason to port this file, never a reason
//! to delete it with the pipeline it was written against: three of these
//! invariants each correspond to a defect that reaches the terminal and no unit
//! test sees — an over-tall live block duplicating its body into scrollback, a
//! stuck watermark re-emitting the session header, and unbounded headline width.
//!
//! Any failure found here gets distilled into a named `regression_seeds` test:
//! the seed documents *what* it guards, this documents *how* it was found.

use proptest::prelude::*;
use unicode_width::UnicodeWidthStr;

use crate::ui::screen::Screen;
use crate::ui::screen::statusline::UiLayout;
use crate::ui::test_utils::{Fixture, apply, norm, step_strategy};
use crate::ui::transcript::ActivityDetail;
use crate::ui::view;
use pluto_tui::driver::FrameDriver;
use pluto_tui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use pluto_tui::geometry::{Size, inline_content_width};
use pluto_tui::render::{Region, RenderFrame};
use pluto_tui::term::VirtualTerminal;
use pluto_tui::theme::Theme;

/// The canonical transcript `frame` says the terminal should be showing, in
/// order.
///
/// Derived from the compiled frame's cement rows, so it is independent of
/// `plan_scrollback` (the planner under test) and of whatever the backend
/// emitted. It is *not* independent of the compiler — the rows are already
/// wrapped to the content width, one per terminal row — which is what makes it
/// buildable: re-deriving the wrap here would be a second renderer, and would
/// disagree with the real one on exactly the wide and combining characters
/// `step_strategy` generates.
///
/// Trailing padding is the terminal's, so it is trimmed. Interior spacing is
/// content and is kept: `norm()` strips all whitespace and collapses
/// multiplicity, which is precisely what this property has to see.
fn canonical_transcript(frame: &RenderFrame) -> Vec<String> {
    frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement)
        .map(|line| line.plain_text().trim_end().to_string())
        .filter(|row| !row.is_empty())
        .collect()
}

/// Rows the terminal is showing, history first.
fn observed_rows(terminal: &VirtualTerminal) -> Vec<String> {
    terminal
        .scrollback_lines()
        .into_iter()
        .chain(terminal.visible_lines())
        .map(|row| row.trim_end().to_string())
        .filter(|row| !row.is_empty())
        .collect()
}

/// Whether a volatile overlay is covering the transcript in this frame.
///
/// While one is up the transcript may legitimately be absent from both history
/// and screen, so preservation is only checkable on the frames either side.
fn transcript_is_covered(frame: &RenderFrame) -> bool {
    frame
        .lines
        .iter()
        .any(|line| line.region.is_volatile_overlay())
}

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
    ) {
        let size = Size::new(width, height);
        let content_width =
            inline_content_width(width).expect("width strategy starts at 10");
        let mut screen = Screen::new();
        screen.set_layout(layout);
        screen.set_activity_detail(detail);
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
            for item in screen.transcript().cemented() {
                prop_assert!(
                    highest.is_none_or(|previous| item.id > previous),
                    "cement id {} does not exceed {:?} after {step:?}: {:?}",
                    item.id,
                    highest,
                    screen.transcript().cemented().iter().map(|item| item.id).collect::<Vec<_>>()
                );
                highest = Some(item.id);
            }

            let before = watermark;
            watermark = plan_scrollback(&frame, watermark).next_emission;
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
            // leaked rows. That is why an over-tall live block has to route
            // to the clipping path.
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

            // (9) The canonical transcript is present, in order, exactly
            // once. This is the property `declared_cement` above cannot
            // express: it is a set of whitespace-stripped strings, so it
            // sees neither a row appearing twice nor two legitimate rows
            // with the same text collapsing into one. Both terminal
            // defects that reached a user were multiplicity failures.
            //
            // Only checkable while the transcript is not covered: a
            // full-height overlay may legitimately displace it from both
            // history and screen until it closes.
            if !transcript_is_covered(&frame) {
                let expected = canonical_transcript(&frame);
                let observed = observed_rows(driver.backend());

                // Order and presence: every cement row, in sequence.
                let mut cursor = observed.iter();
                for row in &expected {
                    prop_assert!(
                        cursor.by_ref().any(|seen| seen == row),
                        "transcript row missing or out of order after {step:?}: \
                         {row:?} not found in sequence\n expected={expected:?}\n observed={observed:?}"
                    );
                }

                // Multiplicity: a cement row may also be on screen as a
                // live row with the same text, so the live block bounds
                // what is legitimate above the transcript's own count.
                let mut expected_counts: std::collections::HashMap<&str, usize> =
                    std::collections::HashMap::new();
                for row in &expected {
                    *expected_counts.entry(row.as_str()).or_default() += 1;
                }
                let mut live_counts: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for line in frame.lines.iter().filter(|l| l.region != Region::Cement) {
                    let text = line.plain_text().trim_end().to_string();
                    if !text.is_empty() {
                        *live_counts.entry(text).or_default() += 1;
                    }
                }
                for (row, count) in &expected_counts {
                    let seen = observed.iter().filter(|seen| seen.as_str() == *row).count();
                    let allowed = count + live_counts.get(*row).copied().unwrap_or(0);
                    prop_assert!(
                        seen <= allowed,
                        "transcript row duplicated after {step:?}: {row:?} appears {seen} \
                         times, transcript has {count} and the live block {}\n observed={observed:?}",
                        live_counts.get(*row).copied().unwrap_or(0)
                    );
                }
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
