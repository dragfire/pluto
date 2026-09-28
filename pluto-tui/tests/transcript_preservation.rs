//! Systematic exploration of the transitions the specification in
//! [`rowspec`] governs.
//!
//! Three layers, in increasing breadth and decreasing precision about what was
//! covered:
//!
//! 1. Named regressions — one per minimized failing sequence this harness found.
//! 2. Bounded exhaustive exploration over an explicitly documented finite
//!    domain. This is the only layer that can say *every* state was reached,
//!    and it says so only about that domain.
//! 3. A generated sweep over larger panes and longer sequences, with proptest
//!    shrinking to minimize whatever it finds.

mod rowspec;

use proptest::prelude::*;
use rowspec::{Action, Cement, Change, Mutation, Scenario};

use pluto_tui::render::ReplayScope;

/// The action vocabulary the exhaustive layer enumerates.
///
/// Overlay heights are `1` (shorter than any pane here, so a band survives) and
/// `9` (taller than any pane here, so the overlay fills the viewport and the
/// band vanishes). Those are the two sides of every boundary in the coverage
/// contracts; intermediate heights are reached by `Preview` changing the pane
/// height underneath a fixed overlay.
fn vocabulary() -> Vec<Action> {
    vec![
        Action::Append(Cement::Unique),
        Action::Append(Cement::Blank),
        Action::Append(Cement::Repeat),
        Action::GrowLive,
        Action::ShrinkLive,
        Action::OpenOverlay(1),
        Action::OpenOverlay(9),
        Action::ResizeOverlay(1),
        Action::ResizeOverlay(9),
        Action::RepaintOverlay,
        Action::CloseOverlay,
        Action::NotifyResize,
        Action::Preview(5),
        // One row, because that is where a scroll region computed from the old
        // live top reaches past the pane bottom and the terminal refuses it.
        Action::Reshape(1, ReplayScope::Complete),
        Action::Reshape(2, ReplayScope::Complete),
        Action::Reshape(5, ReplayScope::Bounded),
        Action::Reconstruct(ReplayScope::Complete),
        Action::Reconstruct(ReplayScope::Bounded),
        Action::FailDuring(Mutation::Append, 7),
        Action::FailDuring(Mutation::OpenOverlay, 11),
    ]
}

/// Depth-first exploration to `depth`, checking every contract after every
/// transition rather than only at the end of a sequence.
///
/// Inapplicable actions are pruned (`Scenario::applicable`), so the tree is over
/// transitions that change something. A failure returns the sequence that
/// produced it, which is already minimal in length for that configuration
/// because the search is breadth-ordered within each depth.
fn explore(height: u16, floor: u16, depth: usize, vocabulary: &[Action]) -> Result<usize, String> {
    explore_from(&[], height, floor, depth, vocabulary)
}

/// The same, from a prepared starting state.
///
/// `prefix` is replayed before each sequence and must be applicable throughout,
/// so a domain can start where the interesting one begins — after a bounded
/// replay, say — instead of spending its depth budget getting there.
fn explore_from(
    prefix: &[Action],
    height: u16,
    floor: u16,
    depth: usize,
    vocabulary: &[Action],
) -> Result<usize, String> {
    let mut explored = 0usize;
    let mut stack: Vec<Vec<Action>> = vocabulary.iter().map(|action| vec![*action]).collect();
    stack.reverse();
    while let Some(sequence) = stack.pop() {
        let mut scenario = Scenario::new(height, floor);
        for action in prefix {
            assert!(
                scenario.applicable(*action),
                "the prefix {prefix:?} is not applicable at {action:?}, so this domain does \
                 not start where it says it does"
            );
            scenario.step(*action)?;
        }
        let mut applicable = true;
        for action in &sequence {
            if !scenario.applicable(*action) {
                applicable = false;
                break;
            }
            scenario.step(*action)?;
        }
        if !applicable {
            continue;
        }
        explored += 1;
        if sequence.len() < depth {
            for action in vocabulary.iter().rev() {
                let mut next = sequence.clone();
                next.push(*action);
                stack.push(next);
            }
        }
    }
    Ok(explored)
}

