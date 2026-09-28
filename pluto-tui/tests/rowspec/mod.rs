//! An executable specification for transcript preservation and row accounting.
//!
//! # Row categories
//!
//! Every terminal row this specification reasons about is exactly one of:
//!
//! | Category | Meaning | Obligation |
//! | --- | --- | --- |
//! | Shell output | rows the shell wrote before Pluto drew anything | preserved by ordinary rendering, in history or on screen |
//! | Retained transcript | canonical cement the terminal is expected to hold | present exactly once, in order |
//! | Covered transcript | retained rows an overlay currently hides | may be absent while covered; present again when it closes |
//! | Volatile UI | composer, status, overlay rows | on screen, never in history |
//! | Padding | rows the renderer blanked because nothing occupies them | no obligation, and never banked |
//! | Omitted transcript | canonical rows a bounded replay deliberately left out | absent, and never duplicated |
//!
//! A blank retained row is in the second category, not the fifth: it is
//! transcript that happens to render as no characters.
//!
//! # Row identity
//!
//! Every row a scenario creates gets a [`Row::id`] that no other row shares,
//! and a text token whose prefix names its category (`sNN` shell, `tNN`
//! transcript, `LN` composer, `ON` overlay). Identity is internal. Observation
//! compares *text* sequences, so two rows that deliberately share a token are
//! indistinguishable once drawn — which is why scenarios generate repeated
//! tokens: multiplicity has to survive even where identity cannot be recovered.
//!
//! Two consequences are stated rather than worked around:
//!
//! - A blank row at the edge of the band could be a blank retained row or the
//!   padding above it. That one position is genuinely ambiguous, so every
//!   reading of the band is tried and the observation is accepted if any of them
//!   satisfies the contracts — which leaves the positions *inside* the band, and
//!   every position in history, exactly checked.
//! - Losing one of two rows that share a token while duplicating the other is
//!   unobservable. No oracle over rendered text can see it.
//!
//! # Input contract
//!
//! - One [`RenderLine`] per terminal row. The frame compiler has already
//!   wrapped to the content width; this specification keeps every token
//!   narrower than the pane so the terminal never wraps, and row identity is
//!   therefore stable under observation. Wrapping changes which rows exist and
//!   belongs to the compiler in `pluto-cli` — out of scope here, and stated so
//!   rather than silently assumed.
//! - Cement rows carry a stable `cement_id` for the emission watermark. An
//!   ordinary frame carries the whole canonical transcript; only a
//!   reconstruction frame may carry a bounded subset.
//! - Each reconstruction opens a new *placement generation*. Placement and
//!   shell-survival facts from an earlier generation are void.
//!
//! # Contracts
//!
//! Each is checked by the named predicate. The two that carry most of the weight
//! compare *sequences*, not counts: history is an exact prefix, and the band is a
//! located window of the retained rows. Counting was tried first and accepted
//! four plainly wrong observations — a notice that only reached scrollback, rows
//! erased where everything fit, and a blank row moved out of its place in either
//! history or the band. `mod oracle` holds one accepted observation and one
//! rejected corruption for each.
//!
//! 1. **Ordinary rendering preserves history as an exact prefix** — `P1`
//!    (append-only across the transition) and `history_prefix` (the rows).
//! 2. **Only an authorized reconstruction may replace history** — `P1`.
//! 3. **At unobscured checkpoints the retained transcript appears exactly once,
//!    in order, across history and screen** — `history_prefix` and
//!    `screen_layout` fix where every row is; `placed_rows` requires nothing to
//!    be missing.
//! 4. **Coverage hides rows without banking them** — `placed_rows`, in two halves.
//!    The rows that are nowhere are two named runs, `[banked, band.start)` ahead of
//!    the band and `[band.end, len)` behind it. By *identity*, a row that was
//!    missing stays missing unless the frame carries cement, whose repaint replaces
//!    the band. By *occupancy*, no more may be missing than the owed rows and the
//!    band's room make unavoidable, or than were missing already. At an unobscured
//!    checkpoint both are zero, so nothing may be missing at all.
//! 5. **Closing coverage restores the outstanding rows without duplicating the
//!    banked ones** — the same, at the checkpoint after the close. Duplication
//!    is caught by the band never being read as starting before history ends.
//! 6. **Fresh cement appears under a short overlay when space exists** —
//!    `placed_rows`, as membership: the appended row's index must lie inside the
//!    band. Searching history and screen together for its text accepted a notice
//!    that only reached scrollback, which is not a notice appearing.
//! 7. **Ordinary rendering preserves shell output** — `history_prefix` for the
//!    rows the band evicted, `screen_layout` for the rows still above the band.
//! 8. **Volatile UI and padding do not leak into history** — `history_prefix`.
//!    Both follow from history being an exact sequence.
//! 9. **Reconstruction establishes a new generation and voids prior placement
//!    and shell-survival facts** — modelled by [`Reference::reconstruct`], and
//!    observed by the shell's rows being gone and the retained sequence being
//!    the new one.
//! 10. **A bounded replay defines its retained sequence explicitly; an offset
//!     into it is not an offset into the canonical transcript** — a dropped row
//!     cannot appear in an exact history prefix or in a window of the retained
//!     rows, so both predicates refuse it.
//! 11. **Output failures propagate and record no completion** —
//!     [`Action::FailDuring`] fails a frame that moves rows, requires the error
//!     to reach the caller, checks what a partial write still may not have done
//!     (`partial_frame`), and halts: an output failure ends the driver's
//!     rendering lifecycle, which `FrameDriver`'s own documentation now states.
//!
//! Physical checks (`P1`, `W1`, `C1`, and the placement half of `screen_layout`)
//! are kept apart from logical preservation checks: a correct final screen does
//! not prove history was never rewritten, and an append-only history does not
//! prove the right rows are in it.
//!
//! # Conflicts with current behavior
//!
//! Reconciling the contracts above against the driver found two places where a
//! contract as written did not describe the code. Neither was weakened; the
//! first was fixed in the driver and the second is a stated scope decision.
//!
//! - **Contract 2.** Two purges used to be decided by the driver rather than
//!   authorized by the caller: an ordinary update was promoted to a
//!   reconstruction whenever `on_resize` had armed `pending_resize`, and the
//!   overlay-close path purged when `canonical_offset()` was `None`. Both are
//!   gone. The driver holds no schedule and no row cap; a frame it cannot place
//!   returns `FrameOutcome::ReconstructionRequired` before any output, and the
//!   coordinator replaces history under its own policy. [`Authorization`] has one
//!   arm as a result, and `P1` checks the contract in its literal form: a purge
//!   with no caller-issued reconstruction behind it fails.
//! - **Contract 7.** `ClearVisibleAndScrollback` destroys the shell's output,
//!   and `InlineViewport::layout_after_purge` deliberately drops the shell
//!   floor with it. Contract 7 therefore governs ordinary rendering only: a
//!   reconstruction ends the shell rows' lifetime. That is an explicit scope
//!   decision, and it is the direction the reported defect gets wrong — the
//!   driver went on believing shell rows had survived a purge.
//!
//! # What the harness drives
//!
//! The production entry points, at the production `Backend` boundary:
//! `render_with_intent` for updates and previews, `render_reflow_with_emission`
//! for a caller-owned reconstruction. There is no second routing path.
//!
//! [`Scenario`] plays the coordinator as well as the caller, because after the
//! change above they are the same role: it owns the replay policy ([`POLICY`]),
//! it honours a refused frame by reconstructing under that policy, and it counts
//! the refusals so a regression can assert its sequence still reaches one. What
//! it cannot cover is the scheduling around a refusal — the debounce, the
//! blocked-and-re-armed request, the deferral that must not be lost — which lives
//! in `ActiveRenderer` and is tested at that boundary in
//! `pluto-cli/tests/render_coordination.rs`.

use std::collections::HashSet;
use std::io::{Error, ErrorKind};

use pluto_tui::backend::{Backend, TerminalCommand};
use pluto_tui::driver::{FrameDriver, overlay_fills_viewport};
use pluto_tui::frame::complete_emission_state;
use pluto_tui::geometry::{Position, Size};
use pluto_tui::render::{
    CursorTarget, FrameOutcome, ReflowOutcome, Region, RenderFrame, RenderIntent, RenderLine,
    ReplayScope,
};
use pluto_tui::term::{TermOp, VirtualTerminal};

/// One row of content, with an identity no other row shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: u32,
    pub text: String,
}

/// What an appended transcript row looks like.
///
/// `Blank` and `Repeat` exist because the two hardest cases for an oracle over
/// rendered text are a row with no characters and a row whose characters
/// another row already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cement {
    Unique,
    Blank,
    Repeat,
}

/// What a failing frame changes, so the failure lands in a path that moves rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutation {
    Append,
    GrowLive,
    OpenOverlay,
}

/// A model change that is not itself drawn.
///
/// Production separates the two: the reducer updates state on every event, and
/// the event loop decides when to draw — once per pass, after however many events
/// arrived. One frame therefore carries every change since the last one, and a
/// harness that draws after each change never builds a frame that both grows an
/// overlay over band rows *and* appends cement. That is the shape that bypassed
/// the refusal check: the coverage and the eviction were created together, so a
/// preflight asking what was already hidden saw nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Append(Cement),
    GrowLive,
    ShrinkLive,
    /// Set the overlay to this many rows; `0` closes it.
    Overlay(u16),
}

