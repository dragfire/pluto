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
use pluto_tui::render::{
    FrameOutcome, ReflowOutcome, Region, RenderFrame, RenderLine, ReplayScope,
};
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

/// Live rows this frame expects to be on screen.
///
/// Matched from the same pool as the cement rows so one observed occurrence
/// cannot discharge both obligations.
///
/// A block taller than the viewport is clipped from the top and still shows its
/// tail, so the expectation is the last `height` rows, not none: treating an
/// overflowing block as showing nothing makes a live row that legitimately
/// repeats a cement row's text look like a duplicated transcript row.
fn expected_live_rows(frame: &RenderFrame) -> Vec<String> {
    let live: Vec<&RenderLine> = frame
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .collect();
    let visible = live.len().min(frame.viewport.height.max(1) as usize);
    live[live.len() - visible..]
        .iter()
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

/// The preservation contract for one rendered frame.
///
/// Cement and the expected visible live rows are matched against one pool of
/// observed occurrences, each consumed once. Counting them separately lets a
/// single observed row pay for both obligations: a cement row that vanished,
/// whose text also appears in the live block, satisfies the transcript check
/// from the live occurrence and live fidelity from the same one, and the loss
/// is invisible to both.
///
/// Extracted from the sweep so the oracle itself is testable. A property that
/// can only be exercised through 1024 generated cases is one whose own
/// false positives and negatives are found by whoever hits them next.
fn check_preservation(frame: &RenderFrame, observed: &[String]) -> Result<(), String> {
    let expected = canonical_transcript(frame);
    let visible_live = expected_live_rows(frame);

    let mut unclaimed: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for row in observed {
        *unclaimed.entry(row.as_str()).or_default() += 1;
    }
    for row in expected.iter().chain(visible_live.iter()) {
        let claimed = unclaimed.get_mut(row.as_str()).is_some_and(|count| {
            if *count == 0 {
                false
            } else {
                *count -= 1;
                true
            }
        });
        if !claimed {
            return Err(format!(
                "row missing: {row:?} has no unclaimed occurrence\n \
                 cement={expected:?}\n live={visible_live:?}\n observed={observed:?}"
            ));
        }
    }

    // Nothing claimed twice and nothing extra: every observed occurrence of a
    // canonical row is accounted for by exactly one obligation above.
    for row in expected.iter() {
        let left = unclaimed.get(row.as_str()).copied().unwrap_or(0);
        if left != 0 {
            return Err(format!(
                "transcript row duplicated: {row:?} has {left} occurrence(s) beyond the \
                 transcript and live block\n cement={expected:?}\n live={visible_live:?}\n \
                 observed={observed:?}"
            ));
        }
    }

    // Order, over the cement rows alone.
    let mut cursor = observed.iter();
    for row in &expected {
        if !cursor.by_ref().any(|seen| seen == row) {
            return Err(format!(
                "transcript row out of order: {row:?} not found in sequence\n \
                 expected={expected:?}\n observed={observed:?}"
            ));
        }
    }
    Ok(())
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
        screen.start_session("repaint-root");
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

            // The sweep stands in for the coordinator: a frame the driver
            // cannot place is reconstructed and then drawn by the reconstruction
            // itself, exactly as `ActiveRenderer::reconstruct` does. The
            // canonical frame is the one just compiled, so `watermark` — which
            // `plan_scrollback` advanced over all of its cement — is what the
            // replay leaves in history.
            let reconstructed = match driver
                .render(&frame, &previous)
                .expect("virtual terminal render")
            {
                FrameOutcome::Drawn => false,
                FrameOutcome::ReconstructionRequired(_) => {
                    driver
                        .render_reflow_with_emission(&frame, watermark, ReplayScope::Complete)
                        .expect("virtual reconstruction")
                        == ReflowOutcome::Reconstructed
                }
            };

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
                let observed = observed_rows(driver.backend());
                if let Err(report) = check_preservation(&frame, &observed) {
                    prop_assert!(false, "after {step:?}: {report}");
                }
            }

            // (1) Scrollback is append-only: rows already emitted are
            // never modified, removed, or re-ordered. A reconstruction is the
            // one sanctioned exception — it purges and replays — so it restarts
            // the baseline instead of being compared against it.
            let scrollback = driver.backend().scrollback_lines();
            prop_assert!(
                reconstructed || scrollback.starts_with(previous_scrollback.as_slice()),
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

/// Tests of the oracle itself, not of the renderer.
///
/// The sweep can only report that the oracle and the renderer disagree. These
/// pin which one is wrong, in the two directions that matter: a real loss the
/// oracle must catch, and a legitimate rendering it must not reject.
#[cfg(test)]
mod oracle_tests {
    use super::{check_preservation, expected_live_rows};
    use pluto_tui::geometry::Size;
    use pluto_tui::render::{Region, RenderFrame, RenderLine};

    fn frame(cement: &[&str], live: &[&str], viewport: Size) -> RenderFrame {
        RenderFrame {
            lines: cement
                .iter()
                .enumerate()
                .map(|(index, text)| RenderLine {
                    cement_id: Some(index as u64 + 1),
                    ..RenderLine::new(Region::Cement, *text)
                })
                .chain(live.iter().map(|text| RenderLine::new(Region::Live, *text)))
                .collect(),
            cursor: None,
            viewport,
        }
    }

    fn rows(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| row.to_string()).collect()
    }

    /// A cement row that vanished, whose text the live block also carries. The
    /// single surviving occurrence must not discharge both obligations.
    #[test]
    fn a_lost_cement_row_is_caught_even_when_the_live_block_repeats_its_text() {
        let frame = frame(&["shared"], &["shared"], Size::new(20, 8));

        let report = check_preservation(&frame, &rows(&["shared"]))
            .expect_err("one occurrence cannot satisfy both the transcript and the live block");

        assert!(report.contains("no unclaimed occurrence"), "{report}");
    }

    /// The same texts, both genuinely present. Catching the case above must not
    /// cost this one.
    #[test]
    fn cement_and_live_rows_sharing_text_pass_when_both_are_present() {
        let frame = frame(&["shared"], &["shared"], Size::new(20, 8));

        check_preservation(&frame, &rows(&["shared", "shared"]))
            .expect("both occurrences are present and each discharges one obligation");
    }

    /// An overflowing live block is clipped from the top and still shows its
    /// tail. Measured in a two-row pane: history `["shared"]`, screen
    /// `["tail", "shared"]`. Treating the block as showing nothing rejects the
    /// visible `"shared"` as a duplicated transcript row.
    #[test]
    fn a_clipped_live_block_keeps_its_visible_tail_in_the_expectation() {
        let viewport = Size::new(20, 2);
        let frame = frame(&["shared"], &["clipped", "tail", "shared"], viewport);

        assert_eq!(expected_live_rows(&frame), rows(&["tail", "shared"]));
        check_preservation(&frame, &rows(&["shared", "tail", "shared"]))
            .expect("the clipped block's visible tail is legitimate, not a duplicate");
    }

    /// Clipping does not excuse a loss: the cement row is gone and only the
    /// live tail remains.
    #[test]
    fn a_clipped_live_block_does_not_excuse_a_missing_cement_row() {
        let viewport = Size::new(20, 2);
        let frame = frame(&["shared"], &["clipped", "tail", "shared"], viewport);

        let report = check_preservation(&frame, &rows(&["tail", "shared"]))
            .expect_err("the cement occurrence is missing");

        assert!(report.contains("no unclaimed occurrence"), "{report}");
    }
}