/// The exhaustively explored domain, stated so that what this proves is not
/// mistaken for correctness at large.
///
/// - Pane widths: one, `rowspec::WIDTH`. Width enters the driver's row
///   accounting only through coordinate clamping, and every token here is
///   narrower than the pane, so no row wraps.
/// - Pane heights: 1 through 4, plus whatever `Preview` grows them to (5) and
///   `Reshape` resizes them to (1, 2, 5).
/// - Startup shell floors: every row of each pane, `0..height`.
/// - Live block heights: 1 through `height + 1`, reached by `GrowLive`.
/// - Overlay heights: 1 and 9 — shorter than the pane and taller than it.
/// - Retained sequences: the caller's bounded policy keeps the first row and
///   the last two; a complete replay keeps all of them.
/// - Sequence length: `DEPTH` transitions, or four from the compound layer's
///   prepared start.
///
/// The three layers below explore 21,646, 133,931 and 25,836 applicable
/// sequences respectively, checking every contract after every transition. Those
/// counts are asserted so that a change which prunes the domain fails rather than
/// quietly proving less. Nothing outside this domain is claimed.
///
/// The first two apply one change per frame. That is the common production shape
/// — one event, one draw — but it is not the only one, and a frame carrying
/// several changes bypassed a preflight that asked what was already covered. The
/// third layer exists for that: `Action::Change` mutates without drawing, so
/// `Draw` renders everything since the last frame at once.
///
/// A sequence stops at an injected output failure: that ends the driver's
/// rendering lifecycle, so there is nothing after it to explore.
const DEPTH: usize = 3;

/// The full vocabulary at `DEPTH`, over every pane height and startup floor.
#[test]
fn bounded_exhaustive_exploration_of_the_full_vocabulary() {
    let vocabulary = vocabulary();
    let mut explored = 0usize;
    for height in 1..=4u16 {
        for floor in 0..height {
            explored += explore(height, floor, DEPTH, &vocabulary)
                .unwrap_or_else(|failure| panic!("{failure}"));
        }
    }
    // Exact, so that a change which silently prunes most of the domain — an
    // `applicable` rule that stops matching, a vocabulary entry that stops
    // being constructible — fails here instead of quietly proving less.
    assert_eq!(
        explored, 21_646,
        "the explored sequence count changed; the domain is no longer the one recorded above"
    );
}

/// The coverage and reconstruction transitions at greater depth.
///
/// The sequences that break row accounting are longer than `DEPTH`: a
/// reconstruction, then an over-tall overlay, then filtering it shorter, then an
/// append is four transitions before anything is observable. This layer drops
/// the actions that do not interact with placement (previews, failure
/// injection, repaints) and spends the budget on length instead.
#[test]
fn bounded_exhaustive_exploration_of_coverage_and_reconstruction() {
    let vocabulary = [
        Action::Append(Cement::Unique),
        Action::Append(Cement::Blank),
        Action::GrowLive,
        Action::ShrinkLive,
        Action::OpenOverlay(1),
        Action::OpenOverlay(9),
        Action::ResizeOverlay(1),
        Action::ResizeOverlay(9),
        Action::CloseOverlay,
        Action::Reconstruct(ReplayScope::Complete),
        Action::Reconstruct(ReplayScope::Bounded),
    ];
    let mut explored = 0usize;
    for (height, floor) in [(2u16, 0u16), (2, 1), (4, 0), (4, 2), (4, 3), (6, 4)] {
        explored +=
            explore(height, floor, 5, &vocabulary).unwrap_or_else(|failure| panic!("{failure}"));
    }
    assert_eq!(
        explored, 133_931,
        "the explored sequence count changed; the domain is no longer the one recorded above"
    );
}

/// Changes batched into one frame, from a state with no canonical offset.
///
/// The layer the other two cannot reach. They apply one change per frame, so a
/// frame that grows an overlay over band rows *and* appends cement never gets
/// built — and that frame creates the coverage and the eviction together, which
/// is how it bypassed a preflight that asked what was already hidden.
///
/// The prefix is where the interesting domain begins rather than something the
/// depth budget has to reach: four rows appended and drawn, then a bounded replay,
/// which leaves history holding a sequence the canonical rows cannot index. Every
/// sequence below starts there.
#[test]
fn bounded_exhaustive_exploration_of_compound_frames() {
    let prefix = [
        Action::Change(Change::Append(Cement::Unique)),
        Action::Change(Change::Append(Cement::Unique)),
        Action::Change(Change::Append(Cement::Unique)),
        Action::Change(Change::Append(Cement::Unique)),
        Action::Draw,
        Action::Reconstruct(ReplayScope::Bounded),
    ];
    let vocabulary = [
        Action::Change(Change::Append(Cement::Unique)),
        Action::Change(Change::Append(Cement::Blank)),
        Action::Change(Change::GrowLive),
        Action::Change(Change::ShrinkLive),
        Action::Change(Change::Overlay(0)),
        Action::Change(Change::Overlay(1)),
        Action::Change(Change::Overlay(2)),
        Action::Change(Change::Overlay(9)),
        Action::Draw,
        Action::Reconstruct(ReplayScope::Bounded),
        Action::Reconstruct(ReplayScope::Complete),
    ];
    let mut explored = 0usize;
    for (height, floor) in [(4u16, 0u16), (4, 2), (6, 0), (6, 3)] {
        explored += explore_from(&prefix, height, floor, 4, &vocabulary)
            .unwrap_or_else(|failure| panic!("{failure}"));
    }
    assert_eq!(
        explored, 25_836,
        "the explored sequence count changed; the domain is no longer the one recorded above"
    );
}