/// A transition. One action drives one or two production render calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Change the model and draw nothing. No terminal I/O: the next rendered
    /// frame carries this change along with every other one since the last draw.
    Change(Change),
    /// Draw the changes accumulated since the last frame, in one frame.
    Draw,
    Append(Cement),
    GrowLive,
    ShrinkLive,
    OpenOverlay(u16),
    ResizeOverlay(u16),
    RepaintOverlay,
    CloseOverlay,
    /// A resize notification reaching the coordinator's schedule.
    ///
    /// No terminal I/O: it arms a reconstruction the coordinator will issue, and
    /// the driver is not told. `ActiveRenderer::observe_resize` is exactly this.
    NotifyResize,
    /// Grow the pane and render the live-only preview.
    ///
    /// Growth only. `VirtualTerminal::resize` clips rather than reflows, so a
    /// shrink destroys the rows below the new height before the driver is
    /// involved — asserting preservation across one would certify the emulator,
    /// not the driver. A shrink reaches the driver through [`Self::Reshape`],
    /// which is also the only way production reaches one: the event loop
    /// suppresses ordinary updates while a resize is pending, and the settled
    /// reflow replays the transcript.
    Preview(u16),
    /// Resize the pane, in either direction, and run the settled reconstruction.
    Reshape(u16, ReplayScope),
    /// A caller-owned reconstruction with its replay policy.
    Reconstruct(ReplayScope),
    /// Fail a frame that moves rows, at the given command index.
    ///
    /// The mutation matters: a frame that changes nothing never reaches the code
    /// that moves rows between the screen and scrollback, so injecting into one
    /// leaves the interesting paths untouched.
    FailDuring(Mutation, usize),
}

impl Action {
    /// Whether this action drives an ordinary `RenderIntent::Update`.
    ///
    /// Matched exhaustively: a new action that renders an update and is not named
    /// here would be explored in a state production suppresses.
    fn is_ordinary_update(self) -> bool {
        match self {
            Action::Append(_)
            | Action::GrowLive
            | Action::ShrinkLive
            | Action::OpenOverlay(_)
            | Action::ResizeOverlay(_)
            | Action::RepaintOverlay
            | Action::CloseOverlay
            | Action::Draw
            | Action::FailDuring(..) => true,
            // A change is not a draw. Production keeps updating state while a
            // reconstruction is pending — it just does not paint — so suppressing
            // changes as well would model a narrower application than the one that
            // ships.
            Action::Change(_)
            | Action::NotifyResize
            | Action::Preview(_)
            | Action::Reshape(..)
            | Action::Reconstruct(_) => false,
        }
    }
}

/// What one transition permits and owes, over and above the standing contracts.
#[derive(Debug, Clone, Default)]
struct Transition {
    authorized: Authorization,
    /// The retained *index* of a row appended while an overlay left a band above
    /// it. Contract 6: it has to be placed as it arrives, not frozen until the
    /// close. The obligation belongs to this transition — a row appended while
    /// the overlay filled the viewport had nowhere to go, and a later filter does
    /// not redraw the band
    /// (`an_overlay_shrinking_back_does_not_reclaim_rows_it_never_redrew`).
    ///
    /// The row's *identity*, not its text and not its index. Text dropped the
    /// obligation for a blank row — exactly the row whose position is hardest to
    /// observe — and named two rows at once when a token repeats. An index moves
    /// under the transition itself: a refused frame is reconstructed inside the
    /// same transition, which replaces the retained sequence, and the index then
    /// refers to a different row than the one appended.
    owed_notice: Option<u32>,
    /// This transition performs no terminal I/O at all, so the only thing to
    /// check is that the terminal did not move. A resize notification is the one:
    /// `ActiveRenderer::observe_resize` records it on the coordinator's schedule
    /// and sends nothing.
    silent: bool,
    /// This frame did not finish. Only what a partial write cannot excuse is
    /// checked: the error reached the caller, history was not rewritten, and
    /// nothing undeclared or volatile reached it. Where the rows ended up is not
    /// asked, because the frame that would have placed them stopped part-way.
    partial: bool,
    /// Retained *indices* already absent when this transition ran, as the last
    /// accepted observation established them.
    ///
    /// Identities, not a count. Nothing redraws the transcript into the band while
    /// an overlay is up, so a row that was absent stays absent and a row that was
    /// visible stays visible — and a count cannot say that. Reduced to
    /// `absent_before.len()`, the rule accepted a grow-only preview that swapped a
    /// visible row for a covered one: the number missing held, the rows changed, and
    /// nothing had authorized hiding the one that vanished.
    ///
    /// A transition that draws nothing (a resize notification, a change, a frame
    /// that failed part-way) leaves the carried set alone rather than emptying it.
    /// A repair — a close, a replay — clears it, because it owes every row back.
    absent_before: Vec<usize>,
    /// This frame carried fresh cement, so the overlay repaint replaced the band from
    /// the canonical frame and a covered row may have come back with it.
    ///
    /// A preview does not replay canonical cement, though moving the live block may
    /// bank existing rows. An unchanged repaint has no fresh cement to place, so
    /// neither can reveal a carried row on screen.
    ///
    /// A close also replaces the band, and needs no flag for it: it carries no
    /// absences in at all, which leaves the identity rule nothing to check.
    redraws_band: bool,
    /// This transition does not replay canonical cement, so its final band position
    /// is not its to answer for.
    ///
    /// `RenderIntent::ResizePreview` is the one: "deliberately read-only and
    /// live-only". Moving that block can scroll existing rows into history or
    /// expose rows to overlay coverage; history and loss remain checked. The band
    /// may float until the scheduled reconstruction settles its placement.
    band_unsettled: bool,
}

/// Why a purge in the observed operations is allowed.
///
/// One arm, because there is one reconstruction owner. A purge with no
/// `Caller` authorization is a driver that replaced history on its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Authorization {
    /// The caller issued `render_reflow_with_emission` — either because it
    /// decided to, or because the driver returned
    /// `FrameOutcome::ReconstructionRequired` and it chose to honour it.
    Caller,
    /// Nothing about this transition permits a purge.
    #[default]
    None,
}

impl From<Authorization> for Transition {
    fn from(authorized: Authorization) -> Self {
        Self {
            authorized,
            owed_notice: None,
            silent: false,
            partial: false,
            absent_before: Vec::new(),
            redraws_band: false,
            band_unsettled: false,
        }
    }
}

/// The reference model: ordered row identities and the obligations they carry.
///
/// It reads no production bookkeeping — not `TranscriptPlacement`, not
/// `ShellRows`, not the emission watermark, not a calculated placement
/// boundary, and not what the backend emitted. Expectations come from the
/// actions applied and the policy agreed above.
#[derive(Debug, Clone)]
pub struct Reference {
    size: Size,
    /// The tallest pane seen, which bounds how many rows coverage can hide.
    tallest: u16,
    shell: Vec<Row>,
    shell_alive: bool,
    /// Every row ever cemented, in order. Ordinary frames carry all of it.
    canonical: Vec<Row>,
    /// What the terminal is expected to hold, in order.
    retained: Vec<Row>,
    /// How many canonical rows some frame has carried. Rows past this were
    /// appended by a change no frame has drawn yet, so nothing owes them a place.
    drawn: usize,
    live: usize,
    overlay: usize,
    generation: u32,
    next_id: u32,
    /// The coordinator has a reconstruction to issue and has not issued it yet.
    ///
    /// The coordinator's schedule, not the driver's: nothing in the driver is
    /// armed, and no frame is promoted on its account. It is here so an
    /// exploration can interleave other actions between the notification and the
    /// reconstruction it asks for.
    reconstruction_pending: bool,
    /// A reconstruction found the viewport covered and replayed nothing, so the
    /// coordinator disarmed its timer and holds the request
    /// (`TranscriptReflowState::mark_blocked`). Ordinary updates resume; the first
    /// frame that uncovers the transcript re-arms the reconstruction.
    reconstruction_blocked: bool,
}

/// Width of the panes this specification uses. Every token is narrower, so the
/// terminal never wraps and row identity is stable.
pub const WIDTH: u16 = 14;

/// This coordinator's replay policy — the one it applies to every reconstruction
/// it issues, whether it scheduled the reconstruction or a refused frame asked
/// for one.
///
/// One policy, deliberately. A coordinator that replayed completely only when the
/// driver asked would restore a canonical offset on demand and hide the cost of
/// its own bound; a coordinator that keeps its bound pays a bounded replay per
/// refused frame instead, which is the cost the bound exists to cap.
/// `Scenario::reconstruct` reports `Complete` when the bound did not bite, the
/// way `render_history_tail` does.
const POLICY: ReplayScope = ReplayScope::Bounded;

fn pad(id: u32) -> String {
    "=".repeat((id % 3) as usize)
}

impl Reference {
    /// A pane `height` tall whose shell left `floor` rows of its own output on
    /// screen, with the cursor on the row below them.
    pub fn new(height: u16, floor: u16) -> Self {
        let height = height.max(1);
        let floor = floor.min(height - 1);
        Self {
            size: Size::new(WIDTH, height),
            tallest: height,
            shell: (0..u32::from(floor))
                .map(|index| Row {
                    id: index,
                    text: format!("s{index}{}", pad(index)),
                })
                .collect(),
            shell_alive: true,
            canonical: Vec::new(),
            retained: Vec::new(),
            drawn: 0,
            live: 1,
            overlay: 0,
            generation: 0,
            next_id: 1_000,
            reconstruction_pending: false,
            reconstruction_blocked: false,
        }
    }

    fn append(&mut self, kind: Cement) {
        let id = self.next_id;
        self.next_id += 1;
        let text = match kind {
            Cement::Unique => format!("t{id}{}", pad(id)),
            Cement::Blank => String::new(),
            Cement::Repeat => self
                .canonical
                .iter()
                .rev()
                .find(|row| !row.text.is_empty())
                .map(|row| row.text.clone())
                .unwrap_or_else(|| format!("t{id}")),
        };
        self.canonical.push(Row { id, text });
        // Not `retained`. A row no frame has carried is not expected on the
        // terminal yet, and `retained` is what the terminal is expected to hold —
        // so a preview between the change and its draw would otherwise be blamed
        // for losing a row that was never anywhere. `drawn` is what moves it.
    }

    /// A frame carried every canonical row appended since the last one.
    fn drawn(&mut self) {
        let fresh = self.canonical[self.drawn..].to_vec();
        self.retained.extend(fresh);
        self.drawn = self.canonical.len();
    }

    /// A reconstruction: history is replaced by `scope`'s replay, the shell's
    /// rows go with it, and a new placement generation begins.
    fn reconstruct(&mut self, scope: ReplayScope) {
        match scope {
            ReplayScope::Complete => self.retained = self.canonical.clone(),
            ReplayScope::Bounded => self.retained = self.bounded_replay(),
        }
        self.drawn = self.canonical.len();
        self.shell_alive = false;
        self.generation += 1;
        self.reconstruction_pending = false;
        self.reconstruction_blocked = false;
    }

    /// The caller's bounded policy: keep the first row as the session header and
    /// the newest rows up to the cap, dropping the middle.
    ///
    /// Held here because it is the *caller's* choice of retained sequence, which
    /// contract 10 requires be stated explicitly rather than derived from a row
    /// count that a complete replay would produce too.
    fn bounded_replay(&self) -> Vec<Row> {
        const CAP: usize = 3;
        if self.canonical.len() <= CAP {
            return self.canonical.clone();
        }
        let mut rows = vec![self.canonical[0].clone()];
        rows.extend_from_slice(&self.canonical[self.canonical.len() - (CAP - 1)..]);
        rows
    }

    fn live_texts(&self) -> Vec<String> {
        (1..=self.live).map(|index| format!("L{index}")).collect()
    }

    fn overlay_texts(&self) -> Vec<String> {
        (1..=self.overlay)
            .map(|index| format!("O{index}"))
            .collect()
    }

    /// The shell's rows that have not been destroyed by a reconstruction, in
    /// order. Some may be in history and some still on screen; this is the
    /// sequence, not the split.
    fn surviving_shell(&self) -> Vec<&str> {
        self.shell.iter().map(|row| row.text.as_str()).collect()
    }

    /// The retained rows in a range, for naming them in a failure.
    fn texts(&self, range: std::ops::Range<usize>) -> Vec<&str> {
        self.retained[range]
            .iter()
            .map(|row| row.text.as_str())
            .collect()
    }

    /// The volatile rows that fit on screen. A block taller than the pane is
    /// clipped from the top and shows its tail.
    fn visible_volatile(&self) -> Vec<String> {
        let rows = self.volatile_texts();
        let visible = rows.len().min(self.size.height.max(1) as usize);
        rows[rows.len() - visible..].to_vec()
    }

    /// Rows the band has for the transcript: the pane, less the visible volatile
    /// block, less the shell's rows still on screen.
    ///
    /// What bounds coverage. A row is covered only when the band has no room for it,
    /// so this — occupancy — is the quantity, not how much the band changed by. An
    /// allowance read from the change called an overlay opening into padding
    /// coverage, and bought a deletion with it.
    fn band_room(&self, banked_shell: usize) -> usize {
        let shell_on_screen = if self.shell_alive {
            self.shell.len().saturating_sub(banked_shell)
        } else {
            0
        };
        (self.size.height.max(1) as usize)
            .saturating_sub(self.visible_volatile().len())
            .saturating_sub(shell_on_screen)
    }

    /// Whether `change` alters this model. An inapplicable change is pruned from
    /// exploration rather than applied as a no-op.
    fn changes(&self, change: Change) -> bool {
        match change {
            Change::Append(_) => true,
            Change::GrowLive => self.live < self.size.height as usize + 1,
            Change::ShrinkLive => self.live > 1,
            Change::Overlay(height) => self.overlay != height as usize,
        }
    }

    /// Volatile rows in frame order: the overlay sits above the composer.
    fn volatile_texts(&self) -> Vec<String> {
        let mut rows = self.overlay_texts();
        rows.extend(self.live_texts());
        rows
    }

    fn volatile_lines(&self) -> Vec<RenderLine> {
        self.overlay_texts()
            .into_iter()
            .map(|text| RenderLine::new(Region::Palette, text))
            .chain(
                self.live_texts()
                    .into_iter()
                    .map(|text| RenderLine::new(Region::InputChrome, text)),
            )
            .collect()
    }

    fn compose(&self, cement: &[Row]) -> RenderFrame {
        RenderFrame {
            lines: cement
                .iter()
                .map(|row| RenderLine {
                    cement_id: Some(u64::from(row.id)),
                    ..RenderLine::new(Region::Cement, row.text.clone())
                })
                .chain(self.volatile_lines())
                .collect(),
            cursor: Some(CursorTarget {
                rows_up: 0,
                column: 0,
            }),
            viewport: self.size,
        }
    }

    /// The frame an ordinary render sees: the whole canonical transcript.
    fn frame(&self) -> RenderFrame {
        self.compose(&self.canonical)
    }

    /// The frame a caller-owned reconstruction replays.
    fn replay_frame(&self, scope: ReplayScope) -> RenderFrame {
        match scope {
            ReplayScope::Complete => self.compose(&self.canonical),
            ReplayScope::Bounded => self.compose(&self.bounded_replay()),
        }
    }

    /// Rows above the volatile block, if the volatile block leaves any.
    fn band(&self) -> u16 {
        self.size
            .height
            .max(1)
            .saturating_sub(u16::try_from(self.overlay + self.live).unwrap_or(u16::MAX))
    }

    fn covered(&self) -> bool {
        self.overlay > 0
    }
}

/// What the terminal holds, and what it was told to do to get there.
pub struct Observation {
    pub history: Vec<String>,
    pub screen: Vec<String>,
    pub cursor: (u16, u16),
    ops: Vec<TermOp>,
}

impl Observation {
    fn purged(&self) -> bool {
        self.ops
            .iter()
            .any(|op| matches!(op, TermOp::ClearVisibleAndScrollback))
    }
}

/// The production `VirtualTerminal` at the `Backend` boundary, with one
/// addition: a command index at which it reports an I/O failure, so the
/// output-failure contract is exercised through the real driver rather than
/// through a second code path.
pub struct Recorder {
    inner: VirtualTerminal,
    fail_at: Option<usize>,
    commands: usize,
    fired: bool,
}

impl Recorder {
    fn new(size: Size) -> Self {
        let mut inner = VirtualTerminal::new(size.width, size.height);
        inner.start_recording();
        Self {
            inner,
            fail_at: None,
            commands: 0,
            fired: false,
        }
    }

    fn arm(&mut self, at: usize) {
        self.fail_at = Some(at);
        self.commands = 0;
        self.fired = false;
    }

    /// Whether the armed failure was actually reached. Without this, a frame that
    /// finished before the armed operation and a frame that hit it and swallowed
    /// the error are the same observation.
    fn disarm(&mut self) -> bool {
        self.fail_at = None;
        self.fired
    }

    fn step(&mut self) -> Result<(), Error> {
        self.commands += 1;
        if self.fail_at == Some(self.commands) {
            self.fired = true;
            return Err(Error::new(ErrorKind::BrokenPipe, "injected output failure"));
        }
        Ok(())
    }
}

impl Backend for Recorder {
    type Error = Error;

    fn command(&mut self, command: TerminalCommand) -> Result<(), Error> {
        self.step()?;
        self.inner.command(command)
    }

    fn write(&mut self, line: &RenderLine) -> Result<(), Error> {
        self.step()?;
        self.inner.write(line)
    }

    fn flush(&mut self) -> Result<(), Error> {
        self.inner.flush()
    }
}

/// One exploration: the reference model, the production driver, and the history
/// the terminal held at the previous transition.
pub struct Scenario {
    model: Reference,
    driver: FrameDriver<Recorder>,
    previous: RenderFrame,
    history: Vec<String>,
    screen: Vec<String>,
    trace: Vec<Action>,
    /// A frame failed part-way, which ends this driver's rendering lifecycle.
    halted: bool,
    /// Retained indices the previous transition left nowhere, so the next one can
    /// be held to losing none of its own.
    absent: Vec<usize>,
    /// Model changes have been applied that no frame has drawn yet.
    undrawn: bool,
    /// Row identities appended since the last frame. The frame that draws them
    /// owes the newest one a place in the band, if the band exists then.
    appended: Vec<u32>,
    /// How many frames the driver refused, asking this coordinator to replace
    /// history first.
    ///
    /// Observable so a regression can assert that its sequence still reaches the
    /// refusal. A sequence that stops reaching it passes for the wrong reason.
    requested: usize,
}

impl Scenario {
    /// A pane `height` tall with `floor` rows of the shell's own output on
    /// screen and the shell's cursor on the row below them.
    pub fn new(height: u16, floor: u16) -> Self {
        let model = Reference::new(height, floor);
        let mut backend = Recorder::new(model.size);
        for row in &model.shell {
            backend
                .command(TerminalCommand::MoveTo {
                    column: 0,
                    row: u16::try_from(row.id).unwrap_or(u16::MAX),
                })
                .expect("shell setup");
            backend
                .write(&RenderLine::new(Region::Cement, row.text.clone()))
                .expect("shell setup");
        }
        let cursor = Position::new(0, u16::try_from(model.shell.len()).unwrap_or(u16::MAX));
        backend
            .command(TerminalCommand::MoveTo {
                column: cursor.col,
                row: cursor.row,
            })
            .expect("shell setup");
        backend.inner.drain_last();
        let mut scenario = Self {
            driver: FrameDriver::with_viewport(backend, model.size, cursor),
            model,
            previous: RenderFrame::default(),
            history: Vec::new(),
            screen: Vec::new(),
            trace: Vec::new(),
            halted: false,
            absent: Vec::new(),
            undrawn: false,
            appended: Vec::new(),
            requested: 0,
        };
        // The shell's own output is already on screen before the first render,
        // so the "nothing moved" check for a silent transition has a baseline.
        let start = scenario.observe();
        scenario.history = start.history;
        scenario.screen = start.screen;
        scenario
    }