/// The minimized sequences this harness found, one per divergence, each driven
/// through the same production entry points as the sweeps above.
///
/// The sweeps record *how* each was found; these record *what* is guarded, so a
/// later change to the exploration domain cannot quietly stop covering one.
mod regressions {
    use super::{Action, Cement, Change, Mutation, Scenario};
    use pluto_tui::render::ReplayScope;

    fn run(height: u16, floor: u16, actions: &[Action]) -> Scenario {
        let mut scenario = Scenario::new(height, floor);
        for action in actions {
            assert!(
                scenario.applicable(*action),
                "{action:?} is not applicable, so this sequence no longer drives what it guards"
            );
            scenario
                .step(*action)
                .unwrap_or_else(|failure| panic!("{failure}"));
        }
        scenario
    }

    /// `ClearVisibleAndScrollback` erases the display as well as the scrollback,
    /// so no shell row survives a reconstruction. The count stood, and the next
    /// repaint scrolled rows it believed held the shell's output — blanks — into
    /// history behind the real thing.
    #[test]
    fn a_reconstruction_leaves_no_shell_rows_for_a_later_repaint_to_bank() {
        run(
            6,
            4,
            &[
                Action::Append(Cement::Unique),
                Action::Reconstruct(ReplayScope::Complete),
                Action::OpenOverlay(9),
                Action::ResizeOverlay(1),
                Action::Append(Cement::Unique),
            ],
        );
    }

    /// The placement floor named where startup happened rather than the rows the
    /// shell still holds, so it kept the live block one row down after the band
    /// had banked them — and the next append scrolled that row, a blank nothing
    /// owned, into history.
    #[test]
    fn a_spent_shell_row_reserves_no_band_row_for_the_next_append_to_bank() {
        run(
            2,
            1,
            &[
                Action::GrowLive,
                Action::ShrinkLive,
                Action::OpenOverlay(9),
                Action::CloseOverlay,
                Action::Append(Cement::Unique),
            ],
        );
    }

    /// The restore banked a transcript row over a surviving shell row rather
    /// than evicting the shell's first, losing it outright, and its clear
    /// sweep started below row zero — leaving the closed overlay's own row there.
    #[test]
    fn closing_an_overlay_over_a_grown_block_evicts_the_shell_rows_before_the_transcript() {
        run(
            4,
            2,
            &[
                Action::Append(Cement::Unique),
                Action::Append(Cement::Unique),
                Action::OpenOverlay(1),
                Action::GrowLive,
                Action::CloseOverlay,
            ],
        );
    }

    /// A frame that fails while appending must still not have rewritten history
    /// or banked a volatile or invented row — the only things a partial write
    /// cannot excuse. Where the rows ended up is not asked: the write that would
    /// have placed them is the one that failed.
    ///
    /// Injecting into an unchanged frame, which is what this did first, never
    /// reached the code that moves rows at all.
    #[test]
    fn a_frame_failing_while_it_appends_corrupts_no_history() {
        run(
            4,
            1,
            &[
                Action::GrowLive,
                Action::GrowLive,
                Action::FailDuring(Mutation::Append, 7),
            ],
        );
    }

    /// A scroll region whose bottom reaches past the pane's last row is refused
    /// outright, so the `NewLine`s scrolled the whole screen instead of the band.
    /// After a shrink the old live top is exactly such a bottom.
    #[test]
    fn a_shrink_bounds_the_band_scroll_by_the_pane_rather_than_the_old_live_top() {
        // The overlay opens before the preview: an ordinary update cannot follow
        // one, because the event loop suppresses updates while the reconstruction
        // the preview belongs to is pending. The shrink has to be to one row, and
        // a transcript row has to be displayed, or the band the region covers is
        // empty and the bound never binds — which is why the first reordering of
        // this sequence passed with `old_band = old_area.y` restored, and this one
        // reports `a scroll region 0..2 does not fit a 1-row pane`.
        run(
            3,
            1,
            &[
                Action::Append(Cement::Unique),
                Action::OpenOverlay(1),
                Action::Preview(4),
                Action::Reshape(1, ReplayScope::Complete),
            ],
        );
    }