    /// Whether this action changes anything from the current state, and whether
    /// production can issue it here. Inapplicable actions are pruned from
    /// exploration rather than executed as no-ops.
    pub fn applicable(&self, action: Action) -> bool {
        if self.halted {
            // A frame that did not finish ends the lifecycle: `pluto-cli`
            // propagates the error, restores the terminal and exits, and a
            // partial write cannot be taken back for anyone who did otherwise.
            return false;
        }
        // Input contract: the event loop *draws* no ordinary update while the
        // coordinator has a reconstruction pending
        // (`LoopTimer::None if needs_draw && !host.renderer.resize_pending()`).
        // A preview and the settled reconstruction are the only frames that run in
        // that window, so an update between them is a state production cannot
        // create — and one the frames after it are not obliged to repair, because
        // the pending reconstruction is what repairs a preview's floating band.
        //
        // Not a convenience. Exploring it produced three would-be exceptions in a
        // row, each widening a predicate to accept a screen no production sequence
        // reaches; the contract is the honest statement of why.
        //
        // Draws only. `Action::Change` stays applicable here, because the reducer
        // keeps updating state in that window and the preview renders the result.
        if self.model.reconstruction_pending && action.is_ordinary_update() {
            return false;
        }
        match action {
            Action::Change(change) => self.model.changes(change),
            // Nothing to draw is not a transition, and an undrawn change is what
            // makes one: this is the action that turns several of them into one
            // frame.
            Action::Draw => self.undrawn,
            Action::GrowLive => self.model.live < self.model.size.height as usize + 1,
            Action::ShrinkLive => self.model.live > 1,
            Action::OpenOverlay(height) => self.model.overlay == 0 && height > 0,
            Action::ResizeOverlay(height) => {
                self.model.overlay > 0 && height > 0 && self.model.overlay != height as usize
            }
            Action::RepaintOverlay | Action::CloseOverlay => self.model.overlay > 0,
            Action::NotifyResize => !self.model.reconstruction_pending,
            Action::Preview(height) => height > self.model.size.height,
            Action::Reshape(height, _) => height > 0 && height != self.model.size.height,
            Action::Reconstruct(_) => true,
            Action::Append(_) | Action::FailDuring(..) => true,
        }
    }

    /// Apply one action through the production driver, then check every
    /// contract against the reference model.
    pub fn step(&mut self, action: Action) -> Result<(), String> {
        self.trace.push(action);
        let transition = self.drive(action)?;
        let observation = self.observe();
        let report = check(
            &self.model,
            &observation,
            &transition,
            &self.history,
            &self.screen,
        );
        if let Ok(Some(absent)) = &report {
            self.absent = absent.clone();
        }
        self.history = observation.history;
        self.screen = observation.screen.clone();
        report.map(|_| ()).map_err(|failure| {
            format!(
                "after {:?} (step {} of {:?}, pane {}x{}, floor {}): {failure}\n \
                 history={:?}\n screen={:?}",
                action,
                self.trace.len(),
                self.trace,
                self.model.size.width,
                self.model.size.height,
                self.model.shell.len(),
                self.history,
                observation.screen,
            )
        })
    }

    /// Run the render calls this action implies and advance the model to match.
    fn drive(&mut self, action: Action) -> Result<Transition, String> {
        match action {
            Action::Change(change) => {
                self.change(change);
                Ok(Transition {
                    silent: true,
                    ..Transition::default()
                })
            }
            Action::Draw => self.update(),
            Action::Append(kind) => {
                self.change(Change::Append(kind));
                self.update()
            }
            Action::GrowLive => {
                self.change(Change::GrowLive);
                self.update()
            }
            Action::ShrinkLive => {
                self.change(Change::ShrinkLive);
                self.update()
            }
            Action::OpenOverlay(height) | Action::ResizeOverlay(height) => {
                self.change(Change::Overlay(height));
                self.update()
            }
            Action::RepaintOverlay => self.update(),
            Action::CloseOverlay => {
                self.change(Change::Overlay(0));
                self.update()
            }
            Action::NotifyResize => {
                self.model.reconstruction_pending = true;
                Ok(Transition {
                    silent: true,
                    ..Transition::default()
                })
            }
            Action::Preview(height) => {
                let size = Size::new(WIDTH, height.max(1));
                self.model.size = size;
                self.model.tallest = self.model.tallest.max(size.height);
                self.driver
                    .backend_mut()
                    .inner
                    .resize(size.width, size.height);
                // The same `observe_resize` that asks for a preview arms the
                // coordinator's reconstruction, so a preview always has one behind
                // it. Previewing without one leaves the band describing the old
                // live top, which is a state production cannot reach and which no
                // later frame is obliged to repair.
                self.model.reconstruction_pending = true;
                let frame = self.model.frame();
                self.driver
                    .render_with_intent(&frame, &self.previous, RenderIntent::ResizePreview)
                    .map_err(|error| format!("preview render failed: {error}"))?
                    .expect_drawn();
                self.previous = frame;
                // A preview leaves reconstruction pending. Its live-only draw may
                // bank displaced rows or cover rows with an overlay; the unsettled
                // band location does not relax history or loss checks.
                Ok(Transition {
                    band_unsettled: true,
                    absent_before: self.absent.clone(),
                    ..Transition::default()
                })
            }
            Action::Reshape(height, scope) => {
                let size = Size::new(WIDTH, height.max(1));
                let shrank = size.height < self.model.size.height;
                self.model.size = size;
                self.model.tallest = self.model.tallest.max(size.height);
                self.driver
                    .backend_mut()
                    .inner
                    .resize(size.width, size.height);
                self.model.reconstruction_pending = true;
                let carried = self.absent.clone();
                let transition = self.reconstruct(scope, carried)?;
                if transition.authorized != Authorization::Caller && shrank {
                    // The shell's rows below the new last row are gone, and nothing
                    // redraws them, so the model stops owing them rather than
                    // carrying an exception for them. The ones already in history
                    // survive; of those still on screen, the new height decides how
                    // many. `ShellRows::resized` is the driver doing the same thing.
                    let banked_shell = self
                        .history
                        .iter()
                        .filter(|row| self.model.shell.iter().any(|s| &s.text == *row))
                        .count();
                    let on_screen = self.model.shell.len().saturating_sub(banked_shell);
                    let survivors = banked_shell + on_screen.min(size.height as usize);
                    self.model.shell.truncate(survivors);
                }
                Ok(transition)
            }
            Action::Reconstruct(scope) => {
                let carried = self.absent.clone();
                self.reconstruct(scope, carried)
            }
            Action::FailDuring(mutation, at) => {
                // A *mutating* frame, not a repaint of the one already on screen.
                // Injecting into an unchanged frame cannot reach the code that
                // moves rows, so it never exercised what a partial write does to
                // them: one appended row is enough to reach the banking path.
                self.change(match mutation {
                    Mutation::Append => Change::Append(Cement::Unique),
                    Mutation::GrowLive => Change::GrowLive,
                    Mutation::OpenOverlay => Change::Overlay(
                        u16::try_from(self.model.overlay.max(1)).unwrap_or(u16::MAX),
                    ),
                });
                let owed = self.owed_notice();
                let closing = self.before_draw();
                let redraws_band = !self.appended.is_empty();
                // A close redraws every row it owes, so it carries no absence in —
                // the same rule `update` applies, and leaving it out here made a
                // failing frame's close answer for rows it had just restored.
                let carried = if closing {
                    Vec::new()
                } else {
                    self.absent.clone()
                };
                let frame = self.model.frame();
                self.after_draw();
                self.driver.backend_mut().arm(at);
                let outcome =
                    self.driver
                        .render_with_intent(&frame, &self.previous, RenderIntent::Update);
                let fired = self.driver.backend_mut().disarm();
                self.previous = frame;
                match outcome {
                    // Contract 1. The request precedes every write, so no armed
                    // operation anywhere in the frame can have been reached — a
                    // reconstruction asked for after output has already moved rows
                    // the caller was told nothing about.
                    Ok(FrameOutcome::ReconstructionRequired(reason)) => {
                        if fired {
                            return Err(format!(
                                "the frame wrote to the terminal before asking for \
                                 {reason:?}"
                            ));
                        }
                        // Honoured unarmed: the injection applied to the frame that
                        // was refused, not to the coordinator's replay.
                        self.requested += 1;
                        let mut transition = self.reconstruct(POLICY, carried)?;
                        transition.owed_notice = owed;
                        Ok(transition)
                    }
                    // The frame finished before reaching the armed operation, so
                    // nothing was injected: this is an ordinary update and owes
                    // everything one owes, the appended row's visibility included.
                    // Reading that off `outcome.is_ok()` instead conflates it with
                    // a frame that hit the failure and swallowed the error, and
                    // hands the swallowing case a blanket exemption.
                    Ok(FrameOutcome::Drawn) => {
                        self.model.drawn();
                        if fired {
                            // Contract 11. The failure was reached, so it must have
                            // reached the caller too — a swallowed one leaves a
                            // half-drawn frame reported as success.
                            return Err("the injected output failure was reached and the \
                                        render still reported success"
                                .into());
                        }
                        let mut transition: Transition = Authorization::None.into();
                        transition.owed_notice = owed;
                        transition.absent_before = carried;
                        transition.redraws_band = redraws_band;
                        Ok(transition)
                    }
                    Err(_) if !fired => {
                        Err("the render failed without the injected failure being reached".into())
                    }
                    Err(_) => {
                        // That ends this driver's rendering lifecycle: a partial
                        // write cannot be taken back, because native scrollback is
                        // append-only and the transaction cannot know how far it
                        // got. The scenario stops here. What a frame that did not
                        // finish may still not have done is checked by `partial`.
                        self.halted = true;
                        Ok(Transition {
                            partial: true,
                            ..Authorization::None.into()
                        })
                    }
                }
            }
        }
    }

    /// The caller-owned reconstruction, through `render_reflow_with_emission`.
    fn reconstruct(
        &mut self,
        scope: ReplayScope,
        carried: Vec<usize>,
    ) -> Result<Transition, String> {
        // The caller reports the scope its own bound produced.
        // `render_history_tail` returns `Complete` when nothing was omitted, so
        // a policy whose cap did not bite must not claim to be bounded: the
        // driver has no other way to know.
        let scope = match scope {
            ReplayScope::Bounded
                if self.model.bounded_replay().len() == self.model.canonical.len() =>
            {
                ReplayScope::Complete
            }
            scope => scope,
        };
        let frame = self.model.replay_frame(scope);
        let emission = complete_emission_state(&self.model.frame());
        let deferred = overlay_fills_viewport(&frame);
        let outcome = self
            .driver
            .render_reflow_with_emission(&frame, emission, scope)
            .map_err(|error| format!("reconstruction failed: {error}"))?;
        self.previous = frame;
        // Either way the timer is disarmed, so ordinary updates resume. What
        // differs is whether the request survives: `mark_blocked` keeps it and the
        // first uncovering frame re-arms it, which is `update` below.
        self.model.reconstruction_pending = false;
        match outcome {
            ReflowOutcome::Deferred => {
                if !deferred {
                    return Err("the reconstruction deferred while the overlay left a band".into());
                }
                self.model.reconstruction_blocked = true;
                // Nothing was replayed, so the rows stay exactly as absent as they
                // were; the band may still have narrowed on the way here.
                Ok(Transition {
                    absent_before: carried,
                    ..Transition::default()
                })
            }
            ReflowOutcome::Reconstructed => {
                if deferred {
                    return Err("the reconstruction ran with no band to replay into".into());
                }
                // The replay is a frame, and it carries every change since the last
                // one: what it placed is drawn and what its policy dropped is no
                // longer retained, so nothing is left owing on their account. A
                // deferral placed no history, so it discharges nothing — the rows
                // stay owed by the next frame that has a band.
                self.undrawn = false;
                self.appended.clear();
                self.model.reconstruct(scope);
                // A replay re-places every retained row: what fits is displayed and
                // the rest goes to history, so nothing is left covered. Both terms
                // are therefore zero, which is the strictest form of the rule.
                Ok(Authorization::Caller.into())
            }
        }
    }

    /// Apply one model change. Nothing is drawn; the next frame carries it.
    fn change(&mut self, change: Change) {
        match change {
            Change::Append(kind) => {
                self.model.append(kind);
                // The canonical rows, not the retained ones: an append no frame has
                // carried is not retained yet, which is the whole point of the
                // split. Reading `retained.last()` here named the row *before* the
                // one appended, and the obligation then landed on the wrong row.
                if let Some(row) = self.model.canonical.last() {
                    self.appended.push(row.id);
                }
            }
            Change::GrowLive => self.model.live += 1,
            Change::ShrinkLive => self.model.live -= 1,
            Change::Overlay(height) => self.model.overlay = height as usize,
        }
        // Deliberately nothing about coverage here. A band grows and a close
        // repairs at the *frame*, not at the change: an overlay set to zero and
        // back with no frame between never closed anything, and crediting the
        // repair to the change excused rows the overlay was still covering.
        self.undrawn = true;
    }

    /// The row this frame owes the band, if any.
    ///
    /// The newest row appended since the last frame, and only when an overlay
    /// leaves a band *now*: with none, the row has nowhere to go until the close,
    /// which is the deferral the close repairs. Taken at the drawing frame rather
    /// than at the append, because contract 6 says fresh cement appears "when
    /// space exists" and the frame that carries it is where that is decided — a
    /// change and its draw are not the same moment once they can be separated.
    fn owed_notice(&self) -> Option<u32> {
        (self.model.covered() && self.model.band() > 0)
            .then(|| self.appended.last().copied())
            .flatten()
    }

    /// An ordinary update through the production entry point.
    ///
    /// The coordinator's half of the contract: a frame the driver cannot place is
    /// reconstructed here, under this coordinator's replay policy, and the replay
    /// draws it. Nothing is re-issued to the driver, which is what
    /// `ActiveRenderer::render` does with the same outcome.
    /// What this frame does to coverage, taken before it is drawn.
    ///
    /// Both facts belong to the frame rather than to the changes behind it. The
    /// band gains rows when the block or the overlay shrinks or the pane grows, and
    /// nothing redraws the transcript into them until the close; the close is what
    /// redraws them, and only when a frame performs one. An overlay set to zero and
    /// back with no frame between closed nothing, and crediting the repair to the
    /// change excused rows the overlay was still covering.
    /// Whether this frame performs a close, which owes every covered row back.
    fn before_draw(&self) -> bool {
        self.previous
            .lines
            .iter()
            .any(|line| line.region.is_volatile_overlay())
            && self.model.overlay == 0
    }

    /// The frame reached the terminal: the accumulated changes are drawn, the band
    /// it leaves is the one later growth is measured against, and a close has
    /// redrawn what it owed.
    fn after_draw(&mut self) {
        self.undrawn = false;
        self.appended.clear();
    }

    fn update(&mut self) -> Result<Transition, String> {
        let owed = self.owed_notice();
        let closing = self.before_draw();
        let redraws_band = closing || !self.appended.is_empty();
        // A close redraws every non-banked retained row from the canonical frame,
        // so it owes them all back and may cover nothing. Stated here rather than
        // carried as an exception: the carried set is what the close has to clear.
        let carried = if closing {
            Vec::new()
        } else {
            self.absent.clone()
        };
        let frame = self.model.frame();
        let outcome = self
            .driver
            .render_with_intent(&frame, &self.previous, RenderIntent::Update)
            .map_err(|error| format!("update render failed: {error}"))?;
        self.after_draw();
        // A blocked request is re-armed by the first frame that leaves a band to
        // replay into — `ActiveRenderer::render` calls `observe_uncovered` after
        // every update for exactly this. Re-arming suppresses the next ordinary
        // update, which is how the request gets its turn instead of being lost.
        if self.model.reconstruction_blocked && !overlay_fills_viewport(&frame) {
            self.model.reconstruction_blocked = false;
            self.model.reconstruction_pending = true;
        }
        self.previous = frame;
        match outcome {
            FrameOutcome::Drawn => {
                self.model.drawn();
                Ok(Transition {
                    owed_notice: owed,
                    absent_before: carried,
                    redraws_band,
                    ..Authorization::None.into()
                })
            }
            // The coordinator answers with a replay; the frame that was refused
            // drew nothing, so what it would have covered is what the replay is
            // held to.
            FrameOutcome::ReconstructionRequired(_) => {
                self.requested += 1;
                let mut transition = self.reconstruct(POLICY, carried)?;
                transition.owed_notice = owed;
                Ok(transition)
            }
        }
    }

    /// The terminal rows the last accepted observation established.
    pub fn history_rows(&self) -> &[String] {
        &self.history
    }

    pub fn screen_rows(&self) -> &[String] {
        &self.screen
    }

    /// The retained indices the last accepted observation left nowhere.
    ///
    /// The oracle's own record of what coverage is hiding, so a test can check that
    /// a repair cleared it rather than inferring that from a screen.
    pub fn absent_rows(&self) -> &[usize] {
        &self.absent
    }

    /// How many frames the driver refused over this scenario's whole run.
    pub fn reconstructions_requested(&self) -> usize {
        self.requested
    }

    fn observe(&mut self) -> Observation {
        let ops = self.driver.backend_mut().inner.drain_last();
        let terminal = &self.driver.backend().inner;
        Observation {
            history: terminal
                .scrollback_lines()
                .iter()
                .map(|row| row.trim_end().to_string())
                .collect(),
            screen: terminal
                .visible_lines()
                .iter()
                .map(|row| row.trim_end().to_string())
                .collect(),
            cursor: terminal.cursor(),
            ops,
        }
    }
}

/// Every contract, against one observation. `previous_history` is what the
/// terminal held before this transition.
/// Where the retained transcript sits in the band: `retained[start..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Band {
    start: usize,
    end: usize,
}

/// What native scrollback holds, split at the boundary between the shell's own
/// output and the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Banked {
    shell: usize,
    retained: usize,
}

/// How many retained rows native scrollback holds, having checked that it holds
/// exactly the shell's banked output followed by that prefix and nothing else.
///
/// An exact sequence comparison. History is the one place where the expected
/// content is fully determined — padding never reaches it, volatile rows never
/// reach it, and rows leave the band in order — so anything less than equality
/// here is a weaker check than the situation allows.
fn history_prefix(model: &Reference, history: &[String]) -> Result<Banked, String> {
    let retained: Vec<&str> = model.retained.iter().map(|row| row.text.as_str()).collect();
    // A reconstruction emptied the display as well as scrollback, so no shell row
    // is behind the replayed rows.
    let shell: Vec<&str> = if model.shell_alive {
        model.surviving_shell()
    } else {
        Vec::new()
    };
    // How many shell rows are behind the transcript is not assumed: a pane that
    // shrank destroyed the shell's lower rows before the band could evict them, so
    // fewer than all of them may be there. Every split is tried, the most shell
    // rows first, and whichever one the history actually is decides the boundary.
    let mut best: Option<(usize, String)> = None;
    for behind in (0..=shell.len().min(history.len())).rev() {
        let expected: Vec<&str> = shell[..behind]
            .iter()
            .chain(retained.iter())
            .copied()
            .collect();
        if history.len() > expected.len() {
            continue;
        }
        match history
            .iter()
            .zip(expected.iter())
            .position(|(row, want)| row.as_str() != *want)
        {
            None => {
                return Ok(Banked {
                    shell: behind,
                    retained: history.len() - behind,
                });
            }
            Some(index) => {
                if best.is_none() {
                    best = Some((
                        index,
                        format!(
                            "native scrollback row {index} is {:?}, not the {:?} the shell and \
                             the retained transcript put there",
                            history[index], expected[index]
                        ),
                    ));
                }
            }
        }
    }
    let detail = best.map(|(_, message)| message).unwrap_or_else(|| {
        format!(
            "native scrollback holds {} rows, more than the {} the shell and the retained \
                 transcript have between them",
            history.len(),
            shell.len() + retained.len()
        )
    });
    Err(format!(
        "{detail}\n history ={history:?}\n shell   ={shell:?}\n retained={retained:?}"
    ))
}