    /// A shrink destroys the rows past the new last one. Counting them as still
    /// displayed puts `run_start` above where the shell's rows end, which
    /// inverts the band's one ordering: the eviction bounded by it stopped
    /// short, the block painted over a shell row the count still claimed, and
    /// the close then banked the overlay's own row as if it were that shell row.
    #[test]
    fn a_shrink_stops_counting_the_rows_it_destroyed_as_displayed() {
        run(
            6,
            2,
            &[
                Action::OpenOverlay(1),
                Action::Append(Cement::Unique),
                Action::Reshape(2, ReplayScope::Bounded),
                Action::CloseOverlay,
            ],
        );
    }

    /// A row appended with no band to land in survives to the next checkpoint.
    ///
    /// The watermark advances for it — `plan_scrollback` knows nothing about bands
    /// — so no later ordinary frame carries it as an append, and only a
    /// reconstruction or the overlay close puts it on screen. Before the
    /// coordination change the driver's own promotion masked this: the frame after
    /// a resize notification reconstructed, which placed the row. It does not now,
    /// so the row's only routes back are the two the close and the replay provide,
    /// and this drives both.
    #[test]
    fn a_row_appended_with_no_band_survives_the_close_and_the_replay() {
        // Closed, so the checkpoint the assertion lands on is unobscured and the
        // predicate is strict about every retained row.
        run(
            3,
            0,
            &[
                Action::OpenOverlay(9),
                Action::Append(Cement::Unique),
                Action::CloseOverlay,
            ],
        );
        run(
            3,
            0,
            &[
                Action::OpenOverlay(9),
                Action::Append(Cement::Unique),
                Action::ResizeOverlay(1),
                Action::Reconstruct(ReplayScope::Complete),
                Action::CloseOverlay,
            ],
        );
    }

    /// A close still owes every covered row back when the frame performing it is
    /// one that failed part-way.
    ///
    /// The close rule lived in the ordinary update path only, so a failing frame's
    /// close answered for rows it had just restored: the carried absences came in and
    /// the identity rule then read the restored row as one that returned without
    /// authorization. Found by the generated sweep at 60,000 cases, and only there —
    /// the default count does not reach it.
    #[test]
    fn a_close_on_a_failing_frame_owes_its_covered_rows_back() {
        run(
            1,
            0,
            &[
                Action::Change(Change::Append(Cement::Repeat)),
                Action::OpenOverlay(3),
                Action::Reshape(3, ReplayScope::Complete),
                Action::Change(Change::Overlay(0)),
                Action::FailDuring(Mutation::GrowLive, 18),
            ],
        );
    }

    /// One frame that covers a band row and appends cement at once.
    ///
    /// The coverage and the eviction are created together, so a preflight asking
    /// what was *already* hidden saw nothing and drew it: `t1002` and `t1003` left
    /// the display without reaching scrollback while `t1004` was banked behind
    /// `t1000`, putting native history out of canonical order for good.
    ///
    /// Only reachable once changes are separated from draws. Every other layer
    /// renders one change per frame, so this frame does not exist in them —
    /// which is why the defect survived 21,646 and 133,931 sequences. With the
    /// preflight reading `hidden()` again this reports `native scrollback row 1 is
    /// "t1004==", not the "t1002"`.
    #[test]
    fn a_frame_that_covers_and_appends_at_once_is_reconstructed() {
        let scenario = run(
            4,
            0,
            &[
                Action::Change(Change::Append(Cement::Unique)),
                Action::Change(Change::Append(Cement::Unique)),
                Action::Change(Change::Append(Cement::Unique)),
                Action::Change(Change::Append(Cement::Unique)),
                Action::Draw,
                Action::Reconstruct(ReplayScope::Bounded),
                Action::Change(Change::Append(Cement::Unique)),
                Action::Change(Change::Append(Cement::Unique)),
                Action::Change(Change::Overlay(2)),
                Action::Draw,
            ],
        );
        assert!(
            scenario.reconstructions_requested() > 0,
            "the compound frame was drawn rather than refused, so this guards nothing"
        );
    }