/// The band's bounds, having checked that the screen is the shell's remaining
/// rows, then padding, then a window of the retained sequence, then the visible
/// volatile rows, then padding.
///
/// The window is found rather than assumed, by trying every candidate and
/// requiring the rest of the screen to account for itself. That is what resolves
/// the one genuine ambiguity — a blank row at the band's edge could be a blank
/// transcript row or padding above it — without giving up on the position of
/// blank rows inside the band.
fn screen_layout(
    model: &Reference,
    screen: &[String],
    banked: Banked,
    band_may_float: bool,
) -> Result<Vec<Band>, String> {
    let retained: Vec<&str> = model.retained.iter().map(|row| row.text.as_str()).collect();
    let volatile = model.visible_volatile();
    // The shell's rows the band has not yet evicted. Those it has are in history,
    // which `history_prefix` already counted.
    let shell: Vec<&str> = if model.shell_alive {
        model.surviving_shell()[banked.shell..].to_vec()
    } else {
        Vec::new()
    };

    // The volatile block: its tokens are unique, so its last row locates it.
    let live_start = match volatile.last() {
        None => screen.len(),
        Some(last) => {
            let anchor = screen.iter().rposition(|row| row == last).ok_or_else(|| {
                format!(
                    "the volatile block's last row {last:?} is not on screen\n screen={screen:?}"
                )
            })?;
            let start = anchor.checked_sub(volatile.len() - 1).ok_or_else(|| {
                format!(
                    "the volatile block's {} rows do not fit above its last row at {anchor}\n \
                         screen={screen:?}",
                    volatile.len()
                )
            })?;
            if screen[start..=anchor] != volatile[..] {
                return Err(format!(
                    "the volatile rows on screen are {:?}, not {volatile:?}\n screen={screen:?}",
                    &screen[start..=anchor]
                ));
            }
            start
        }
    };
    for (offset, row) in screen[(live_start + volatile.len()).min(screen.len())..]
        .iter()
        .enumerate()
    {
        if !row.is_empty() {
            return Err(format!(
                "row {} below the volatile block is {row:?}, not padding\n screen={screen:?}",
                live_start + volatile.len() + offset
            ));
        }
    }

    let above = &screen[..live_start];
    // Every window the screen is consistent with, longest first. More than one
    // can fit: a blank row at the band's top edge could be a blank transcript row
    // or padding above it, and a scenario that repeats a token deliberately makes
    // two positions equally good readings of the same row. The caller accepts the
    // observation if *any* reading satisfies the contracts, so a failure means no
    // reading does.
    let mut readings = Vec::new();
    // Blank rows between the band and volatile block. A resize preview does not
    // replay canonical cement, so its band may float while live rows move; history,
    // shell rows, padding and duplication remain checked.
    let gaps = if band_may_float { above.len() } else { 0 };
    for gap in 0..=gaps {
        if above[above.len() - gap..].iter().any(|row| !row.is_empty()) {
            break;
        }
        let upper = above.len() - gap;
        for length in (0..=upper.min(retained.len())).rev() {
            // The band cannot begin before what history already holds: a row in
            // both is a duplicate, and the window that would claim one is not a
            // reading of this screen but a second copy of that row.
            for start in banked.retained..=retained.len() - length {
                if above[upper - length..upper] != retained[start..start + length] {
                    continue;
                }
                let head = &above[..upper - length];
                // The shell's rows, then padding. Every row the model still lists
                // is owed: a shrink that dropped some removed them from the model
                // rather than earning an exception, so there is nothing to excuse
                // here.
                if head.len() < shell.len() || head[..shell.len()] != shell[..] {
                    continue;
                }
                if head[shell.len()..].iter().any(|row| !row.is_empty()) {
                    continue;
                }
                readings.push(Band {
                    start,
                    end: start + length,
                });
            }
        }
    }
    if !readings.is_empty() {
        return Ok(readings);
    }
    Err(format!(
        "the rows above the volatile block are not the shell's {shell:?} then padding then a \
         window of the retained transcript {retained:?} starting at or after retained row {}, \
         where history ends\n above={above:?}",
        banked.retained
    ))
}

/// What a frame that did not finish may still not have done.
///
/// It may leave rows half-placed — the write that would have placed them is the
/// one that failed — so where they are is not asked. It may not rewrite history,
/// and it may not put a volatile or invented row there: `write_rows_into_history`
/// erases each row before writing it, so a failure between the two banks a blank,
/// never somebody else's content.
fn partial_frame(
    model: &Reference,
    observation: &Observation,
    previous_history: &[String],
    authorized: Authorization,
    purged: bool,
) -> Result<(), String> {
    if purged && authorized == Authorization::None {
        return Err("a frame that failed part-way purged history without authorization".into());
    }
    // An authorized purge that then failed leaves history *empty*: the rows are
    // gone from scrollback and only the frame that did not finish would have put
    // them back. Nothing can recover that, which is the whole reason a failure
    // ends the lifecycle rather than inviting a retry.
    if !purged && !observation.history.starts_with(previous_history) {
        return Err(format!(
            "a frame that failed part-way rewrote history: was {previous_history:?}, is {:?}",
            observation.history
        ));
    }
    let volatile: HashSet<String> = model.volatile_texts().into_iter().collect();
    let declared: HashSet<&str> = model
        .surviving_shell()
        .into_iter()
        .chain(model.canonical.iter().map(|row| row.text.as_str()))
        .filter(|text| !text.is_empty())
        .collect();
    for (index, row) in observation.history.iter().enumerate() {
        if row.is_empty() {
            continue;
        }
        if volatile.contains(row.as_str()) {
            return Err(format!(
                "a frame that failed part-way banked the volatile row {row:?} at {index}"
            ));
        }
        if !declared.contains(row.as_str()) {
            return Err(format!(
                "a frame that failed part-way banked {row:?} at {index}, which no frame declared"
            ));
        }
    }
    Ok(())
}

/// The rows' obligations against one reading of the band.
///
/// History holds `retained[..banked]` and the band holds
/// `retained[band.start..band.end]`, both exact. The rows that are nowhere are
/// therefore two named runs: `[banked, start)`, which an overlay hides ahead of
/// the band, and `[end, len)`, which it hides behind the band or which arrived
/// with no band to land in.
///
/// Naming the runs replaces an allowance — "as many rows as the tallest pane
/// could have been showing" — that permitted erasing rows nothing covered.
fn placed_rows(
    model: &Reference,
    transition: &Transition,
    band: Band,
    banked: Banked,
    absent: &[usize],
) -> Result<(), String> {
    let banked_rows = banked.retained;
    let hidden = band.start.saturating_sub(banked_rows);
    // The run behind the band, to the end of the retained sequence.
    let behind_from = band.end.min(model.retained.len());
    let behind_to = model.retained.len();
    let outstanding = behind_to - behind_from;

    // T2a. Contracts 3 and 5, as identities. A frame that places no cement does not
    // redraw the band, so a row that was absent stays absent and a row that was
    // visible stays visible. A count of them cannot say that: reduced to
    // `absent_before.len()`, the rule accepted a grow-only preview that swapped a
    // visible row for a covered one — the number held and the rows changed.
    //
    // Gated on the repaint, because an append *does* replace the band from the
    // canonical frame, and a covered row legitimately returns with it once the band
    // has room again.
    //
    // A carried row that is now banked is no longer absent.
    for index in transition
        .absent_before
        .iter()
        .filter(|_| !transition.redraws_band)
    {
        if !absent.contains(index) && *index >= banked_rows {
            return Err(format!(
                "retained row {index} ({:?}) was absent before this transition and is on \
                 screen after it, though nothing redrew the band",
                model.retained[*index].text
            ));
        }
    }

    // T2b. Occupancy bounds new absence under coverage; an unchanged band can carry
    // prior absence. Settled uncovered frames and successful replays require none.
    let owed = model.retained.len().saturating_sub(banked_rows);
    let unavoidable = owed.saturating_sub(model.band_room(banked.shell));
    let carried_absent = if transition.redraws_band {
        0
    } else {
        transition
            .absent_before
            .iter()
            .filter(|index| **index >= banked_rows)
            .count()
    };
    let allowed = if transition.authorized == Authorization::Caller {
        0
    } else if transition.band_unsettled && !model.covered() {
        carried_absent
    } else if !model.covered() {
        0
    } else {
        unavoidable.max(carried_absent)
    };
    if hidden + outstanding > allowed {
        return Err(format!(
            "{:?} and {:?} are missing, {} rows in all, but {owed} owed rows and a {}-row \
             band leave {unavoidable} unavoidable and {carried_absent} carried; this \
             transition allows {allowed}",
            model.texts(banked_rows..band.start),
            model.texts(behind_from..behind_to),
            hidden + outstanding,
            model.band_room(banked.shell)
        ));
    }

    // N1. Contract 6: cement that arrives under a short overlay is *visible* as
    // it arrives, not merely present somewhere.
    //
    // Checked as "the band reaches the end of the retained sequence" rather than
    // by searching for the row's text. A search accepts a notice that only
    // reached scrollback, which is not a notice appearing, and cannot tell two
    // rows apart when a scenario repeats a token deliberately. The band's bounds
    // do both.
    // The row is located by identity: a reconstruction during this very
    // transition can renumber the retained sequence. A row a bounded replay then
    // dropped owes nothing — it is no longer retained.
    if let Some(newest) = transition
        .owed_notice
        .and_then(|id| model.retained.iter().position(|row| row.id == id))
        && !(band.start..band.end).contains(&newest)
    {
        return Err(format!(
            "the row just appended under an overlay leaving a {}-row band is not in the band: \
             it is retained row {newest}, and the band holds {}..{}. Reaching scrollback is \
             not appearing.",
            model.band(),
            band.start,
            band.end
        ));
    }
    Ok(())
}

/// The retained indices a reading leaves nowhere: ahead of the band, and behind
/// it.
fn absent_indices(model: &Reference, band: Band, banked: usize) -> Vec<usize> {
    (banked..band.start)
        .chain(band.end..model.retained.len())
        .collect()
}

fn check(
    model: &Reference,
    observation: &Observation,
    transition: &Transition,
    previous_history: &[String],
    previous_screen: &[String],
) -> Result<Option<Vec<usize>>, String> {
    if transition.silent {
        // The promise is no terminal I/O, so that is what is checked. Comparing
        // the resulting text instead accepts any sequence of operations that
        // happens to cancel out — a clear and a redraw, a scroll and a scroll
        // back — and a resize notification's contract is that nothing is sent.
        if !observation.ops.is_empty() {
            return Err(format!(
                "a transition that must perform no terminal I/O issued {} operations: {:?}",
                observation.ops.len(),
                observation.ops
            ));
        }
        if observation.history != previous_history || observation.screen != previous_screen {
            return Err(format!(
                "a transition that issued no terminal operations still moved the terminal: \
                 history {previous_history:?} -> {:?}, screen {previous_screen:?} -> {:?}",
                observation.history, observation.screen
            ));
        }
        // `None`: this transition computed no coverage of its own, so whatever the
        // last one established still stands. Returning an empty set instead reset
        // it, and the next preview was then held to losing a row an overlay had
        // been covering since before it ran.
        return Ok(None);
    }
    let purged = observation.purged();
    let authorized = transition.authorized;
    if transition.partial {
        partial_frame(model, observation, previous_history, authorized, purged)?;
        return Ok(None);
    }

    // P1 (physical). History is append-only unless an authorized
    // reconstruction replaced it.
    if purged && authorized == Authorization::None {
        return Err("history was purged by a transition that authorizes no purge".into());
    }
    if !purged && !observation.history.starts_with(previous_history) {
        return Err(format!(
            "history is not an extension of what it held: was {previous_history:?}"
        ));
    }
    if !purged && authorized == Authorization::Caller {
        return Err("a caller-owned reconstruction replayed without purging".into());
    }

    // W1 (physical).
    for row in &observation.screen {
        if row.chars().count() > model.size.width as usize {
            return Err(format!("a screen row is wider than the pane: {row:?}"));
        }
    }

    // R1 (physical). Every scroll region the frame set fits the pane.
    //
    // A region whose bottom reaches past the last row is refused outright — by
    // `VirtualTerminal`, and by tmux 3.6b, which
    // `pluto-cli/tests/tmux_terminal_conformance.rs` measured. The `NewLine`s the
    // driver then issues scroll the whole screen instead of the band, banking
    // whatever happens to be on it. Asserted on the operations rather than on the
    // rows, because a refused region and a correct one differ only in what the
    // scrolls below them touch, and that difference is not always a lost row.
    for op in &observation.ops {
        if let TermOp::SetScrollRegion { top, bottom } = op
            && (*bottom > model.size.height || top >= bottom)
        {
            return Err(format!(
                "a scroll region {top}..{bottom} does not fit a {}-row pane, so the terminal \
                 refuses it and the scrolls inside it move the whole screen",
                model.size.height
            ));
        }
    }

    // H4 (physical and logical at once). Native scrollback holds the shell's
    // banked output followed by a prefix of the retained transcript, and nothing
    // else — no padding, no volatile row, no row a bounded replay dropped.
    //
    // Checked as an exact sequence rather than as a set of counts. That is what
    // makes the *position* of a blank transcript row observable here: history
    // `[A, "", B]` and history `[A, B, ""]` hold the same rows and the same
    // number of blanks, and only one of them is the transcript. Counting cannot
    // tell them apart; this can.
    let banked = history_prefix(model, &observation.history)?;

    // S2 (physical and logical at once). The screen holds, in this order and
    // contiguously apart from padding: the shell's surviving rows, the band — a
    // window of the retained sequence — and the visible volatile rows.
    //
    // Locating the window's bounds rather than matching a set is what makes a
    // blank row's position observable on screen too, and what makes an erased
    // row a failure rather than a smaller count.
    let readings = screen_layout(
        model,
        &observation.screen,
        banked,
        transition.band_unsettled,
    )?;
    // Accepted if any reading of the band satisfies the rows' obligations. The
    // reported failure is the longest reading's, which is the one that claims the
    // most rows are where they should be.
    let mut placement = Err(String::new());
    let mut absent = Vec::new();
    for band in &readings {
        // A transition that did not place the band is not asked *where* the rows
        // are — that is the previous layout's answer — but it is still asked
        // whether they are anywhere. Forgiving position is not forgiving loss: a
        // preview that erased the transcript and re-parked the caret correctly
        // passed every other check in this file.
        absent = absent_indices(model, *band, banked.retained);
        placement = placed_rows(model, transition, *band, banked, &absent);
        if placement.is_ok() {
            break;
        }
    }
    placement.map_err(|failure| format!("{failure}\n readings={readings:?} banked={banked:?}"))?;

    // C1 (physical). The caret rests on the last volatile row, which is where
    // the frame's cursor target puts it. `screen_layout` has already established
    // that the block is on screen, contiguous and in order.
    let volatile_rows = model.volatile_texts();
    if let Some(last) = volatile_rows.last()
        && let Some(row) = observation
            .screen
            .iter()
            .rposition(|seen| seen == last.as_str())
    {
        let expected_row = u16::try_from(row).unwrap_or(u16::MAX);
        if observation.cursor != (0, expected_row) {
            return Err(format!(
                "the caret is at {:?}, not on the last volatile row at row {expected_row}",
                observation.cursor
            ));
        }
    }

    Ok(Some(absent))
}

/// A systematic corruption sweep over the predicates, from an external audit of
/// this specification.
///
/// Kept as its own layer rather than folded into `oracle`: it enumerates
/// mutations mechanically across a matrix of states — delete, duplicate and
/// reorder every row of history and of the band, drop the live block, move the
/// caret, issue an unauthorized purge — where `oracle` hand-builds one accepted
/// and one rejected observation per contract. The two find different things. This
/// layer found that a resize preview accepted a deleted transcript row after the
/// hand-built version had already been fixed to catch a deleted composer.
#[cfg(test)]
mod audit;

/// Tests of the predicates themselves, not of the driver.
///
/// A sweep can only report that the specification and the driver disagree. These
/// pin which one is wrong, in both directions: each contract gets an observation
/// it must accept and a targeted corruption it must reject. A predicate that
/// accepts its own corruption is a predicate the sweep cannot enforce, however
/// many cases it runs — and four of these corruptions were accepted by the
/// counting predicates this replaced.
#[cfg(test)]
mod oracle {
    use super::{Observation, Reference, Transition, check};

    /// A model with `cement` transcript rows, an `overlay`-row palette and a
    /// one-row composer in a pane `height` tall with no shell output.
    fn model(height: u16, cement: &[super::Cement], overlay: usize) -> Reference {
        let mut model = Reference::new(height, 0);
        for kind in cement {
            model.append(*kind);
        }
        // These are hand-built *states*, so the rows are on the terminal already.
        // An appended row that no frame has carried is owed nothing, which is the
        // point of the split and the wrong starting point for these.
        model.drawn();
        model.overlay = overlay;
        model
    }

    /// An observation of exactly these rows, with the caret where the frame's
    /// cursor target puts it: on the last volatile row.
    fn seen(model: &Reference, history: &[&str], screen: &[&str]) -> Observation {
        let last = model.volatile_texts().last().cloned().unwrap_or_default();
        let row = screen
            .iter()
            .rposition(|seen| *seen == last.as_str())
            .unwrap_or(0);
        Observation {
            history: history.iter().map(|row| row.to_string()).collect(),
            screen: screen.iter().map(|row| row.to_string()).collect(),
            cursor: (0, u16::try_from(row).unwrap_or(0)),
            ops: Vec::new(),
        }
    }

    fn accepts(model: &Reference, observation: &Observation, previous: &[&str]) {
        accepts_covering(model, observation, previous, &Transition::default());
    }

    /// The same, for a fixture whose state includes rows coverage is hiding.
    ///
    /// The transition states what it covered; the predicate never infers that from
    /// the rows observed missing, which is what let a frame covering nothing delete
    /// a visible row.
    fn accepts_covering(
        model: &Reference,
        observation: &Observation,
        previous: &[&str],
        transition: &Transition,
    ) {
        let previous: Vec<String> = previous.iter().map(|row| row.to_string()).collect();
        check(
            model,
            observation,
            transition,
            &previous,
            &observation.screen,
        )
        .expect("this observation is a correct rendering and must be accepted");
    }

    fn rejects(model: &Reference, observation: &Observation, previous: &[&str], because: &str) {
        let previous: Vec<String> = previous.iter().map(|row| row.to_string()).collect();
        let report = check(
            model,
            observation,
            &Transition::default(),
            &previous,
            &observation.screen,
        )
        .expect_err("this observation is corrupt and must be rejected");
        assert!(
            report.contains(because),
            "rejected for the wrong reason: wanted {because:?}, got {report}"
        );
    }

    /// Contract 6. A notice that only reached scrollback has not appeared, and the
    /// old predicate searched history and screen together, so it accepted one.
    #[test]
    fn a_notice_only_in_scrollback_is_not_a_notice_appearing() {
        let model = model(4, &[super::Cement::Unique; 2], 1);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();
        let owed = Transition {
            owed_notice: Some(model.retained[1].id),
            ..Transition::default()
        };
        let previous: Vec<String> = Vec::new();

        let visible = seen(&model, &[], &[&rows[0], &rows[1], "O1", "L1"]);
        check(&model, &visible, &owed, &previous, &visible.screen)
            .expect("both rows in the band, the newest included");

        // A valid prefix of history — so nothing else objects — with the newest
        // row banked instead of placed, and an empty band above the overlay.
        let banked = seen(&model, &[&rows[0], &rows[1]], &["", "", "O1", "L1"]);
        let report = check(&model, &banked, &owed, &previous, &banked.screen)
            .expect_err("a notice only in scrollback has not appeared");
        assert!(report.contains("not in the band"), "{report}");
    }

    /// Contract 3. Three transcript rows above a two-row block in a five-row pane
    /// all fit, so coverage is hiding none of them. The old allowance — "as many
    /// rows as the tallest pane could have shown" — accepted all three erased.
    #[test]
    fn erasing_rows_that_fit_is_not_coverage_hiding_them() {
        let model = model(5, &[super::Cement::Unique; 3], 1);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let intact = seen(&model, &[], &[&rows[0], &rows[1], &rows[2], "O1", "L1"]);
        accepts(&model, &intact, &[]);

        let erased = seen(&model, &[], &["", "", "", "O1", "L1"]);
        rejects(&model, &erased, &[], "leave 0 unavoidable");
    }