    /// The coordination conflict, now resolved, held still as a regression.
    ///
    /// After a bounded replay no offset describes what native scrollback holds,
    /// so the overlay repaint — the thing that keeps appends from evicting past a
    /// covered row — has no prefix to protect. Banking the new row would put it
    /// past a covered one, and scrollback is append-only, so only a purge takes
    /// it back. The driver refuses the frame instead and this coordinator
    /// replaces history, which is the third of the three options and the only one
    /// that loses nothing.
    ///
    /// The sequence is the one the sweep minimized, not a hand-written guess: two
    /// guesses at the shape of this conflict both passed with the interim
    /// allowance disabled, because they reached the state and not the symptom.
    /// This one reported `native scrollback row 2 is "t1004==", not the
    /// "t1003="` — a row banked past a covered one — and now passes against the
    /// strict predicate with no allowance in it.
    #[test]
    fn an_append_with_no_offset_is_reconstructed_rather_than_banked_out_of_order() {
        let scenario = run(
            1,
            0,
            &[
                Action::FailDuring(Mutation::Append, 20),
                Action::Append(Cement::Unique),
                Action::Append(Cement::Unique),
                Action::Append(Cement::Unique),
                Action::Preview(2),
                Action::Reconstruct(ReplayScope::Bounded),
                Action::OpenOverlay(1),
                Action::Append(Cement::Unique),
                Action::CloseOverlay,
            ],
        );
        // Asserted, not assumed: a sequence that stops reaching the refusal
        // passes because nothing happened, which is what this guards against.
        assert!(
            scenario.reconstructions_requested() > 0,
            "the sequence no longer reaches a refused frame, so it guards nothing"
        );
    }
}

fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        // Changes and draws separately, so a generated sequence can batch several
        // changes into one frame the way the event loop does.
        Just(Action::Change(Change::Append(Cement::Unique))),
        Just(Action::Change(Change::Append(Cement::Blank))),
        Just(Action::Change(Change::Append(Cement::Repeat))),
        Just(Action::Change(Change::GrowLive)),
        Just(Action::Change(Change::ShrinkLive)),
        (0u16..12).prop_map(|height| Action::Change(Change::Overlay(height))),
        Just(Action::Draw),
        Just(Action::Append(Cement::Unique)),
        Just(Action::Append(Cement::Blank)),
        Just(Action::Append(Cement::Repeat)),
        Just(Action::GrowLive),
        Just(Action::ShrinkLive),
        (1u16..12).prop_map(Action::OpenOverlay),
        (1u16..12).prop_map(Action::ResizeOverlay),
        Just(Action::RepaintOverlay),
        Just(Action::CloseOverlay),
        Just(Action::NotifyResize),
        (1u16..12).prop_map(Action::Preview),
        (1u16..12).prop_map(|height| Action::Reshape(height, ReplayScope::Complete)),
        (1u16..12).prop_map(|height| Action::Reshape(height, ReplayScope::Bounded)),
        Just(Action::Reconstruct(ReplayScope::Complete)),
        Just(Action::Reconstruct(ReplayScope::Bounded)),
        (1usize..40).prop_map(|at| Action::FailDuring(Mutation::Append, at)),
        (1usize..40).prop_map(|at| Action::FailDuring(Mutation::GrowLive, at)),
        (1usize..40).prop_map(|at| Action::FailDuring(Mutation::OpenOverlay, at)),
    ]
}

proptest! {
    // An integration test has no crate root for proptest to find, so the
    // regression file is named outright rather than left to `SourceParallel`,
    // which otherwise drops it beside the test file.
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(
            proptest::test_runner::FileFailurePersistence::Direct(
                "proptest-regressions/transcript_preservation.txt",
            ),
        )),
        ..ProptestConfig::default()
    })]

    /// Longer sequences over panes the exhaustive layer does not reach.
    ///
    /// This cannot claim exhaustiveness; it exists to reach the state
    /// combinations a bounded domain leaves out, and to shrink whatever it finds
    /// into a sequence short enough to preserve as a named regression.
    #[test]
    fn generated_sequences_preserve_the_transcript(
        height in 1u16..12,
        floor in 0u16..11,
        actions in proptest::collection::vec(action_strategy(), 1..24),
    ) {
        let mut scenario = Scenario::new(height, floor.min(height - 1));
        for action in actions {
            if !scenario.applicable(action) {
                continue;
            }
            if let Err(failure) = scenario.step(action) {
                prop_assert!(false, "{failure}");
            }
        }
    }
}