    /// Contract 3, on blank rows. `[A, "", B]` and `[A, B, ""]` hold the same rows
    /// and the same number of blanks; only one of them is the transcript. The old
    /// predicate counted blanks and accepted both.
    #[test]
    fn a_blank_row_moved_out_of_its_place_is_rejected() {
        let model = model(
            5,
            &[
                super::Cement::Unique,
                super::Cement::Blank,
                super::Cement::Unique,
            ],
            0,
        );
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let in_place = seen(&model, &[], &[&rows[0], "", &rows[2], "L1", ""]);
        accepts(&model, &in_place, &[]);

        let displaced = seen(&model, &[], &[&rows[0], &rows[2], "", "L1", ""]);
        rejects(&model, &displaced, &[], "window of the retained transcript");
    }

    /// The same, in history, where the expected content is fully determined.
    #[test]
    fn a_blank_row_moved_out_of_its_place_in_history_is_rejected() {
        let model = model(
            2,
            &[
                super::Cement::Unique,
                super::Cement::Blank,
                super::Cement::Unique,
            ],
            0,
        );
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let in_place = seen(&model, &[&rows[0], ""], &[&rows[2], "L1"]);
        accepts(&model, &in_place, &[&rows[0], ""]);

        let displaced = seen(&model, &[&rows[0], &rows[2]], &["", "L1"]);
        rejects(&model, &displaced, &[&rows[0]], "native scrollback row 1");
    }

    /// Contract 8. Renderer-made padding must not reach history.
    #[test]
    fn a_blank_row_banked_where_no_transcript_row_is_blank_is_rejected() {
        let model = model(2, &[super::Cement::Unique; 2], 0);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let clean = seen(&model, &[&rows[0]], &[&rows[1], "L1"]);
        accepts(&model, &clean, &[&rows[0]]);

        let padded = seen(&model, &[&rows[0], ""], &[&rows[1], "L1"]);
        rejects(&model, &padded, &[&rows[0]], "native scrollback row 1");
    }

    /// Contract 8. Volatile UI must not reach history.
    #[test]
    fn a_volatile_row_in_history_is_rejected() {
        let model = model(2, &[super::Cement::Unique; 2], 0);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let leaked = seen(&model, &[&rows[0], "L1"], &[&rows[1], "L1"]);
        rejects(&model, &leaked, &[&rows[0]], "native scrollback row 1");
    }

    /// Contract 3. A row in history *and* the band is the duplication that both
    /// terminal defects reaching a user were.
    #[test]
    fn a_row_in_history_and_the_band_at_once_is_rejected() {
        let model = model(4, &[super::Cement::Unique; 2], 0);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let once = seen(&model, &[&rows[0]], &[&rows[1], "L1", "", ""]);
        accepts(&model, &once, &[&rows[0]]);

        let twice = seen(&model, &[&rows[0]], &[&rows[0], &rows[1], "L1", ""]);
        rejects(
            &model,
            &twice,
            &[&rows[0]],
            "window of the retained transcript",
        );
    }

    /// Contract 10. A row a bounded replay left out must not be on screen: an
    /// offset into the retained sequence is not an offset into the canonical one.
    #[test]
    fn a_row_a_bounded_replay_dropped_is_rejected_on_screen() {
        let mut model = model(6, &[super::Cement::Unique; 5], 0);
        let dropped = model.canonical[2].text.clone();
        model.reconstruct(super::ReplayScope::Bounded);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();
        assert!(
            !rows.contains(&dropped),
            "the bounded policy must drop a row for this to test anything"
        );

        let kept = seen(&model, &[], &[&rows[0], &rows[1], &rows[2], "L1", "", ""]);
        accepts(&model, &kept, &[]);

        let revived = seen(
            &model,
            &[],
            &[&rows[0], &dropped, &rows[1], &rows[2], "L1", ""],
        );
        rejects(&model, &revived, &[], "window of the retained transcript");
    }

    /// Contract 4, the other direction: a row an overlay genuinely covers may be
    /// absent, and the predicate must not call that a loss.
    #[test]
    fn a_row_a_tall_overlay_covers_may_be_absent() {
        let short = model(3, &[super::Cement::Unique; 2], 2);
        let rows: Vec<String> = short.retained.iter().map(|r| r.text.clone()).collect();

        // Two rows owed, a three-row pane and a two-row overlay with the composer:
        // the band has no room at all, so the second row's absence is unavoidable
        // and the predicate reads that off the occupancy, not off the absence.
        let covered = seen(&short, &[&rows[0]], &["O1", "O2", "L1"]);
        accepts(&short, &covered, &[&rows[0]]);

        // Room for one, so exactly one may be missing — not two.
        let taller = model(4, &[super::Cement::Unique; 3], 2);
        let more: Vec<String> = taller.retained.iter().map(|r| r.text.clone()).collect();
        let fits = seen(&taller, &[&more[0]], &[&more[1], "O1", "O2", "L1"]);
        accepts(&taller, &fits, &[&more[0]]);

        let overreach = seen(&taller, &[&more[0]], &["", "O1", "O2", "L1"]);
        let report = check(
            &taller,
            &overreach,
            &Transition::default(),
            &[more[0].clone()],
            &overreach.screen,
        )
        .expect_err("a band with room for one row may not lose two");
        assert!(report.contains("leave 1 unavoidable"), "{report}");
    }

    /// Contract 1. An append may extend history; nothing else may rewrite it.
    #[test]
    fn rewriting_history_is_rejected() {
        let model = model(2, &[super::Cement::Unique; 2], 0);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

        let rewritten = seen(&model, &[&rows[0]], &[&rows[1], "L1"]);
        rejects(
            &model,
            &rewritten,
            &[&rows[1]],
            "history is not an extension",
        );
    }

    /// A row the renderer invented — a short row written over the tail of a longer
    /// one leaves exactly this.
    #[test]
    fn a_row_no_frame_declared_is_rejected() {
        let model = model(3, &[super::Cement::Unique; 1], 0);
        let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();
        let merged = format!("{}L1", rows[0]);

        let garbled = seen(&model, &[], &[&merged, "L1", ""]);
        rejects(&model, &garbled, &[], "window of the retained transcript");
    }

    /// Exceptional states are the part of an oracle that rots: each one was
    /// written to excuse one thing and quietly excused everything alongside it.
    /// A review found nine such gaps; these are the ones expressible against a
    /// hand-built observation.
    mod exceptions {
        use super::{accepts, model, rejects, seen};
        use crate::rowspec::{Cement, Transition, check};

        /// A preview does not place the band. It does redraw the volatile block at
        /// the new size — that is the whole of what it is for — so a preview that
        /// dropped the composer was the strongest evidence the old blanket
        /// exemption was wrong: it passed every test in the suite.
        #[test]
        fn a_preview_still_owes_the_volatile_block() {
            let model = model(4, &[Cement::Unique; 2], 0);
            let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();
            let preview = Transition {
                band_unsettled: true,
                ..Transition::default()
            };
            let previous: Vec<String> = Vec::new();

            // The band floats — a grown pane leaves a gap under it — and that is
            // the only thing forgiven.
            let floated = seen(&model, &[], &[&rows[0], &rows[1], "", "L1"]);
            check(&model, &floated, &preview, &previous, &floated.screen)
                .expect("a preview may leave the band where the old layout put it");

            let composerless = seen(&model, &[], &[&rows[0], &rows[1], "", ""]);
            let report = check(
                &model,
                &composerless,
                &preview,
                &previous,
                &composerless.screen,
            )
            .expect_err("a preview that drops the composer is not a preview");
            assert!(report.contains("is not on screen"), "{report}");
        }

        /// A blank row appended under a short overlay is owed in the band like any
        /// other. Naming the owed row by its text dropped the obligation for
        /// exactly the row whose position is hardest to see.
        #[test]
        fn a_blank_row_appended_under_an_overlay_is_still_owed_in_the_band() {
            let model = model(4, &[Cement::Unique, Cement::Blank], 1);
            let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();
            let owed = Transition {
                owed_notice: Some(model.retained[1].id),
                ..Transition::default()
            };
            let previous: Vec<String> = Vec::new();

            let placed = seen(&model, &[], &[&rows[0], "", "O1", "L1"]);
            check(&model, &placed, &owed, &previous, &placed.screen)
                .expect("the blank row is in the band, below the row before it");

            // Banked instead of placed: a valid history prefix, so only the
            // visibility obligation can catch it.
            let banked = seen(&model, &[&rows[0], ""], &["", "", "O1", "L1"]);
            let report = check(&model, &banked, &owed, &previous, &banked.screen)
                .expect_err("a blank row that only reached scrollback has not appeared");
            assert!(report.contains("not in the band"), "{report}");
        }

        /// Older rows already in native scrollback need no screen space, so they
        /// must not make "everything fits" false. While they did, an erased visible
        /// row stopped being a failure the longer a session ran.
        #[test]
        fn rows_already_in_history_do_not_excuse_erasing_the_visible_ones() {
            let model = model(4, &[Cement::Unique; 4], 1);
            let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

            let intact = seen(
                &model,
                &[&rows[0], &rows[1]],
                &[&rows[2], &rows[3], "O1", "L1"],
            );
            accepts(&model, &intact, &[&rows[0], &rows[1]]);

            let erased = seen(&model, &[&rows[0], &rows[1]], &["", "", "O1", "L1"]);
            rejects(
                &model,
                &erased,
                &[&rows[0], &rows[1]],
                "leave 0 unavoidable",
            );
        }

        /// There is no state in which history may skip a retained row. The
        /// allowance that permitted one is gone: the driver asks the coordinator
        /// to replace history rather than bank past a covered row, so a gap in
        /// scrollback is a defect in every state.
        #[test]
        fn history_may_not_skip_a_retained_row_in_any_state() {
            let model = model(5, &[Cement::Unique; 5], 1);
            let rows: Vec<String> = model.retained.iter().map(|r| r.text.clone()).collect();

            let exact = seen(
                &model,
                &[&rows[0], &rows[1]],
                &[&rows[2], &rows[3], &rows[4], "O1", "L1"],
            );
            accepts(&model, &exact, &[&rows[0], &rows[1]]);

            let skipped = seen(
                &model,
                &[&rows[0], &rows[2]],
                &[&rows[3], &rows[4], "O1", "L1", ""],
            );
            rejects(&model, &skipped, &[&rows[0]], "native scrollback row 1");
        }
    }
}
