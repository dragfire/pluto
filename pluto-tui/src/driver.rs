//! The frame driver (`FrameDriver`): renders a compiled `RenderFrame`
//! onto any `Backend` — the production `CrosstermBackend`, or the
//! `VirtualTerminal` model under test. It uses a surgical in-place update when
//! the live block is stable, otherwise a full redraw or explicit reflow, with
//! scrollback planned by the watermark in `frame::plan_scrollback`.

use crate::backend::{Backend, ClearMode, TerminalCommand};
use crate::frame::{
    EmissionState, PartialHistory, complete_emission_state, partial_prefix_matches_first_cement,
    partial_prefix_matches_watermark, plan_scrollback_with_partial,
};
use crate::geometry::{InlineViewport, Position, Rect, Size};
use crate::geometry::{capped_u16, live_top};
use crate::render::{
    CursorTarget, FrameOutcome, ReconstructionReason, ReflowOutcome, Region, RenderFrame,
    RenderIntent, RenderLine, ReplayScope, ScrollbackPlan, encode_line,
};

fn physical_scroll_bottom(logical_bottom: u16, pane_height: u16) -> u16 {
    // DECSTBM needs two rows. Borrow the first volatile row; every caller
    // repaints that row before ending the synchronized transaction.
    if logical_bottom == 1 && pane_height > 1 {
        2
    } else {
        logical_bottom
    }
}

/// Renders a compiled frame onto any `Backend`. This
/// selects a surgical in-place update when the live block is stable; otherwise
/// it redraws (rewind → emit append++live_tail, erasing row by row → park).
///
/// The driver is generic over the terminal boundary: line content goes through
/// `Backend::write` (one structured `RenderLine` per body row, advanced with
/// `TerminalCommand::NewLine` between rows — never after the final row), while
/// cursor/screen state goes through `Backend::command`. Tests bind it to
/// `VirtualTerminal`; `CrosstermBackend` is the production shape.
///
/// # A render that fails ends this driver's lifecycle
///
/// An `Err` from any `render*` method means the frame stopped part-way, and the
/// driver must not be rendered again. There is no recovery to offer:
///
/// - Native scrollback is append-only. A frame that had already scrolled a row
///   into it cannot take that row back, so a second attempt at the same frame
///   banks it twice.
/// - A reconstruction that issued its purge and then failed has emptied
///   scrollback. Only the frame that did not finish would have replayed it.
/// - The caret is wherever the backend refused, and the cleanup on the way out
///   moved it again, so no relative path has an anchor to measure from.
///
/// `pluto-cli` implements this: `event_loop` propagates the error, restores the
/// terminal and exits. The contract is stated here because the alternative is
/// silent corruption, and because a caller cannot infer it from the signature.
#[derive(Debug)]
pub struct FrameDriver<B> {
    backend: B,
    emission: EmissionState,
    viewport: InlineViewport,
    /// What the transcript looked like when a volatile overlay covered it.
    covered: Option<Coverage>,
    /// Where the transcript's rows are: banked, displayed, or covered.
    placement: TranscriptPlacement,
    /// The shell's own rows still on screen above everything Pluto has drawn.
    shell_rows: ShellRows,
}

/// Where the transcript's rows are. Every row placed so far is in native
/// scrollback, in the band above the live block, or hidden by an overlay on one
/// side of that band or the other, and the four partition them in order:
///
/// ```text
/// placed = banked + covered_before + displayed + covered_after
/// ```
///
/// `banked` rises when a scroll evicts, off the front of the band. The
/// displayed run shrinks from the back when an overlay grows over it, and moves
/// forward when a repaint places newer rows. Evicting and covering are
/// different operations on the same sequence, which is why geometry alone
/// cannot tell them apart: a live top that moved up means two evicted rows or
/// two covered ones depending on which happened, and the difference is where
/// the restore has to start.
///
/// `banked` is an offset into *the sequence the terminal actually holds*, which
/// is the canonical transcript only while `canonical_prefix` is true. Ordinary
/// appends keep that true — they extend the prefix. A bounded replay does not:
/// `render_history_tail` keeps the root header and truncates the middle, so
/// what the terminal holds is neither a prefix nor a suffix of the canonical
/// rows, and `canonical[banked..]` names rows that are not the ones in history.
///
/// Resetting the count at a purge is therefore not enough on its own. A purge
/// that replays the whole transcript restores the prefix relationship; one that
/// replays a bounded subset breaks it, and until something replays in full
/// again no consumer may index the canonical transcript by this count.
///
/// Coverage is the second way to break it, and the reason the covered rows are
/// split in two. An overlay hides rows either side of the band: the tail, when
/// it grows upward over what was displayed, and then the middle, once cement
/// arriving during coverage moves the band on to newer rows. What must never
/// happen is a row reaching scrollback from *after* a hidden one — native
/// scrollback would read `c01 c02 c03 c06` while a count of four claims
/// `c01`-`c04`, and it is append-only, so nothing short of a purge takes that
/// back. Nothing scrolls the band while an overlay is up; the band is
/// repainted instead (`overlay_repaint`), which evicts nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TranscriptPlacement {
    banked: usize,
    canonical_prefix: bool,
    /// Rows hidden between what scrollback holds and the band's first row.
    covered_before: usize,
    displayed: usize,
    /// Rows hidden below the band's last row.
    covered_after: usize,
}

impl Default for TranscriptPlacement {
    fn default() -> Self {
        // Empty scrollback is a prefix of every transcript.
        Self {
            banked: 0,
            canonical_prefix: true,
            covered_before: 0,
            displayed: 0,
            covered_after: 0,
        }
    }
}

impl TranscriptPlacement {
    /// `rows` transcript rows appended to the bottom of a band `height` tall,
    /// one region scroll each. The band holds at most `height`, so whatever
    /// overflows leaves the top in order — and a scroll that only reaches rows
    /// above the transcript, a startup shell floor's for instance, evicts none
    /// of it.
    fn appended_through_band(&mut self, rows: usize, height: u16) {
        let filled = self.displayed.saturating_add(rows);
        self.banked = self
            .banked
            .saturating_add(filled.saturating_sub(height as usize));
        self.displayed = filled.min(height as usize);
    }

    /// A band `height` tall scrolled up by `rows` with nothing written into it
    /// (the shrink repair). The transcript sits at the bottom of the band, so
    /// what survives is the shorter of what it held and what the band keeps.
    fn scrolled_without_writing(&mut self, rows: u16, height: u16) {
        let surviving = self.displayed.min(height.saturating_sub(rows) as usize);
        self.banked = self
            .banked
            .saturating_add(self.displayed.saturating_sub(surviving));
        self.displayed = surviving;
    }

    /// Rows written into the band and scrolled straight back out of it, so the
    /// only rows the scroll evicts are ones it just wrote (`bank_rows`).
    fn banked_directly(&mut self, rows: usize) {
        self.banked = self.banked.saturating_add(rows);
    }

    /// Transcript rows written into rows the live block vacated, in place.
    fn placed_inline(&mut self, rows: usize) {
        self.displayed = self.displayed.saturating_add(rows);
    }

    /// The live block's top moved to `top` over rows it does not evict: an
    /// overlay hides them, and its close redraws them from the canonical frame.
    /// They leave the display without reaching scrollback.
    ///
    /// The run ends on the row below `previous_top`, so where it *starts* is
    /// what decides how much of it the block now hides. Comparing the count
    /// with `top` alone assumes it starts at row zero, which is wrong whenever
    /// anything sits above it — a startup shell floor, most obviously, where a
    /// one-row transcript at row three is entirely hidden by a block arriving
    /// at row two while the count says one row still shows.
    fn covered_above(&mut self, top: u16, previous_top: u16) {
        let start = self.run_start(previous_top);
        let remaining = (top as usize).saturating_sub(start).min(self.displayed);
        let hidden = self.displayed.saturating_sub(remaining);
        self.covered_after = self.covered_after.saturating_add(hidden);
        self.displayed = remaining;
    }

    /// The screen row the displayed run begins on, given the live top it ends
    /// below. Every site that writes the band leaves it ending there.
    fn run_start(&self, live_top: u16) -> usize {
        (live_top as usize).saturating_sub(self.displayed)
    }

    /// The band went from `previous` rows to `band` because the pane shrank.
    ///
    /// The run ended at the old band's bottom, so the rows past the new one went
    /// with the pane. They are off the display and not in scrollback — the
    /// terminal dropped them on resize rather than evicting them — and the close
    /// redraws them from the canonical frame, which is what `covered_after`
    /// already means.
    ///
    /// Without this the run is still counted as showing rows the pane no longer
    /// has, and `run_start` then reads lower than where the shell's rows end.
    /// That inverts the one ordering the band relies on, and the eviction bounded
    /// by it stops short: the block paints over a shell row the count still
    /// claims, and the next frame to evict "a shell row" banks a volatile one.
    fn clipped_by_resize(&mut self, band: u16, previous: u16) {
        // Derived from where the run sits rather than from the shrink's size, so
        // the partition is preserved by construction: the run occupies
        // `[previous - displayed, previous)`, and clipping keeps the part of it
        // above the new last row. `band` never exceeds `previous` — the caller
        // takes it as `previous.min(height)` — so `surviving` never exceeds
        // `displayed`, and a clamp on the difference would be unreachable.
        let start = (previous as usize).saturating_sub(self.displayed);
        let surviving = (band as usize).saturating_sub(start);
        self.covered_after = self
            .covered_after
            .saturating_add(self.displayed.saturating_sub(surviving));
        self.displayed = surviving;
    }

    /// The band was repainted with the `shown` canonical rows ending the
    /// transcript, out of the `placed` rows there are. Nothing was evicted, so
    /// whatever no longer fits is hidden rather than banked — and it is hidden
    /// ahead of the band now, not behind it.
    fn redrawn_from_tail(&mut self, shown: usize, placed: usize) {
        self.displayed = shown;
        self.covered_after = 0;
        self.covered_before = placed.saturating_sub(self.banked).saturating_sub(shown);
    }

    /// The overlay closed and the restore redrew `displayed` rows into the
    /// band. Whatever did not fit went through `bank_rows`, which counted it,
    /// and the gap is closed either way.
    fn restored(&mut self, displayed: usize) {
        self.displayed = displayed;
        self.covered_before = 0;
        self.covered_after = 0;
    }

    /// A purge emptied scrollback and replayed `replayed` rows, leaving
    /// `on_screen` of them visible.
    ///
    /// `scope` comes from whoever owns the replay. It cannot be derived here: a
    /// bounded replay is compiled from already-truncated history, so its row
    /// count matches the frame's cement count exactly as a complete one does.
    fn reconstructed(&mut self, replayed: usize, scope: ReplayScope, on_screen: usize) {
        self.banked = replayed.saturating_sub(on_screen);
        self.displayed = on_screen;
        self.covered_before = 0;
        self.covered_after = 0;
        self.canonical_prefix = scope == ReplayScope::Complete;
    }

    /// Rows the band above the live block is responsible for: displayed now, or
    /// hidden by an overlay and redrawn into that band when it closes.
    ///
    /// This is what the block's placement reserves. Counting only the displayed
    /// rows would let the block climb to the top of the pane the moment an
    /// overlay covered them, and the close would then have no band to put them
    /// back into.
    fn outstanding(&self) -> usize {
        self.covered_before
            .saturating_add(self.displayed)
            .saturating_add(self.covered_after)
    }

    /// Rows an overlay is hiding, on either side of the band.
    ///
    /// The eviction hazard is exactly these: a row banked from *after* one of them
    /// puts native scrollback out of canonical order, and scrollback is
    /// append-only, so nothing short of a purge takes it back.
    fn hidden(&self) -> usize {
        self.covered_before.saturating_add(self.covered_after)
    }

    /// Rows hidden once a block arriving at `top` has covered what it covers.
    ///
    /// [`Self::hidden`] answers for the coverage that already exists, which is one
    /// frame too late for a preflight: a frame that grows an overlay over band
    /// rows *and* appends cement in the same render creates the coverage and the
    /// eviction together, and a check that asked the old count saw none. This is
    /// [`Self::covered_above`]'s arithmetic without its mutation, so the two
    /// cannot disagree about which rows a block hides.
    fn hidden_after(&self, top: u16, previous_top: u16) -> usize {
        let start = self.run_start(previous_top);
        let remaining = (top as usize).saturating_sub(start).min(self.displayed);
        self.hidden()
            .saturating_add(self.displayed.saturating_sub(remaining))
    }

    /// How much of `canonical` the restore may treat as already in history.
    ///
    /// `None` when scrollback holds a sequence the canonical rows cannot index,
    /// which is a reason to reconstruct rather than restore.
    fn canonical_offset(&self) -> Option<usize> {
        self.canonical_prefix.then_some(self.banked)
    }
}

/// Rows of the shell's own output still on screen, at the top.
///
/// This is the *surviving* count, not where startup happened. Every reader
/// needs the difference: a row is worth scrolling into scrollback only while it
/// still holds the shell's output, and the placement floor may only hold the
/// live block down over rows the shell still occupies. A count of four says
/// nothing on its own about whether those four rows are still there — the append
/// band may have banked them long ago, leaving blanks a filtered overlay left
/// behind. Banking those, or reserving a row for one, is the padding defect this
/// all started from.
///
/// It only ever falls, by three rules. Every scroll of the band takes rows off
/// its top, and the shell's are the topmost. A purge erases the display, so all
/// of them go at once. A shrink drops every row past the new last one, so the
/// shell cannot hold more than the pane has. Overwriting would be a fourth, but
/// the two places that would have — the repaint growing its run upward, and an
/// overlay growing over them — both scroll instead, precisely so the rows reach
/// scrollback rather than being lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ShellRows(u16);

impl ShellRows {
    fn count(self) -> u16 {
        self.0
    }

    /// `rows` left the top of the band.
    fn scrolled(&mut self, rows: u16) {
        self.0 = self.0.saturating_sub(rows);
    }

    /// The pane is `height` rows now. A shrink dropped everything below that.
    fn resized(&mut self, height: u16) {
        self.0 = self.0.min(height);
    }
}

/// The placement a volatile overlay covered, and the transcript it covered.
///
/// `top` is where the live block sat, so closing the overlay can put it back
/// there rather than where the canonical history would place it now. Rows above
/// it were on screen and are redrawn on close; older ones were already in
/// native scrollback, and `cement_rows` is what separates the two.
///
/// Cement can arrive while the overlay is up, and then neither holds: the new
/// rows were never on screen, so nothing redraws them, and `top` describes a
/// transcript shorter than the one being restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Coverage {
    top: u16,
    cement_rows: usize,
}

#[derive(Debug)]
enum FramePlacement {
    Update,
    Restore { banked: usize },
}

impl<B: Backend> FrameDriver<B> {
    pub fn new(backend: B) -> Self {
        Self::with_viewport(backend, Size::new(1, 1), Position::new(0, 0))
    }

    pub fn with_viewport(backend: B, size: Size, cursor: Position) -> Self {
        Self {
            backend,
            emission: EmissionState::default(),
            viewport: InlineViewport::new(size, cursor),
            covered: None,
            placement: TranscriptPlacement::default(),
            shell_rows: ShellRows(cursor.row.min(size.height.max(1).saturating_sub(1))),
        }
    }

    /// The backend this driver renders into (for tests to inspect).
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutable backend access for runtime resize.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Draw an ordinary frame.
    pub fn render(
        &mut self,
        frame: &RenderFrame,
        prev: &RenderFrame,
    ) -> Result<FrameOutcome, B::Error> {
        self.render_with_intent(frame, prev, RenderIntent::Update)
    }

    /// Draw a frame, or say why it cannot be drawn.
    ///
    /// Callers must not pass `RenderIntent::ResizeReflow` here. A reconstruction
    /// replaces native history, so the caller that owns the replay policy issues
    /// it through `render_reflow_with_emission`; a debug assertion checks this
    /// requirement. This method used to promote an ordinary update into a
    /// reconstruction after a resize, making the driver a second reconstruction
    /// owner with a row cap of its own.
    pub fn render_with_intent(
        &mut self,
        frame: &RenderFrame,
        prev: &RenderFrame,
        intent: RenderIntent,
    ) -> Result<FrameOutcome, B::Error> {
        self.render_with_intent_and_prefix(frame, prev, intent, None)
    }

    /// Draw a frame with optional partial-history metadata.
    ///
    /// The metadata supplies the complete row count for overlay coverage and
    /// the first-id row offset for a partial cement append. A partial frame may
    /// open an overlay or filter it while no new cement is appended. Closing an
    /// overlay, or appending cement while one is visible, requires a canonical
    /// frame because overlay repaint indexes the transcript by canonical row.
    ///
    /// The metadata is trusted, so it is checked here rather than absorbed:
    /// a continuation the watermark cannot confirm, or a `canonical_rows` that
    /// does not cover the cement this frame carries, is refused as a
    /// reconstruction. Both would otherwise be silent — dropped rows from an
    /// append-only scrollback, or a coverage record that no restore can anchor
    /// to.
    pub fn render_with_intent_and_prefix(
        &mut self,
        frame: &RenderFrame,
        prev: &RenderFrame,
        intent: RenderIntent,
        partial_history: Option<PartialHistory>,
    ) -> Result<FrameOutcome, B::Error> {
        debug_assert_ne!(
            intent,
            RenderIntent::ResizeReflow,
            "reconstruction is the caller's to issue, through render_reflow_with_emission"
        );
        if intent == RenderIntent::ResizePreview {
            return self
                .render_explicit(frame, &[], None)
                .map(|()| FrameOutcome::Drawn);
        }

        if let Some(partial) = partial_history {
            // `canonical_rows` becomes `Coverage::cement_rows`, which a restore
            // compares against the canonical transcript it is putting back. A
            // total below the rows in this frame describes no transcript at all.
            if partial.canonical_rows < cement_rows(frame)
                || !partial_prefix_matches_first_cement(frame, partial)
                || !partial_prefix_matches_watermark(self.emission, partial)
            {
                return Ok(FrameOutcome::ReconstructionRequired(
                    ReconstructionReason::PartialHistoryMismatch,
                ));
            }
        }
        let plan = plan_scrollback_with_partial(frame, self.emission, partial_history);
        let prev_live = live_lines(prev);
        let next_live = live_lines(frame);
        let previous_overlay = prev_live
            .iter()
            .any(|line| line.region.is_volatile_overlay());
        let next_overlay = next_live
            .iter()
            .any(|line| line.region.is_volatile_overlay());
        if partial_history.is_some()
            && ((previous_overlay && !next_overlay) || (next_overlay && !plan.append.is_empty()))
        {
            return Ok(FrameOutcome::ReconstructionRequired(
                ReconstructionReason::PartialOverlayHistory,
            ));
        }
        // Asked before anything moves — not the emission watermark, not the
        // coverage record, not the viewport — because a caller that reconstructs
        // renders again from the state this frame found.
        let placement = match self.plan_placement(frame, prev, &plan) {
            Ok(placement) => placement,
            Err(reason) => return Ok(FrameOutcome::ReconstructionRequired(reason)),
        };

        // Remember where the transcript sat the moment an overlay first covers
        // it, so closing the overlay can put it back there rather than
        // wherever the canonical history would place it now.
        let covered = self.covered;
        // Keyed on an overlay appearing, not on it growing to fill the
        // viewport: filtering moves the live placement without reconstructing
        // the transcript, so the row to return to is still the one the overlay
        // first covered. Reconstruction is the only thing that invalidates it,
        // and `render_explicit` re-establishes it there.
        let covers = next_overlay;
        if !covers {
            self.covered = None;
        } else if !previous_overlay && !prev_live.is_empty() {
            // Only a surface that covers a frame already on screen has a
            // placement to put back. One that is up from the very first render
            // covered nothing, and the canonical anchor is all there is.
            self.covered = Some(Coverage {
                top: self.viewport.area().y,
                cement_rows: partial_history
                    .map_or_else(|| cement_rows(frame), |partial| partial.canonical_rows),
            });
        }
        // A live surface that filled the viewport can move existing cement into
        // native scrollback even when it was not technically overflowing.
        // Closing such an overlay must restore the transcript from the
        // canonical frame rather than trying to rewind a shorter relative tail
        // over rows that are no longer on screen. Which regions behave that way
        // is `Region::is_volatile_overlay`'s decision, not the driver's.
        // Reflow only on the way back to a shorter tail: opening the surface
        // may legitimately append cement to native scrollback, but must not
        // purge that history.
        if let FramePlacement::Restore { banked } = placement {
            let history = frame
                .lines
                .iter()
                .filter(|line| line.region == Region::Cement)
                .collect::<Vec<_>>();
            let result = self.render_visible_reflow(frame, &history, covered, banked);
            if result.is_ok() {
                self.emission = complete_emission_state(frame);
            }
            return result.map(|()| FrameOutcome::Drawn);
        }
        // Both relative paths emit live rows separated by `NewLine`, outside any
        // scroll region. A live block taller than the viewport therefore scrolls
        // its own head into native scrollback, where the next frame's rewind can
        // never reclaim it and the block is repainted below its own leaked rows.
        // The absolute path clips instead — which is what the geometry already
        // intends (`layout_from_anchor` -> `skip(clipped)`).
        let overflow_fits = frame
            .viewport
            .height
            .checked_sub(self.viewport.area().y)
            .is_some_and(|below| next_live.len() <= below as usize);
        // The relative path rewinds to the previously recorded live top and
        // redraws the block downward from there, so it is only safe when the
        // new block physically fits between that top and the pane bottom. A
        // count-vs-height comparison alone misses this: a block that fills the
        // pane by the numbers can still overflow when the old block was pinned
        // below visible transcript (e.g. a full-height palette opening over a
        // running tool), and every written row then scrolls the previous frame
        // into native scrollback (duplicating the transcript). Clip-and-reanchor
        // via `render_explicit` instead, which restores the transcript in
        // scroll order before placing the block.
        let overflowing = !overflow_fits;
        // An overflowing predecessor was clipped by `render_explicit`, so its
        // logical row count is larger than the rows that physically remain on
        // screen. `render_full` rewinds from that logical count; using it for
        // the next short frame can therefore start below the clipped block and
        // scroll volatile rows into native history. Stay absolute for this one
        // transition, then resume the cheaper relative path once both frames
        // fit.
        let previous_overflowed = prev_live.len() > prev.viewport.height as usize;
        let surgical = plan.append.is_empty()
            && prev_live.len() == next_live.len()
            && !overflowing
            && !previous_overflowed
            && prev.cursor.is_some()
            && frame.cursor.is_some();
        let relative = plan.append.is_empty() && !overflowing && !previous_overflowed;

        if surgical {
            self.transaction(|this| this.render_surgical(frame, prev, prev_live, next_live))?;
        } else if relative {
            self.transaction(|this| this.render_full(frame, prev, &plan))?;
        } else {
            self.render_explicit(frame, &plan.append.iter().collect::<Vec<_>>(), None)?;
        }

        self.emission = plan.next_emission;
        // Only the relative paths leave geometry the viewport has to infer;
        // `render_explicit` placed the block itself through `layout`, and
        // recording over that would forget the placement.
        if relative {
            let cursor = frame.cursor.unwrap_or(CursorTarget {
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
        Ok(FrameOutcome::Drawn)
    }

    pub fn render_reflow_with_emission(
        &mut self,
        frame: &RenderFrame,
        emission: EmissionState,
        scope: ReplayScope,
    ) -> Result<ReflowOutcome, B::Error> {
        // An overlay filling the viewport leaves no band to replay into, so the
        // replay would write nothing and the purge would discard history for
        // nothing. The caller keeps the request and reissues it; the driver has no
        // schedule of its own to leave armed.
        if overlay_fills_viewport(frame) {
            self.render_explicit(frame, &[], None)?;
            return Ok(ReflowOutcome::Deferred);
        }
        let history = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
            .collect::<Vec<_>>();
        self.render_explicit(frame, &history, Some(scope))?;
        self.emission = emission;
        Ok(ReflowOutcome::Reconstructed)
    }

    /// Decide placement before output or state changes. A restore carries the
    /// canonical offset it needs; otherwise the caller must reconstruct.
    fn plan_placement(
        &self,
        frame: &RenderFrame,
        prev: &RenderFrame,
        plan: &ScrollbackPlan,
    ) -> Result<FramePlacement, ReconstructionReason> {
        let offset = self.placement.canonical_offset();
        let next_live = live_lines(frame);
        let prev_live = live_lines(prev);
        // Cement arriving under an overlay that hides rows. The repaint that keeps
        // the append in canonical order places `canonical[banked..]`, which needs
        // the offset; without it the alternatives are to evict past a hidden row
        // or to freeze the band and lose the notice until the close. Neither is
        // acceptable, and only the caller may replace history.
        //
        // The coverage asked about is the coverage *this frame leaves*, not the
        // coverage it found. One frame can grow the overlay over band rows and
        // append cement at once — a filtered palette widening while a tool receipt
        // cements is exactly that — and then it creates the hidden row and banks
        // past it in the same render. Asking `hidden()` saw nothing and drew it.
        if offset.is_none()
            && !plan.append.is_empty()
            && overlay_is_restored_on_close(next_live)
            && self.hidden_after_placing(frame, next_live, plan) > 0
        {
            return Err(ReconstructionReason::CoveredAppendWithoutOffset);
        }
        // An overlay closing. The restore has to know which of the rows it owes
        // are already in scrollback; with no offset it cannot, and redrawing them
        // shows them twice.
        if overlay_is_restored_on_close(prev_live)
            && !overlay_is_restored_on_close(next_live)
            && frame.lines.iter().any(|line| line.region == Region::Cement)
        {
            return offset
                .map(|banked| FramePlacement::Restore { banked })
                .ok_or(ReconstructionReason::OverlayCloseWithoutOffset);
        }
        Ok(FramePlacement::Update)
    }

    /// What this frame puts above the live block: the shell's surviving rows, the
    /// transcript rows the band owes, and the rows about to be placed into it.
    ///
    /// One owner, because the preflight has to agree with the layout about it.
    fn rows_above(&self, height: u16, placed: usize) -> usize {
        self.shell_rows.count().min(height) as usize + self.placement.outstanding() + placed
    }

    /// Rows this frame will leave hidden, taken before it is drawn.
    ///
    /// The live top is predicted rather than estimated: this is the same
    /// expression `render_explicit` uses, which is the path an appending frame
    /// takes, so the answer is where the block actually lands and not a bound on
    /// it. A bound would be wrong in the direction that matters — a block placed
    /// lower hides *more* rows, so the highest possible top under-counts exactly
    /// the case this exists to catch.
    fn hidden_after_placing(
        &self,
        frame: &RenderFrame,
        next_live: &[RenderLine],
        plan: &ScrollbackPlan,
    ) -> usize {
        let height = frame.viewport.height.max(1);
        let top = live_top(
            height,
            next_live.len(),
            self.rows_above(height, plan.append.len()),
        );
        self.placement.hidden_after(top, self.viewport.area().y)
    }

    /// Scroll `rows` into native scrollback, a screenful at a time.
    ///
    /// Each chunk is written at the top of the viewport and then scrolled out
    /// by exactly as many rows as were written, so the only rows this evicts
    /// are ones it just wrote. Scrolling a cleared screen instead banks one
    /// blank per viewport row, and scrolling an uncleared one banks whatever
    /// volatile rows were on it.
    ///
    /// The caller repaints the viewport afterwards; this leaves it scrolled.
    ///
    /// The accounting is the caller's: a purge states its whole replay at once
    /// through `reconstructed`, so it writes with this and adds nothing, while
    /// every other caller extends what is already banked and uses `bank_rows`.
    fn write_rows_into_history(
        &mut self,
        rows: &[&RenderLine],
        viewport: Size,
    ) -> Result<(), B::Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let height = viewport.height.max(1);
        self.backend.command(TerminalCommand::SetScrollRegion {
            top: 0,
            bottom: height,
        })?;
        for chunk in rows.chunks(height as usize) {
            for (offset, line) in chunk.iter().enumerate() {
                self.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: capped_u16(offset),
                })?;
                // Each row is written over whatever the frame being replaced
                // left there. A cement row shorter than the row beneath it
                // keeps that row's tail, and the flush banks the pair as one
                // line — a volatile row reaching scrollback inside a cement one.
                self.backend
                    .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
                self.backend.write(line)?;
            }
            self.backend.command(TerminalCommand::MoveTo {
                column: 0,
                row: height.saturating_sub(1),
            })?;
            for _ in 0..chunk.len() {
                self.backend.command(TerminalCommand::NewLine)?;
            }
        }
        self.shell_rows.scrolled(capped_u16(rows.len()));
        self.backend.command(TerminalCommand::ResetScrollRegion)
    }

    /// `write_rows_into_history`, for rows that extend what is already banked.
    fn bank_rows(&mut self, rows: &[&RenderLine], viewport: Size) -> Result<(), B::Error> {
        self.write_rows_into_history(rows, viewport)?;
        self.placement.banked_directly(rows.len());
        Ok(())
    }

    /// Restore the transcript after an overlay closes. Already-banked rows are
    /// skipped; covered rows that no longer fit are banked before repainting.
    fn render_visible_reflow(
        &mut self,
        frame: &RenderFrame,
        history: &[&RenderLine],
        covered: Option<Coverage>,
        already_banked: usize,
    ) -> Result<(), B::Error> {
        let live = live_lines(frame);
        let old_area = self.viewport.area();
        self.shell_rows.resized(frame.viewport.height.max(1));
        // The recorded placement describes only the transcript it was taken
        // over. Cement that arrived while the overlay was up makes that
        // transcript shorter than the one being restored, and returning the
        // block to that row would leave no space for the rows added since.
        let anchor = covered
            .filter(|coverage| coverage.cement_rows == history.len())
            .map(|coverage| coverage.top);
        // Rows this restore is responsible for: the transcript minus whatever
        // native scrollback already holds.
        //
        // The driver counts that rather than inferring it. `Coverage` and
        // `old_area.y` were both proxies and both wrong once cement is banked
        // through the band above an overlay, which puts a row in history while
        // the canonical frame still carries it — redrawing it then shows it
        // twice. `None` means scrollback holds a sequence these rows cannot
        // index, so none of them can be treated as already there.
        let already_banked = already_banked.min(history.len());
        let placeable = &history[already_banked..];
        // Anchored on what is actually placed, not on the whole transcript:
        // reserving rows for cement that is already in history leaves a blank
        // band above the restored rows.
        let clipped = self.viewport.layout_with_cement_rows(
            frame.viewport,
            live.len(),
            placeable.len(),
            anchor,
            self.shell_rows.count(),
        );
        let area = self.viewport.area();
        // The band has to hold the transcript rows this restore owes and
        // whatever the shell still occupies above them. When it cannot hold
        // both, the shell's rows go first: they are the topmost, so a
        // transcript row banked ahead of one would put native scrollback out of
        // order, and they cannot be painted over because nothing redraws them.
        //
        // The rest of the transcript was covered and has no other way back —
        // the exemption that stops those rows being evicted on the way up is
        // what makes this restore responsible for them — so it is banked rather
        // than dropped. That only happens once the band is wholly transcript,
        // which is what lets `bank_rows` below write over its top rows.
        let shown = placeable.len().min(area.y as usize);
        let spare = capped_u16(area.y as usize - shown);
        let shell_evicted = self.shell_rows.count().min(area.y).saturating_sub(spare);
        let banked_now = placeable.len() - shown;
        let overflowed = placeable[..banked_now].to_vec();
        let visible_history = placeable[banked_now..].iter();
        // The restore decides the band's contents outright: what it draws is
        // displayed, and `bank_rows` below counts what did not fit. Everything
        // the overlay covered is back in one of the two.
        self.placement.restored(shown);
        let history_top = spare;
        let clear_top = old_area.y.min(area.y).min(history_top);
        let clear_bottom = frame.viewport.height.max(1);

        self.transaction(|this| {
            // Before the repaint: banking scrolls the viewport, so anything
            // drawn first would be carried into history with it. The shell's
            // rows go before that, in scroll order, so they reach history ahead
            // of the transcript rows that displaced them.
            if shell_evicted > 0 && area.y > 0 {
                let scroll_bottom = physical_scroll_bottom(area.y, frame.viewport.height);
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: scroll_bottom,
                })?;
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: scroll_bottom.saturating_sub(1),
                })?;
                for _ in 0..shell_evicted {
                    this.backend.command(TerminalCommand::NewLine)?;
                }
                this.backend.command(TerminalCommand::ResetScrollRegion)?;
                this.shell_rows.scrolled(shell_evicted);
            }
            this.bank_rows(&overflowed, frame.viewport)?;
            for row in clear_top..clear_bottom {
                this.backend
                    .command(TerminalCommand::MoveTo { column: 0, row })?;
                this.backend
                    .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
            }

            for (offset, line) in visible_history.enumerate() {
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: history_top.saturating_add(capped_u16(offset)),
                })?;
                this.backend.write(line)?;
            }

            for (offset, line) in live.iter().skip(clipped).enumerate() {
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: area.y.saturating_add(capped_u16(offset)),
                })?;
                this.backend.write(line)?;
            }
            this.park_absolute(frame, live.len(), clipped)
        })
    }

    fn render_explicit(
        &mut self,
        frame: &RenderFrame,
        history: &[&RenderLine],
        // `Some` purges, and says whether the replay is the whole transcript.
        // Carried with the operation rather than stored on the driver: a scope
        // left over from an earlier reconstruction describes rows this one just
        // replaced, and a full rebuild would keep reporting itself bounded.
        purge: Option<ReplayScope>,
    ) -> Result<(), B::Error> {
        let live = live_lines(frame);
        let old_area = self.viewport.area();
        let height = frame.viewport.height.max(1);
        self.shell_rows.resized(height);
        // The old live top can sit below the pane after a shrink, and a scroll
        // region whose bottom reaches past the last row is refused outright —
        // which leaves the `NewLine`s below scrolling the whole screen instead of
        // the band, banking whatever happens to be on it.
        let old_band = old_area.y.min(height);
        self.placement.clipped_by_resize(old_band, old_area.y);
        let purging = purge.is_some();
        let mut clipped = if purging {
            self.viewport
                .layout_after_purge(frame.viewport, live.len(), history.len())
        } else {
            // What this frame leaves above the live block: the shell's
            // surviving rows, the transcript rows the band owes, and the rows
            // about to be placed into it. `layout_from_anchor` clamps to what
            // the pane holds, and whatever does not fit is evicted below.
            self.viewport.layout(
                frame.viewport,
                live.len(),
                self.rows_above(height, history.len()),
            )
        };
        let mut area = self.viewport.area();
        let restored_when_it_closes = overlay_is_restored_on_close(live);
        // Cement arriving while an overlay is up does not scroll through the
        // band. The rows the overlay hides sit between what scrollback already
        // holds and anything appended now, so an eviction after such an append
        // banks a row out of canonical order — and scrollback is append-only,
        // so only a purge could take it back. Repaint the band with the
        // canonical rows that fit instead: it evicts nothing, and the newest
        // cement is still on screen as it arrives, which is what a durable
        // notice landing mid-turn depends on.
        // A bounded replay has no canonical offset. The preflight permits its
        // append scroll only when no covered row would be skipped; otherwise
        // the coordinator must reconstruct.
        let overlay_repaint = restored_when_it_closes
            && !purging
            && !history.is_empty()
            && self.placement.canonical_offset().is_some();
        let banded: &[&RenderLine] = if overlay_repaint { &[] } else { history };
        // Where the displayed run begins on screen, taken before this frame
        // moves anything: it ends below the previous live top, so this is the
        // boundary between the band rows the transcript owns and the ones it
        // never wrote — the shell's output at startup, or blanks.
        let run_start = capped_u16(self.placement.run_start(old_band));
        // An overlay must not evict the transcript it covers, because the close
        // redraws those rows. The shell's own rows are not the transcript and
        // nothing redraws them, so letting the sweep below erase them loses
        // them outright. Scroll the ones the block is about to cover into
        // scrollback instead. `run_start` bounds it for the same reason it
        // bounds the lift: it should never bind, and it is what stops an
        // over-stated `shell_rows` reaching a transcript row.
        //
        // Nothing downstream needs `run_start` adjusted for this scroll:
        // `shell_covered` is bounded by `run_start`, so a frame that scrolls
        // any shell row is one whose block arrives above where the run starts.
        // The run is then wholly covered and the repaint's own bound is
        // `area.y`, neither of which `run_start` can reach past.
        let shell_covered = if restored_when_it_closes && !purging {
            self.shell_rows
                .count()
                .min(run_start)
                .saturating_sub(area.y)
        } else {
            0
        };
        // A palette close can shrink the live region by several rows while a
        // model-change event adds only one or two cement rows. The ordinary
        // anchor reserves that entire vacated band, producing visible blanks
        // between the durable event and the composer. Fill the new cement at
        // the old live top, then place the remaining live rows immediately
        // after it; no native history is replayed or discarded.
        let inline_rows = if purging {
            0
        } else {
            cement_inline_rows(banded.len(), area.y, old_band)
        };
        let compact_top = old_band.saturating_add(capped_u16(inline_rows));
        if inline_rows > 0 && compact_top < area.y {
            clipped =
                self.viewport
                    .reclaim_vacated_live_rows(frame.viewport, live.len(), compact_top);
            area = self.viewport.area();
        }
        // Reconstruction replaces the placement the record described. An
        // overlay that is still up goes on to cover this new one, so the record
        // is re-established rather than dropped: a palette filtered below the
        // viewport reconstructs here and then grows back over the result.
        if let Some(scope) = purge {
            // `ClearVisibleAndScrollback` erases the display as well as the
            // scrollback, so the shell's own rows are gone with everything else.
            // Leaving the count standing makes every later reader — the repaint's
            // lift, an overlay growing over the top of the band — scroll rows it
            // believes hold the shell's output, and they hold blanks.
            self.shell_rows = ShellRows::default();
            // Scrollback was emptied and this sequence replayed into it. When
            // it is the whole transcript the prefix relationship holds again;
            // when a caller bounded it, no canonical offset describes what the
            // terminal now holds.
            self.placement.reconstructed(
                history.len(),
                scope,
                area.y.min(capped_u16(history.len())) as usize,
            );
            self.covered = live
                .iter()
                .any(|line| line.region.is_volatile_overlay())
                .then(|| Coverage {
                    top: area.y,
                    cement_rows: cement_rows(frame),
                });
        }

        self.transaction(|this| {
            if purging {
                this.backend
                    .command(TerminalCommand::ClearVisibleAndScrollback)?;
            }

            if !purging && !banded.is_empty() {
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

            // Shrink repair: when the live block grew, the region shrank and
            // the rows [area.y, old_area.y) still display un-evicted cement
            // that the live write and clear sweep below would clobber —
            // a transcript hole, since those rows never reach scrollback.
            // Scroll the *old* region up by the overlap first, so they are
            // evicted in scroll order before anything overwrites them.
            //
            // An overlay is the exception: closing it redraws those rows from
            // the canonical frame (`render_visible_reflow`), so evicting them
            // here is not the transcript leaving the screen but a copy of it
            // being kept — and the restore then draws a second, one per
            // open/close cycle.
            let shrink_rows = if purging || restored_when_it_closes {
                0
            } else {
                old_band.saturating_sub(area.y)
            };
            if shell_covered > 0 && old_band > 0 {
                let scroll_bottom = physical_scroll_bottom(old_band, frame.viewport.height);
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: scroll_bottom,
                })?;
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: scroll_bottom.saturating_sub(1),
                })?;
                for _ in 0..shell_covered {
                    this.backend.command(TerminalCommand::NewLine)?;
                }
                this.backend.command(TerminalCommand::ResetScrollRegion)?;
                this.shell_rows.scrolled(shell_covered);
            }
            if restored_when_it_closes && !purging {
                // The block took rows the shrink repair is exempt from
                // evicting. They are covered: off the display, out of
                // scrollback, and redrawn from the canonical frame at the
                // close.
                this.placement.covered_above(area.y, old_band);
            }
            if shrink_rows > 0 && old_band > 0 {
                let scroll_bottom = physical_scroll_bottom(old_band, frame.viewport.height);
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: scroll_bottom,
                })?;
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: scroll_bottom.saturating_sub(1),
                })?;
                for _ in 0..shrink_rows {
                    this.backend.command(TerminalCommand::NewLine)?;
                }
                this.backend.command(TerminalCommand::ResetScrollRegion)?;
                this.shell_rows.scrolled(shrink_rows);
                this.placement
                    .scrolled_without_writing(shrink_rows, old_band);
            }

            // Growth repair: when the live block shrank, the region absorbed
            // the just-cleared old live rows. Write the head of the append
            // into that vacated band in place (no scroll) so no eviction can
            // emit blank rows, and only scroll for the remaining lines, whose
            // evictions are genuine cement in scroll order.
            for (index, line) in banded.iter().take(inline_rows).enumerate() {
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: old_band.saturating_add(capped_u16(index)),
                })?;
                this.backend.write(line)?;
            }
            this.placement.placed_inline(inline_rows);
            let scrolled = &banded[inline_rows..];

            // A live block filling the viewport leaves no band above it to
            // scroll cement through, but the watermark advances regardless, so
            // skipping the emission loses those rows for good. Scroll them
            // through the whole viewport instead and flush the tail past row
            // zero, then let the live write below repaint over the blanks.
            // An overlay never reaches here: `banded` is empty whenever one is
            // up and there is cement to place, so its rows go to the repaint
            // below instead.
            //
            // A reconstruction has the same problem and no watermark to blame:
            // it emptied native scrollback itself, so a replay it cannot place
            // is a replay nothing will emit again. `reconstructed` above has
            // already counted these rows as banked, which is what they become.
            if !scrolled.is_empty() && area.y == 0 {
                if purging {
                    this.write_rows_into_history(scrolled, frame.viewport)?;
                } else {
                    this.bank_rows(scrolled, frame.viewport)?;
                }
            }

            if !scrolled.is_empty() && area.y > 0 {
                let scroll_bottom = physical_scroll_bottom(area.y, frame.viewport.height);
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: scroll_bottom,
                })?;
                let start_row = if purging && scrolled.len() < area.y as usize {
                    area.y.saturating_sub(capped_u16(scrolled.len()))
                } else if purging {
                    0
                } else {
                    area.y.saturating_sub(1)
                };
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: start_row,
                })?;
                if area.y == 1 && frame.viewport.height > 1 {
                    for (index, line) in scrolled.iter().enumerate() {
                        if index > 0 || !purging {
                            this.backend.command(TerminalCommand::MoveTo {
                                column: 0,
                                row: scroll_bottom.saturating_sub(1),
                            })?;
                            this.backend.command(TerminalCommand::NewLine)?;
                        }
                        this.backend
                            .command(TerminalCommand::MoveTo { column: 0, row: 0 })?;
                        this.backend
                            .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
                        this.backend.write(line)?;
                    }
                } else {
                    for (index, line) in scrolled.iter().enumerate() {
                        if index > 0 || !purging {
                            this.backend.command(TerminalCommand::NewLine)?;
                        }
                        this.backend.write(line)?;
                    }
                }
                if !purging {
                    // One `NewLine` per row written, each evicting the top row
                    // of the band. Only the rows the transcript occupied there
                    // are banked; a scroll that reaches no further than the
                    // rows above it — a startup shell floor's — banks nothing.
                    this.shell_rows.scrolled(capped_u16(scrolled.len()));
                    this.placement.appended_through_band(scrolled.len(), area.y);
                }
            }
            this.backend.command(TerminalCommand::ResetScrollRegion)?;

            let (clear_top, clear_bottom) = if purging {
                (area.y, area.y.saturating_add(area.height))
            } else if !banded.is_empty() {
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

            if overlay_repaint {
                let canonical = cement_lines(frame);
                let banked = this.placement.banked;
                let shown = (area.y as usize).min(canonical.len().saturating_sub(banked));
                let top = area.y.saturating_sub(capped_u16(shown));
                // Rows the run is about to take that hold the shell's own
                // startup output. Scroll those out rather than paint over
                // them: that is what the append path does with them, and
                // evicting a row that is not transcript cannot put one out of
                // canonical order.
                //
                // `shell_rows` is the bound that decides this: "above the
                // run" is not the same as "the shell's", because filtering an
                // overlay leaves blank rows above the run too, and banking
                // those is the padding defect this plan started from.
                //
                // `run_start` is kept as a second bound rather than trusted as
                // the first. The shell's rows always sit above the transcript's,
                // so it should never bind — but if `shell_rows` ever over-states
                // what is left, this is what keeps the mistake to banking a
                // blank row instead of banking a transcript row out of
                // canonical order, which is the failure this whole section
                // exists to prevent.
                let lift = this
                    .shell_rows
                    .count()
                    .min(run_start)
                    .min(area.y)
                    .saturating_sub(top);
                if lift > 0 && area.y > 0 {
                    let scroll_bottom = physical_scroll_bottom(area.y, frame.viewport.height);
                    this.backend.command(TerminalCommand::SetScrollRegion {
                        top: 0,
                        bottom: scroll_bottom,
                    })?;
                    this.backend.command(TerminalCommand::MoveTo {
                        column: 0,
                        row: scroll_bottom.saturating_sub(1),
                    })?;
                    for _ in 0..lift {
                        this.backend.command(TerminalCommand::NewLine)?;
                    }
                    this.backend.command(TerminalCommand::ResetScrollRegion)?;
                    this.shell_rows.scrolled(lift);
                }
                // The other direction: the run now starts lower than it did,
                // and the rows it vacates are stale transcript nothing else
                // sweeps, because the band is not bottom-aligned while an
                // overlay is up.
                for row in run_start.min(top)..top {
                    this.backend
                        .command(TerminalCommand::MoveTo { column: 0, row })?;
                    this.backend
                        .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
                }
                for (offset, line) in canonical[canonical.len() - shown..].iter().enumerate() {
                    this.backend.command(TerminalCommand::MoveTo {
                        column: 0,
                        row: top.saturating_add(capped_u16(offset)),
                    })?;
                    this.backend
                        .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
                    this.backend.write(line)?;
                }
                this.placement.redrawn_from_tail(shown, canonical.len());
            }

            for (row_offset, line) in live.iter().skip(clipped).enumerate() {
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: area.y.saturating_add(capped_u16(row_offset)),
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
            // Best-effort cleanup: `result` is the failure being returned, and
            // a terminal that will not take a reset cannot be repaired here.
            // Logged rather than dropped so a mangled scroll region after a
            // render failure has a cause in the log instead of only a symptom.
            if let Err(error) = self.backend.command(TerminalCommand::ResetScrollRegion) {
                tracing::warn!(
                    ?error,
                    "could not reset the scroll region after a failed frame"
                );
            }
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
                Position::new(
                    cursor.column,
                    area.y.saturating_add(capped_u16(visible_row)),
                )
            },
        );
        let position = Rect::new(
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
        plan: &ScrollbackPlan,
    ) -> Result<(), B::Error> {
        // Precondition: the body fits the viewport. This path advances with
        // `NewLine` outside any scroll region, so an over-tall body would scroll
        // its own head into scrollback irrecoverably; the dispatch routes those
        // frames to `render_explicit`, which clips.
        debug_assert!(
            plan.append.len() + plan.live_tail.len() <= frame.viewport.height as usize,
            "render_full received a body taller than the viewport"
        );
        // 1. Rewind to the top of the live body (distance derived from `prev`'s
        //    caret, mirroring legacy repaint_full).
        let rewind = live_top_to_caret(prev);
        self.backend.command(TerminalCommand::MoveToColumn(0))?;
        if rewind > 0 {
            self.backend.command(TerminalCommand::MoveUp(rewind))?;
        }

        // 2. Emit the body in terminal order (new cement then live tail): one
        //    structured line per row, advancing between rows — never after the
        //    final row, so the terminal cursor rests on the last body row.
        //
        //    Each row is erased individually rather than the whole screen below
        //    the rewind being erased in one `ClearMode::FromCursorDown`. An
        //    erase that covers the *entire* display — this rewind lands on row
        //    zero whenever the live block fills the viewport, which a long
        //    streamed answer does — is not a discard in an xterm-family
        //    terminal: tmux and its relatives move those rows into native
        //    scrollback first, so every repaint of a full-height block appended
        //    another copy of it to the transcript. Erasing a line never touches
        //    scrollback, at the cost of one `CSI 2 K` per row.
        let body: Vec<&RenderLine> = plan.append.iter().chain(plan.live_tail.iter()).collect();
        for (idx, line) in body.iter().enumerate() {
            if idx > 0 {
                self.backend.command(TerminalCommand::NewLine)?;
            }
            self.backend
                .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
            self.backend.write(line)?;
        }

        // 3. A taller predecessor leaves rows below the new body that the
        //    display-wide erase used to take. Walk down over exactly those rows
        //    and erase each, then step back so the caret park below is measured
        //    from the last body row. The walk cannot scroll: every row it steps
        //    onto is one the previous block already occupied on screen.
        let stale = stale_rows_below(self.viewport.area(), frame.viewport, prev, body.len());
        for _ in 0..stale {
            self.backend.command(TerminalCommand::NewLine)?;
            self.backend
                .command(TerminalCommand::Clear(ClearMode::CurrentLine))?;
        }
        if stale > 0 {
            self.backend.command(TerminalCommand::MoveUp(stale))?;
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
                .command(TerminalCommand::MoveUp(capped_u16(rewind)))?;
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

/// Whether these live rows hold an overlay whose covered cement is redrawn
/// from the canonical frame when it closes.
///
/// Such an overlay must not evict those rows on the way up: they would then sit
/// in native history *and* in the redraw, one copy per open/close. The open and
/// close sides must agree — an overlay exempted from eviction but not restored
/// loses the rows instead — so both ask this.
/// Cement rows in a frame — the whole canonical transcript, not the part a
/// given render is about to emit.
fn cement_rows(frame: &RenderFrame) -> usize {
    frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement)
        .count()
}

/// The whole canonical transcript this frame carries, in order.
fn cement_lines(frame: &RenderFrame) -> Vec<&RenderLine> {
    frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement)
        .collect()
}

fn overlay_is_restored_on_close(live: &[RenderLine]) -> bool {
    live.iter().any(|line| line.region.is_volatile_overlay())
}

/// Whether a volatile overlay occupies the whole viewport, leaving no rows
/// above the live block for a reconstructed transcript to be replayed into.
///
/// A caller that owns the replay checks this before preparing one: a reflow
/// issued while it holds is deferred, and the work of formatting the history
/// would be discarded.
pub fn overlay_fills_viewport(frame: &RenderFrame) -> bool {
    let live = live_lines(frame);
    live.len() >= frame.viewport.height.max(1) as usize
        && live.iter().any(|line| line.region.is_volatile_overlay())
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

/// Rows a taller predecessor still occupies below a shorter new body.
///
/// The count comes from the previous frame; the pane bounds it. A frame that
/// reaches the bound has not been reproduced — the relative path already
/// refuses a predecessor that overflowed — and no test drives it. It is kept
/// because the row walk advances with `NewLine`: one step past the last row the
/// pane has scrolls the block's own head into native scrollback, which no later
/// frame can reclaim.
fn stale_rows_below(area: Rect, viewport: Size, prev: &RenderFrame, body_rows: usize) -> u16 {
    let below = viewport
        .height
        .saturating_sub(area.y)
        .saturating_sub(capped_u16(body_rows));
    capped_u16(live_count(prev).saturating_sub(body_rows)).min(below)
}

fn live_top_to_caret(frame: &RenderFrame) -> u16 {
    frame
        .cursor
        .map(|cursor| {
            capped_u16(
                live_count(frame)
                    .saturating_sub(1)
                    .saturating_sub(cursor.rows_up as usize),
            )
        })
        .unwrap_or_else(|| capped_u16(live_count(frame).saturating_sub(1)))
}

/// Number of leading append rows that can be written into the vacated band
/// `[old_area_y, area_y)` in place — no region scroll — because the live
/// block shrank this frame and freed those rows.
///
/// The scroll-region append loop performs one region scroll per written line,
/// evicting one region-top row into scrollback each time. A scroll is only
/// correct when the transcript genuinely outgrew the visible cement area:
/// the evicted row must be the oldest un-emitted cement row. When the region
/// *grew* (`area_y > old_area_y`), the rows it absorbed are the just-cleared
/// old live rows — evicting them would leak blank rows into scrollback (and
/// prematurely evict genuine cement that should have stayed visible). Writing
/// the head of the append into the vacated band instead keeps the transcript
/// contiguous: region rows `[0, area_y)` end up holding exactly the last
/// `area_y` transcript rows.
///
/// Returns 0 when the region did not grow (steady state, live block pinned
/// or growing), where every scroll evicts genuine cement and the plain
/// append loop is already correct.
fn cement_inline_rows(history_len: usize, area_y: u16, old_area_y: u16) -> usize {
    history_len.min(area_y.saturating_sub(old_area_y) as usize)
}
#[cfg(test)]
mod tests {
    use super::FrameDriver;
    use crate::backend::{Backend, ClearMode, TerminalCommand, test::TestBackend};
    use crate::frame::{CementPrefix, EmissionState, PartialHistory, complete_emission_state};
    use crate::geometry::{Position, Size};
    use crate::render::{
        CursorTarget, FrameOutcome, ReconstructionReason, ReflowOutcome, Region, RenderFrame,
        RenderIntent, RenderLine, ReplayScope,
    };
    use crate::term::VirtualTerminal;

    // The repaint grows the transcript's run upward into band rows the
    // transcript never wrote — the shell's own output at startup. Those rows
    // are scrolled out, not painted over: that is what the append path does
    // with them, and evicting a row that is not transcript cannot put one out
    // of canonical order. Painting over them simply loses them.
    #[test]
    fn an_overlay_repaint_scrolls_shell_rows_out_rather_than_painting_over_them() {
        let size = Size::new(40, 12);
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("shell{row}")))
                .unwrap();
        }
        // The driver is told where the shell left its cursor; the model has to
        // agree, or the first relative repaint writes from the wrong row.
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 4 })
            .unwrap();
        let mut driver = FrameDriver::with_viewport(terminal, size, Position::new(0, 4));
        // Four shell rows, four transcript rows and a four-row block fill the
        // twelve-row pane exactly, so the fifth transcript row is the first one
        // whose run has nowhere to grow but into the shell's rows. With a band
        // to spare the block descends instead and nothing is evicted, which
        // would leave this test passing for the wrong reason.
        let idle = transcript_frame(size, 4, &["composer"], false);
        let overlay = transcript_frame(size, 4, &["p1", "p2", "p3", "p4"], true);
        let appended = transcript_frame(size, 5, &["p1", "p2", "p3", "p4"], true);

        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&overlay, &idle).unwrap().expect_drawn();
        driver.render(&appended, &overlay).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0"],
            "the row the transcript needed went to scrollback, as a scroll would have put it"
        );
        assert_eq!(
            screen,
            [
                "shell1", "shell2", "shell3", "c01", "c02", "c03", "c04", "c05", "p1", "p2", "p3",
                "p4"
            ],
            "the rest of the shell's output is still on screen"
        );
        assert_placement_matches_terminal(&driver, &appended, "a repaint over shell output");
    }

    // The repaint places `canonical[banked..]`, so it needs `banked` to index the
    // canonical rows, and after a bounded replay it does not. Where the overlay
    // hides nothing the ordinary scroll is still safe — it evicts only rows the
    // band itself holds, in order — so the frame is drawn rather than refused.
    // The refusal is for the case below, where a hidden row sits between what
    // scrollback holds and what the append would bank.
    #[test]
    fn an_overlay_hiding_nothing_still_scrolls_with_no_offset() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let canonical = accounting_frame(size, 1, 10, 3, false);
        let replayed = accounting_frame(size, 7, 10, 3, false);

        driver
            .render_reflow_with_emission(
                &replayed,
                complete_emission_state(&canonical),
                ReplayScope::Bounded,
            )
            .unwrap();
        assert!(driver.placement.canonical_offset().is_none());

        let overlay = transcript_frame(size, 10, &["p1"], true);
        let appended = transcript_frame(size, 11, &["p1"], true);
        driver.render(&overlay, &replayed).unwrap().expect_drawn();
        assert_eq!(driver.placement.hidden(), 0);
        driver.render(&appended, &overlay).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, ["c07"]);
        assert_eq!(
            screen,
            ["c08", "c09", "c10", "c11", "p1", ""],
            "the row that just arrived is on screen while the overlay is open"
        );

        let closed = transcript_frame(size, 11, &["composer"], false);
        assert_eq!(
            driver.render(&closed, &appended).unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::OverlayCloseWithoutOffset),
            "the close still cannot tell which owed rows scrollback holds"
        );
        driver
            .render_reflow_with_emission(
                &closed,
                complete_emission_state(&closed),
                ReplayScope::Complete,
            )
            .unwrap();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03", "c04", "c05", "c06"],
            "the caller's rebuild replaced the bounded rows with canonical ones"
        );
        assert_eq!(
            screen,
            ["c07", "c08", "c09", "c10", "c11", "composer"],
            "and every canonical row is on screen once"
        );
        assert_placement_matches_terminal(&driver, &closed, "after the rebuild");
    }

    // One frame that both grows the overlay over band rows and appends cement.
    // The coverage and the eviction are created together, so a preflight that
    // asked what was *already* hidden saw nothing and drew it: `c10` left the
    // display without reaching scrollback while `c11` was banked behind `c09`,
    // putting native history out of canonical order permanently.
    #[test]
    fn a_frame_that_covers_and_appends_at_once_is_refused_before_any_output() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let canonical = accounting_frame(size, 1, 10, 1, false);
        let replayed = accounting_frame(size, 8, 10, 1, false);
        driver
            .render_reflow_with_emission(
                &replayed,
                complete_emission_state(&canonical),
                ReplayScope::Bounded,
            )
            .unwrap();
        assert!(driver.placement.canonical_offset().is_none());
        assert_eq!(
            driver.placement.hidden(),
            0,
            "nothing is hidden yet: the frame under test is what hides a row"
        );

        // Four palette rows where there was one live row, and three fresh cement
        // rows, in one render.
        let combined = transcript_frame(size, 13, &["p1", "p2", "p3", "p4"], true);
        let before = terminal_state(&driver);
        let emission = driver.emission;
        assert_eq!(
            driver.render(&combined, &replayed).unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::CoveredAppendWithoutOffset)
        );
        assert_eq!(
            terminal_state(&driver),
            before,
            "the refusal came before any output"
        );
        assert_eq!(
            driver.emission, emission,
            "the refused frame advanced the emission watermark"
        );

        driver
            .render_reflow_with_emission(
                &combined,
                complete_emission_state(&combined),
                ReplayScope::Complete,
            )
            .unwrap();
        let (history, screen) = terminal_state(&driver);
        let seen: Vec<&String> = history.iter().chain(screen.iter()).collect();
        for id in 1..=13u64 {
            let row = format!("c{id:02}");
            assert_eq!(
                seen.iter().filter(|seen| ***seen == row).count(),
                1,
                "c{id:02} was lost or duplicated by the caller's replay: {seen:?}"
            );
        }
        assert!(
            history
                .iter()
                .zip(history.iter().skip(1))
                .all(|(a, b)| a < b),
            "the replayed rows reached scrollback out of order: {history:?}"
        );
    }

    // The hazard itself: cement arrives while an overlay hides rows and no offset
    // describes what scrollback holds. Banking the new row would put it past a
    // hidden one, and scrollback is append-only, so only a purge could take it
    // back — which is not the driver's to issue. It refuses instead, before any
    // output, and the caller replaces history.
    #[test]
    fn a_covered_append_with_no_offset_is_refused_before_any_output() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let canonical = accounting_frame(size, 1, 10, 1, false);
        let replayed = accounting_frame(size, 8, 10, 1, false);

        driver
            .render_reflow_with_emission(
                &replayed,
                complete_emission_state(&canonical),
                ReplayScope::Bounded,
            )
            .unwrap();
        assert!(driver.placement.canonical_offset().is_none());

        // Four palette rows over a six-row pane, so the overlay grew over rows the
        // band was showing and the close owes them back.
        let overlay = transcript_frame(size, 10, &["p1", "p2", "p3", "p4"], true);
        driver.render(&overlay, &replayed).unwrap().expect_drawn();
        assert!(
            driver.placement.hidden() > 0,
            "the overlay must hide a row for this to be the hazardous case"
        );

        let before = terminal_state(&driver);
        let emission = driver.emission;
        let placement = driver.placement;
        let area = driver.viewport.area();
        let appended = transcript_frame(size, 11, &["p1", "p2", "p3", "p4"], true);
        assert_eq!(
            driver.render(&appended, &overlay).unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::CoveredAppendWithoutOffset)
        );
        assert_eq!(
            terminal_state(&driver),
            before,
            "the refusal came before any output"
        );
        // Nor did it record any of the frame as done. A watermark advanced here
        // says the appended rows are in scrollback; a caller that reconstructs
        // overwrites it and never notices, and one that renders again skips them.
        assert_eq!(
            driver.emission, emission,
            "the refused frame advanced the emission watermark"
        );
        assert_eq!(
            driver.placement, placement,
            "the refused frame changed the placement it reported on"
        );
        assert_eq!(
            driver.viewport.area(),
            area,
            "the refused frame moved the live block"
        );

        driver
            .render_reflow_with_emission(
                &appended,
                complete_emission_state(&appended),
                ReplayScope::Complete,
            )
            .unwrap();
        let (history, screen) = terminal_state(&driver);
        let seen: Vec<&String> = history.iter().chain(screen.iter()).collect();
        for id in 1..=11u64 {
            let row = format!("c{id:02}");
            assert_eq!(
                seen.iter().filter(|seen| ***seen == row).count(),
                1,
                "c{id:02} was lost or duplicated by the caller's replay: {seen:?}"
            );
        }
        assert!(
            history
                .iter()
                .zip(history.iter().skip(1))
                .all(|(a, b)| a < b),
            "the replayed rows reached scrollback out of order: {history:?}"
        );
        assert_placement_matches_terminal(&driver, &appended, "after the caller's replay");
    }

    // An overlay that shrinks back gives the band its rows again, but not its
    // contents: nothing redraws the transcript until the overlay closes. The
    // room the block vacated is not displayed transcript, so the count may not
    // grow to fill it.
    #[test]
    fn an_overlay_shrinking_back_does_not_reclaim_rows_it_never_redrew() {
        let size = Size::new(40, 8);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 5, &["composer"], false);
        // Taller than the pane, so the frame after it takes the absolute path
        // rather than a relative repaint that would leave the placement alone.
        let tall = transcript_frame(
            size,
            5,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10"],
            true,
        );
        let short = transcript_frame(size, 5, &["p1", "p2", "p3"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert_eq!(driver.placement.displayed, 5);

        driver.render(&tall, &settled).unwrap().expect_drawn();
        assert_eq!(
            driver.placement.displayed, 0,
            "the block took the whole pane"
        );
        assert_eq!(driver.placement.covered_after, 5);

        driver.render(&short, &tall).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, Vec::<String>::new(), "none of this banks a row");
        assert_eq!(
            screen,
            ["", "", "", "", "", "p1", "p2", "p3"],
            "the vacated rows are blank, not transcript"
        );
        assert_eq!(
            driver.placement.displayed, 0,
            "so nothing may be counted as displayed there"
        );
        assert_eq!(driver.placement.covered_after, 5);
        assert_placement_matches_terminal(&driver, &short, "an overlay shrinking back");
    }

    // A pane that shrinks past the displayed run drops rows the run was showing.
    // They are off the display and not in scrollback — the terminal dropped them
    // on resize — so the partition has to move them from `displayed` to
    // `covered_after`, where the close redraws them from the canonical frame.
    //
    // The shrink here is larger than the run, which is what separates a count
    // derived from the run's position from one clamped by its length: the two
    // agree while the shrink is the smaller of the two.
    #[test]
    fn a_shrink_past_the_run_moves_exactly_what_it_dropped_into_coverage() {
        let size = Size::new(40, 8);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 3),
        );
        let settled = transcript_frame(size, 1, &["composer"], false);
        let overlay = transcript_frame(size, 1, &["p1", "composer"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&overlay, &settled).unwrap().expect_drawn();
        assert_eq!(
            driver.placement.displayed, 1,
            "the row is on screen at row 3"
        );
        assert_eq!(driver.viewport.area().y, 4, "below three shell rows and it");

        // Two rows: the overlay fills the pane, so the caller's reconstruction
        // defers and the transcript row's screen row is gone with the rest.
        let shrunk = Size::new(40, 2);
        driver.backend_mut().resize(shrunk.width, shrunk.height);
        let deferred = transcript_frame(shrunk, 1, &["p1", "composer"], true);
        assert_eq!(
            driver
                .render_reflow_with_emission(
                    &deferred,
                    complete_emission_state(&deferred),
                    ReplayScope::Complete,
                )
                .unwrap(),
            ReflowOutcome::Deferred,
        );

        assert_eq!(
            (
                driver.placement.banked,
                driver.placement.covered_before,
                driver.placement.displayed,
                driver.placement.covered_after,
            ),
            (0, 0, 0, 1),
            "the dropped row is covered, not banked and not still displayed"
        );
        assert_placement_matches_terminal(&driver, &deferred, "a shrink past the run");
    }

    // Covering compares the block's new top with where the run *starts*, not
    // with how long it is. A one-row transcript sitting at row four because four
    // shell rows hold it there is entirely hidden by a block arriving at row
    // two; a count-only comparison reports it still showing.
    #[test]
    fn covering_a_run_that_starts_below_row_zero_hides_all_of_it() {
        let size = Size::new(40, 10);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 4),
        );
        let before = transcript_frame(size, 1, &["composer"], false);
        let overlay = transcript_frame(
            size,
            1,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"],
            true,
        );

        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let (_, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["", "", "", "", "c01", "composer", "", "", "", ""],
            "the run sits at row four, below the four rows the shell holds"
        );
        assert_eq!(driver.placement.displayed, 1);

        driver.render(&overlay, &before).unwrap().expect_drawn();

        let (_, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["", "", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"],
            "the block arrives at row two, so nothing of the run is left showing"
        );
        assert_eq!(driver.placement.displayed, 0);
        assert_eq!(driver.placement.covered_after, 1);
        assert_placement_matches_terminal(&driver, &overlay, "covering a run above a floor");
    }

    // An overlay growing over the shell's own startup rows, with cement
    // arriving in the same frame. The transcript it covers is redrawn at the
    // close, so evicting that would duplicate it — but nothing redraws the
    // shell's rows, so erasing those loses them outright. They go to
    // scrollback, which is where the append band has always put them.
    #[test]
    fn an_overlay_growing_over_shell_rows_scrolls_them_out_rather_than_erasing_them() {
        let size = Size::new(40, 8);
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("shell{row}")))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 4 })
            .unwrap();
        let mut driver = FrameDriver::with_viewport(terminal, size, Position::new(0, 4));
        let idle = transcript_frame(size, 0, &["composer"], false);
        let overlay = transcript_frame(size, 0, &["p1", "p2"], true);
        // The overlay grows from two rows to six as the cement arrives, so the
        // block takes three band rows in the same frame that needs one.
        let appended = transcript_frame(size, 1, &["p1", "p2", "p3", "p4", "p5", "p6"], true);

        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&overlay, &idle).unwrap().expect_drawn();
        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, Vec::<String>::new());
        assert_eq!(
            screen,
            ["shell0", "shell1", "shell2", "shell3", "p1", "p2", "", ""],
            "a two-row overlay reaches none of the shell's rows"
        );

        driver.render(&appended, &overlay).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2"],
            "the rows the block and the transcript took are in scrollback, in order"
        );
        assert_eq!(
            screen,
            ["shell3", "c01", "p1", "p2", "p3", "p4", "p5", "p6"],
            "and the rest of the shell's output is still on screen"
        );
        assert_placement_matches_terminal(&driver, &appended, "an overlay over shell rows");
    }

    // An overlay that fills the pane covers every shell row at once. They go to
    // scrollback in order, and a later repaint places the transcript into the
    // band they left without banking anything further.
    #[test]
    fn a_filling_overlay_banks_every_shell_row_it_covers_exactly_once() {
        let size = Size::new(40, 8);
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("shell{row}")))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 4 })
            .unwrap();
        let mut driver = FrameDriver::with_viewport(terminal, size, Position::new(0, 4));
        let idle = transcript_frame(size, 0, &["composer"], false);
        let filling = transcript_frame(
            size,
            0,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"],
            true,
        );
        let covered = transcript_frame(
            size,
            2,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8"],
            true,
        );
        let shrunk = transcript_frame(size, 2, &["p1", "p2", "p3"], true);
        let appended = transcript_frame(size, 3, &["p1", "p2", "p3"], true);

        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&filling, &idle).unwrap().expect_drawn();
        driver.render(&covered, &filling).unwrap().expect_drawn();
        driver.render(&shrunk, &covered).unwrap().expect_drawn();
        let (history, _) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3"],
            "the filling overlay put every shell row it covered into scrollback"
        );

        driver.render(&appended, &shrunk).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3"],
            "and the repaint adds nothing to them"
        );
        assert_eq!(
            screen,
            ["c01", "c02", "c03", "p1", "p2", "p3", "", ""],
            "and the band holds every row the transcript has, with no row reserved \
             above it for shell output that is no longer there"
        );
        assert_placement_matches_terminal(&driver, &appended, "a repaint past a stale floor");
    }

    // Filtering an overlay leaves blank rows above the run, and a repaint that
    // treated everything above it as the shell's would scroll those into
    // scrollback — one blank per cycle, which is the padding defect this all
    // started from. Only `[0, shell_floor)` was ever the shell's.
    #[test]
    fn a_repaint_after_filtering_banks_no_blank_padding() {
        let size = Size::new(40, 8);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let before = transcript_frame(size, 5, &["composer"], false);
        let tall = transcript_frame(
            size,
            5,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10"],
            true,
        );
        let short = transcript_frame(size, 5, &["p1", "p2", "p3"], true);
        let appended = transcript_frame(size, 6, &["p1", "p2", "p3"], true);

        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&tall, &before).unwrap().expect_drawn();
        driver.render(&short, &tall).unwrap().expect_drawn();
        let (_, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["", "", "", "", "", "p1", "p2", "p3"],
            "filtering leaves the band blank; nothing has redrawn it"
        );

        driver.render(&appended, &short).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            Vec::<String>::new(),
            "blank rows the renderer made are not the shell's output"
        );
        assert_eq!(
            screen,
            ["c02", "c03", "c04", "c05", "c06", "p1", "p2", "p3"],
            "and the repaint fills the band with the rows that fit"
        );
        assert_placement_matches_terminal(&driver, &appended, "a repaint after filtering");
    }

    // The coverage path reads what remains for the same reason the repaint does.
    // Once the append band has banked every shell row, a growing overlay is
    // covering blanks; scrolling those in would put padding into scrollback
    // behind the real shell output.
    #[test]
    fn a_growing_overlay_banks_no_padding_once_the_shell_rows_are_already_gone() {
        let size = Size::new(40, 8);
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("shell{row}")))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 4 })
            .unwrap();
        let mut driver = FrameDriver::with_viewport(terminal, size, Position::new(0, 4));
        // Eight transcript rows and a composer in an eight-row pane, so the band
        // has to evict all four shell rows and a transcript row besides. Fewer
        // would leave some of the shell's rows on screen, and the growth below
        // would then be covering real output rather than the blanks this is
        // about.
        let settled = transcript_frame(size, 8, &["composer"], false);
        let tall = transcript_frame(
            size,
            8,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10"],
            true,
        );
        let short = transcript_frame(size, 8, &["p1", "p2", "p3"], true);
        let regrown = transcript_frame(size, 8, &["p1", "p2", "p3", "p4", "p5", "p6", "p7"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert_eq!(
            driver.shell_rows.count(),
            0,
            "the append band banked them all"
        );

        driver.render(&tall, &settled).unwrap().expect_drawn();
        driver.render(&short, &tall).unwrap().expect_drawn();
        let (_, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["", "", "", "", "", "p1", "p2", "p3"],
            "filtering leaves the band blank"
        );

        driver.render(&regrown, &short).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3", "c01"],
            "growing back over those blanks banks none of them"
        );
        assert_eq!(
            screen,
            ["", "p1", "p2", "p3", "p4", "p5", "p6", "p7"],
            "the overlay simply takes the rows"
        );
        assert_placement_matches_terminal(&driver, &regrown, "regrowing over spent rows");
    }

    // The same, when it is the overlay rather than the append band that banked
    // them. A ten-row overlay covers every shell row at once and scrolls them
    // into scrollback; the band it later leaves behind is blank, and a repaint
    // that still believed four shell rows were sitting there would scroll those
    // blanks in behind the real ones.
    #[test]
    fn a_repaint_banks_no_padding_once_an_overlay_has_banked_the_shell_rows() {
        let size = Size::new(40, 8);
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("shell{row}")))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 4 })
            .unwrap();
        let mut driver = FrameDriver::with_viewport(terminal, size, Position::new(0, 4));
        let idle = transcript_frame(size, 0, &["composer"], false);
        let tall = transcript_frame(
            size,
            0,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10"],
            true,
        );
        let short = transcript_frame(size, 0, &["p1", "p2", "p3"], true);
        let appended = transcript_frame(size, 1, &["p1", "p2", "p3"], true);

        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert_eq!(driver.shell_rows.count(), 4);

        driver.render(&tall, &idle).unwrap().expect_drawn();
        let (history, _) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3"],
            "the overlay banked every shell row it covered"
        );
        assert_eq!(driver.shell_rows.count(), 0, "none of them are left");

        driver.render(&short, &tall).unwrap().expect_drawn();
        driver.render(&appended, &short).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3"],
            "so the repaint adds no padding behind them"
        );
        assert_eq!(
            screen,
            ["c01", "p1", "p2", "p3", "", "", "", ""],
            "and places the one row there is at the top, because the four rows the \
             shell held are in scrollback and nothing reserves their place"
        );
        assert_placement_matches_terminal(&driver, &appended, "a repaint after an overlay banked");
    }

    // The startup floor records where startup happened and never moves, so it
    // goes on naming four rows long after the append band has banked all four.
    // Filtering an overlay then leaves the band full of blanks, and a lift
    // measured against the floor scrolls those into scrollback behind the real
    // shell output — four blank rows for one appended cement row.
    //
    // What the lift needs is what remains, which is what `ShellRows` tracks.
    #[test]
    fn a_repaint_banks_no_padding_once_the_shell_rows_are_already_gone() {
        let size = Size::new(40, 8);
        let mut terminal = VirtualTerminal::new(size.width, size.height);
        for row in 0..4 {
            terminal
                .command(TerminalCommand::MoveTo { column: 0, row })
                .unwrap();
            terminal
                .write(&RenderLine::new(Region::Cement, format!("shell{row}")))
                .unwrap();
        }
        terminal
            .command(TerminalCommand::MoveTo { column: 0, row: 4 })
            .unwrap();
        let mut driver = FrameDriver::with_viewport(terminal, size, Position::new(0, 4));
        // Eight transcript rows and a composer in an eight-row pane, so the band
        // has to evict all four shell rows before the filtering below can leave
        // blanks where they were.
        let settled = transcript_frame(size, 8, &["composer"], false);
        let tall = transcript_frame(
            size,
            8,
            &["p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10"],
            true,
        );
        let short = transcript_frame(size, 8, &["p1", "p2", "p3"], true);
        let appended = transcript_frame(size, 9, &["p1", "p2", "p3"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3", "c01"],
            "the append band banked every shell row to make room, and one transcript row"
        );
        assert_eq!(
            screen,
            ["c02", "c03", "c04", "c05", "c06", "c07", "c08", "composer"]
        );
        assert_eq!(driver.shell_rows.count(), 0, "none of them are left");

        driver.render(&tall, &settled).unwrap().expect_drawn();
        driver.render(&short, &tall).unwrap().expect_drawn();
        let (_, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["", "", "", "", "", "p1", "p2", "p3"],
            "filtering leaves the band blank, and those blanks are not the shell's"
        );

        driver.render(&appended, &short).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["shell0", "shell1", "shell2", "shell3", "c01"],
            "so the repaint adds nothing behind them"
        );
        assert_eq!(
            screen,
            ["c05", "c06", "c07", "c08", "c09", "p1", "p2", "p3"],
            "and fills the band with the rows that fit"
        );
        assert_placement_matches_terminal(&driver, &appended, "a repaint past a spent floor");
    }

    // Transition-level checks: exact history and exact screen either side of
    // one change, plus what the driver believes it banked.
    //
    // Totals cannot distinguish a row that moved into history from one that was
    // redrawn there, and both of those from one that was lost and replaced by a
    // duplicate of its neighbour. Placement can.
    fn terminal_state(driver: &FrameDriver<VirtualTerminal>) -> (Vec<String>, Vec<String>) {
        (
            driver
                .backend()
                .scrollback_lines()
                .iter()
                .map(|row| row.trim_end().to_string())
                .collect(),
            driver
                .backend()
                .visible_lines()
                .iter()
                .map(|row| row.trim_end().to_string())
                .collect(),
        )
    }

    fn transcript_frame(size: Size, cement: u64, live: &[&str], overlay: bool) -> RenderFrame {
        RenderFrame {
            lines: (1..=cement)
                .map(|id| RenderLine {
                    cement_id: Some(id),
                    ..RenderLine::new(Region::Cement, format!("c{id:02}"))
                })
                .chain(live.iter().map(|text| {
                    RenderLine::new(
                        if overlay {
                            Region::Palette
                        } else {
                            Region::InputChrome
                        },
                        *text,
                    )
                }))
                .collect(),
            cursor: None,
            viewport: size,
        }
    }

    #[test]
    fn partial_history_cannot_close_or_append_inside_an_overlay() {
        let size = Size::new(40, 8);
        let idle = transcript_frame(size, 1, &["composer"], false);
        let overlay = transcript_frame(size, 0, &["picker"], true);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 0),
        );
        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver
            .render_with_intent_and_prefix(
                &overlay,
                &idle,
                RenderIntent::Update,
                Some(PartialHistory {
                    canonical_rows: 1,
                    first_id_prefix: None,
                }),
            )
            .unwrap()
            .expect_drawn();

        let terminal_before = terminal_state(&driver);
        let emission_before = driver.emission;
        let coverage_before = driver.covered;
        let closed_partial = transcript_frame(size, 1, &["composer"], false);
        assert_eq!(
            driver
                .render_with_intent_and_prefix(
                    &closed_partial,
                    &overlay,
                    RenderIntent::Update,
                    Some(PartialHistory {
                        canonical_rows: 1,
                        first_id_prefix: None,
                    }),
                )
                .unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::PartialOverlayHistory)
        );
        let appended_partial = transcript_frame(size, 2, &["picker"], true);
        assert_eq!(
            driver
                .render_with_intent_and_prefix(
                    &appended_partial,
                    &overlay,
                    RenderIntent::Update,
                    Some(PartialHistory {
                        canonical_rows: 2,
                        first_id_prefix: None,
                    }),
                )
                .unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::PartialOverlayHistory)
        );
        assert_eq!(terminal_state(&driver), terminal_before);
        assert_eq!(driver.emission, emission_before);
        assert_eq!(driver.covered, coverage_before);
    }

    #[test]
    fn a_partial_prefix_that_misses_the_watermark_is_refused_rather_than_dropping_a_row() {
        let size = Size::new(40, 8);
        let base = transcript_frame(size, 3, &["composer"], false);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 0),
        );
        driver
            .render(&base, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert_eq!(
            driver.emission,
            EmissionState {
                emitted_cement: 3,
                emitted_rows: 1,
            }
        );

        // One separator row continuing the block already at the watermark. The
        // planner can only place it at the offset the watermark confirms; any
        // other offset would number it against a block that is not there and
        // leave the row out of an append-only scrollback for good.
        let continued = RenderFrame {
            lines: vec![
                RenderLine {
                    cement_id: Some(3),
                    ..RenderLine::new(Region::Cement, "")
                },
                RenderLine::new(Region::InputChrome, "composer"),
            ],
            cursor: None,
            viewport: size,
        };
        let terminal_before = terminal_state(&driver);
        let emission_before = driver.emission;
        for rows in [0, 2, 9] {
            assert_eq!(
                driver
                    .render_with_intent_and_prefix(
                        &continued,
                        &base,
                        RenderIntent::Update,
                        Some(PartialHistory {
                            canonical_rows: 4,
                            first_id_prefix: Some(CementPrefix { id: 3, rows }),
                        }),
                    )
                    .unwrap(),
                FrameOutcome::ReconstructionRequired(ReconstructionReason::PartialHistoryMismatch),
                "a prefix of {rows} rows was placed against a watermark of 1"
            );
        }
        assert_eq!(terminal_state(&driver), terminal_before);
        assert_eq!(driver.emission, emission_before);

        // The offset the watermark does confirm appends it, once.
        driver
            .render_with_intent_and_prefix(
                &continued,
                &base,
                RenderIntent::Update,
                Some(PartialHistory {
                    canonical_rows: 4,
                    first_id_prefix: Some(CementPrefix { id: 3, rows: 1 }),
                }),
            )
            .unwrap()
            .expect_drawn();
        assert_eq!(
            driver.emission,
            EmissionState {
                emitted_cement: 3,
                emitted_rows: 2,
            }
        );
    }

    #[test]
    fn partial_history_rejects_future_or_misidentified_continuation_prefixes() {
        let size = Size::new(40, 8);
        let base = transcript_frame(size, 7, &["composer"], false);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 0),
        );
        driver
            .render(&base, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let terminal_before = terminal_state(&driver);
        let emission_before = driver.emission;
        for (id, prefix, should_refuse) in [
            (8, CementPrefix { id: 8, rows: 2 }, true),
            (8, CementPrefix { id: 7, rows: 1 }, true),
            (6, CementPrefix { id: 6, rows: 1 }, false),
        ] {
            let appended = RenderFrame {
                lines: vec![
                    RenderLine {
                        cement_id: Some(id),
                        ..RenderLine::new(Region::Cement, "new row")
                    },
                    RenderLine::new(Region::InputChrome, "composer"),
                ],
                cursor: None,
                viewport: size,
            };
            assert_eq!(
                driver
                    .render_with_intent_and_prefix(
                        &appended,
                        &base,
                        RenderIntent::Update,
                        Some(PartialHistory {
                            canonical_rows: 8,
                            first_id_prefix: Some(prefix),
                        }),
                    )
                    .unwrap(),
                if should_refuse {
                    FrameOutcome::ReconstructionRequired(
                        ReconstructionReason::PartialHistoryMismatch,
                    )
                } else {
                    FrameOutcome::Drawn
                },
                "prefix {prefix:?} against first id {id}"
            );
            if should_refuse {
                assert_eq!(terminal_state(&driver), terminal_before);
                assert_eq!(driver.emission, emission_before);
            }
        }
        assert_eq!(driver.emission, emission_before);
    }

    #[test]
    fn partial_history_rejects_a_canonical_row_count_smaller_than_the_frame() {
        let size = Size::new(40, 8);
        let base = transcript_frame(size, 7, &["composer"], false);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 0),
        );
        driver
            .render(&base, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let terminal_before = terminal_state(&driver);
        let emission_before = driver.emission;
        let appended = RenderFrame {
            lines: vec![7, 8]
                .into_iter()
                .map(|id| RenderLine {
                    cement_id: Some(id),
                    ..RenderLine::new(Region::Cement, "carried")
                })
                .chain([RenderLine::new(Region::InputChrome, "composer")])
                .collect(),
            cursor: None,
            viewport: size,
        };
        assert_eq!(
            driver
                .render_with_intent_and_prefix(
                    &appended,
                    &base,
                    RenderIntent::Update,
                    Some(PartialHistory {
                        canonical_rows: 1,
                        first_id_prefix: Some(CementPrefix { id: 7, rows: 1 }),
                    }),
                )
                .unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::PartialHistoryMismatch)
        );
        assert_eq!(terminal_state(&driver), terminal_before);
        assert_eq!(driver.emission, emission_before);
    }

    #[test]
    fn one_row_band_banks_batch_appends_and_reconstruction_in_order() {
        let size = Size::new(8, 4);
        for replay in [false, true] {
            let mut driver = FrameDriver::with_viewport(
                VirtualTerminal::new(size.width, size.height),
                size,
                Position::new(0, 0),
            );
            let first = transcript_frame(size, 1, &["a", "b", "c"], false);
            let next = transcript_frame(size, 4, &["a", "b", "c"], false);
            driver
                .render(&first, &RenderFrame::default())
                .unwrap()
                .expect_drawn();
            if replay {
                driver
                    .render_reflow_with_emission(
                        &next,
                        EmissionState::default(),
                        ReplayScope::Complete,
                    )
                    .unwrap();
            } else {
                driver.render(&next, &first).unwrap().expect_drawn();
            }
            let (history, screen) = terminal_state(&driver);
            assert_eq!(history, ["c01", "c02", "c03"], "replay={replay}");
            assert_eq!(screen, ["c04", "a", "b", "c"], "replay={replay}");
            assert_placement_matches_terminal(&driver, &next, "one-row band");
        }
    }

    // Appending past the band: the rows that no longer fit move into history in
    // order, and the band shows the tail.
    #[test]
    fn transition_append_past_the_band_banks_the_head_and_shows_the_tail() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let frame = transcript_frame(size, 8, &["composer"], false);

        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, ["c01", "c02", "c03"], "history after the append");
        assert_eq!(
            screen,
            ["c04", "c05", "c06", "c07", "c08", "composer"],
            "screen after the append"
        );
        assert_eq!(
            driver.placement.banked, 3,
            "rows the driver believes it banked"
        );
        assert_placement_matches_terminal(&driver, &frame, "after the append");
    }

    // Growing the live block displaces transcript rows. They belong in history,
    // in order, and the count has to follow them.
    #[test]
    fn transition_live_growth_banks_the_rows_it_displaces() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 4, &["composer"], false);
        let grown = transcript_frame(size, 4, &["a", "b", "c", "d"], false);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            Vec::<String>::new(),
            "nothing banked before growth"
        );
        assert_eq!(
            screen,
            ["c01", "c02", "c03", "c04", "composer", ""],
            "before growth"
        );
        assert_eq!(driver.placement.banked, 0);

        driver.render(&grown, &settled).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, ["c01", "c02"], "rows the growth displaced");
        assert_eq!(
            screen,
            ["c03", "c04", "a", "b", "c", "d"],
            "screen after growth"
        );
        assert_eq!(
            driver.placement.banked, 2,
            "rows the driver believes it banked"
        );
        assert_placement_matches_terminal(&driver, &grown, "after growth");
    }

    // Covering is not eviction. An overlay leaves history exactly as it was;
    // the rows it hides are neither banked nor displayed until it closes.
    #[test]
    fn transition_opening_an_overlay_leaves_history_untouched() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 8, &["composer"], false);
        let covered = transcript_frame(size, 8, &["p1", "p2", "p3", "p4", "p5", "p6"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();

        driver.render(&covered, &settled).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        // Stated, not carried over from the previous capture: comparing output
        // with output passes when both are wrong the same way.
        assert_eq!(
            history,
            ["c01", "c02", "c03"],
            "covering must not bank the rows it hides"
        );
        assert_eq!(screen, ["p1", "p2", "p3", "p4", "p5", "p6"]);
        assert_eq!(
            driver.placement.banked, 3,
            "the count is unchanged by covering"
        );
        assert_placement_matches_terminal(&driver, &covered, "while covered");
    }

    // Closing puts back exactly what was covered, and nothing that is already
    // in history.
    #[test]
    fn transition_closing_an_overlay_restores_exactly_the_covered_rows() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 8, &["composer"], false);
        let covered = transcript_frame(size, 8, &["p1", "p2", "p3", "p4", "p5", "p6"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&covered, &settled).unwrap().expect_drawn();
        driver.render(&settled, &covered).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03"],
            "the close must not add to history"
        );
        assert_eq!(
            screen,
            ["c04", "c05", "c06", "c07", "c08", "composer"],
            "the close restores what it covered"
        );
        assert_eq!(driver.placement.banked, 3, "the close banks nothing");
        assert_placement_matches_terminal(&driver, &settled, "after the close");
    }

    // A nonzero startup floor means rows above the block belong to the shell.
    // Counting them as transcript is not allowed — the restore then skips that
    // many real rows — and neither is scrolling them out while the screen still
    // has room below: the block descends past them instead. This pane has eight
    // rows for two shell rows, five transcript rows and a composer.
    #[test]
    fn transition_a_startup_floor_banks_no_transcript_rows() {
        let size = Size::new(40, 8);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 2),
        );
        let frame = transcript_frame(size, 5, &["composer"], false);

        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["", "", "c01", "c02", "c03", "c04", "c05", "composer"],
            "the shell's two rows keep their place and every transcript row fits below them"
        );
        assert_eq!(
            history,
            Vec::<String>::new(),
            "nothing was evicted, so the shell's blank rows are not in history either"
        );
        assert_eq!(
            driver.placement.banked, 0,
            "no transcript row reached history, so none may be counted"
        );
        assert_placement_matches_terminal(&driver, &frame, "a nonzero startup floor");
    }

    // Cement can arrive while an overlay fills the pane. Those rows were never
    // displayed, so nothing redraws them on close unless they were banked.
    #[test]
    fn transition_cement_arriving_under_a_filling_overlay_survives_the_close() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let idle = transcript_frame(size, 0, &["composer"], false);
        let covered = transcript_frame(size, 0, &["p1", "p2", "p3", "p4", "p5", "p6"], true);
        let cemented = transcript_frame(size, 4, &["p1", "p2", "p3", "p4", "p5", "p6"], true);
        let closed = transcript_frame(size, 4, &["composer"], false);

        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&covered, &idle).unwrap().expect_drawn();
        driver.render(&cemented, &covered).unwrap().expect_drawn();

        // Covered is the third state: these rows are on neither side, and the
        // count must not claim them.
        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, Vec::<String>::new(), "covered rows are not banked");
        assert_eq!(screen, ["p1", "p2", "p3", "p4", "p5", "p6"]);
        assert_eq!(
            driver.placement.banked, 0,
            "nothing reached history while covered"
        );

        driver.render(&closed, &cemented).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            Vec::<String>::new(),
            "they fit on screen, so none are banked"
        );
        assert_eq!(
            screen,
            ["c01", "c02", "c03", "c04", "composer", ""],
            "the close places them in order"
        );
        assert_eq!(driver.placement.banked, 0);
        assert_placement_matches_terminal(&driver, &closed, "after the close");
    }

    // More cement arrives under the filling overlay than the band can hold when
    // it closes. The close has to bank the head and display the rest, and the
    // two counts are what say which rows went where.
    #[test]
    fn transition_cement_outgrowing_the_band_under_an_overlay_is_split_by_the_close() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let idle = transcript_frame(size, 0, &["composer"], false);
        let covered = transcript_frame(size, 0, &["p1", "p2", "p3", "p4", "p5", "p6"], true);
        let cemented = transcript_frame(size, 8, &["p1", "p2", "p3", "p4", "p5", "p6"], true);
        let closed = transcript_frame(size, 8, &["composer"], false);

        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&covered, &idle).unwrap().expect_drawn();
        driver.render(&cemented, &covered).unwrap().expect_drawn();

        assert_eq!(driver.placement.banked, 0);
        assert_eq!(
            driver.placement.covered_before, 8,
            "all eight are hidden ahead of an empty band"
        );
        assert_placement_matches_terminal(&driver, &cemented, "covered and uncounted");

        driver.render(&closed, &cemented).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03"],
            "the close banks what the band cannot hold"
        );
        assert_eq!(
            screen,
            ["c04", "c05", "c06", "c07", "c08", "composer"],
            "and displays the rest"
        );
        assert_eq!(driver.placement.banked, 3);
        assert_eq!(driver.placement.displayed, 5);
        assert_placement_matches_terminal(&driver, &closed, "after the close");
    }

    // An overlay tall enough to hide rows freezes the band above it; one that
    // hides none does not. The distinction is the whole point: a pane with room
    // for both keeps showing the transcript as it arrives, which is what a
    // durable notice landing mid-turn depends on.
    #[test]
    fn an_overlay_that_hides_no_rows_still_takes_cement_into_the_band() {
        let size = Size::new(40, 10);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 2, &["composer"], false);
        // Four live rows in a ten-row pane leave six above the block, so the
        // two transcript rows keep their places.
        let open = transcript_frame(size, 2, &["p1", "p2", "p3", "p4"], true);
        let cemented = transcript_frame(size, 3, &["p1", "p2", "p3", "p4"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&open, &settled).unwrap().expect_drawn();

        assert_eq!(
            driver.placement.covered_after, 0,
            "the overlay hides nothing"
        );
        assert_eq!(driver.placement.displayed, 2);

        driver.render(&cemented, &open).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            Vec::<String>::new(),
            "it still fits, so nothing banks"
        );
        assert_eq!(
            screen,
            ["c01", "c02", "c03", "p1", "p2", "p3", "p4", "", "", ""],
            "the new row is on screen as it arrives, not held until the close"
        );
        assert_eq!(driver.placement.displayed, 3);
        assert_placement_matches_terminal(&driver, &cemented, "an overlay hiding nothing");
    }

    // The repaint over a transcript that is already partly in scrollback, into
    // a band with room to spare. It may only place what is left — redrawing a
    // banked row shows it twice — and it owns the rows above what it places,
    // which still hold the band's previous contents.
    //
    // The live block is grown and shrunk first because that is what leaves more
    // rows banked than the band's height accounts for; while the two agree,
    // placing the tail and placing everything left are the same thing.
    #[test]
    fn an_overlay_repaint_over_a_partly_banked_transcript_places_only_what_is_left() {
        let size = Size::new(40, 8);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 6, &["composer"], false);
        let grown = transcript_frame(size, 6, &["l0", "l1", "l2", "l3", "l4", "l5"], false);
        let overlay = transcript_frame(size, 6, &["p1", "p2", "p3", "p4"], true);
        let cemented = transcript_frame(size, 7, &["p1", "p2", "p3", "p4"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&grown, &settled).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, ["c01", "c02", "c03", "c04"]);
        assert_eq!(screen, ["c05", "c06", "l0", "l1", "l2", "l3", "l4", "l5"]);
        assert_eq!(driver.placement.banked, 4);

        driver.render(&overlay, &grown).unwrap().expect_drawn();
        driver.render(&cemented, &overlay).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03", "c04"],
            "the repaint banks nothing"
        );
        assert_eq!(
            screen,
            ["c05", "c06", "c07", "p1", "p2", "p3", "p4", ""],
            "three rows are left to place, and the band reserves room for those three \
             rather than for every row the transcript has ever had"
        );
        assert_eq!(driver.placement.banked, 4);
        assert_eq!(driver.placement.displayed, 3);
        assert_eq!(
            driver.placement.covered_before, 0,
            "nothing is hidden: what is not on screen is in scrollback"
        );
        assert_placement_matches_terminal(&driver, &cemented, "a repaint with room to spare");
    }

    // The shrink repair over a band that still holds shell rows above the
    // transcript. What the scroll evicts is the shell's, so nothing is banked
    // and the transcript row stays on screen — one row further up.
    //
    // A transcript shorter than the startup floor is what leaves those rows
    // there; with a full band the repair's two candidate bounds agree, which is
    // why this case has to be driven separately.
    #[test]
    fn a_shrink_that_scrolls_only_shell_rows_banks_nothing() {
        let size = Size::new(40, 10);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 4),
        );
        let settled = transcript_frame(size, 1, &["composer"], false);
        let grown = transcript_frame(size, 1, &["a", "b", "c", "d", "e", "f", "g"], false);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            Vec::<String>::new(),
            "the block descends past the shell's rows rather than evicting one"
        );
        assert_eq!(
            screen,
            ["", "", "", "", "c01", "composer", "", "", "", ""],
            "all four shell rows still sit above the transcript"
        );
        assert_eq!(driver.placement.banked, 0);
        assert_eq!(driver.placement.displayed, 1);

        driver.render(&grown, &settled).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["", ""],
            "the repair scrolled out the two shell rows the block now needs"
        );
        assert_eq!(
            screen,
            ["", "", "c01", "a", "b", "c", "d", "e", "f", "g"],
            "the transcript row moved up rather than leaving"
        );
        assert_eq!(
            driver.placement.banked, 0,
            "no transcript row reached scrollback, so none may be counted"
        );
        assert_eq!(driver.placement.displayed, 1);
        assert_placement_matches_terminal(&driver, &grown, "a shrink over shell rows");
    }

    // A shorter overlay covers the tail of the transcript and leaves its head
    // displayed, so there is still a band above it when cement arrives. The
    // band must not scroll: the hidden rows come between what scrollback holds
    // and anything appended now, so the eviction after such an append would
    // bank `c06` straight after `c03` and leave `c04` and `c05` with nowhere to
    // be. Scrollback is append-only, so that is not repairable afterwards.
    //
    // Nine rows are driven because the divergence needs the band to turn over,
    // and scrollback must stay empty at every one of them.
    #[test]
    fn transition_cement_under_a_short_overlay_is_repainted_rather_than_scrolled() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 5, &["composer"], false);
        let covered = transcript_frame(size, 5, &["p1", "p2", "p3"], true);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&covered, &settled).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, Vec::<String>::new(), "covering evicts nothing");
        assert_eq!(
            screen,
            ["c01", "c02", "c03", "p1", "p2", "p3"],
            "c04 and c05 are covered; c01-c03 stay displayed"
        );
        assert_eq!(driver.placement.banked, 0);
        assert_eq!(driver.placement.displayed, 3);
        assert_eq!(driver.placement.covered_after, 2, "c04 and c05 are hidden");
        assert_placement_matches_terminal(&driver, &covered, "the overlay covers the tail");

        let mut previous = covered;
        for cement in 6..=9 {
            let growing = transcript_frame(size, cement, &["p1", "p2", "p3"], true);
            driver.render(&growing, &previous).unwrap().expect_drawn();
            previous = growing;
            let (history, _) = terminal_state(&driver);
            assert_eq!(
                history,
                Vec::<String>::new(),
                "nothing may reach scrollback while rows are hidden from it"
            );
            assert_placement_matches_terminal(&driver, &previous, "appending under the overlay");
        }

        let (_, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["c07", "c08", "c09", "p1", "p2", "p3"],
            "the band shows the newest rows, repainted rather than scrolled into"
        );
        assert_eq!(
            driver.placement.canonical_offset(),
            Some(0),
            "and scrollback is still a prefix of the transcript: the empty one"
        );
        assert_eq!(
            driver.placement.covered_before, 6,
            "c01-c06 are hidden ahead of the band, not banked"
        );

        let closed = transcript_frame(size, 9, &["composer"], false);
        driver.render(&closed, &previous).unwrap().expect_drawn();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03", "c04"],
            "the close banks the head that no longer fits, in order"
        );
        assert_eq!(
            screen,
            ["c05", "c06", "c07", "c08", "c09", "composer"],
            "and places the rest once each"
        );
        assert_eq!(driver.placement.banked, 4);
        assert_eq!(driver.placement.displayed, 5);
        assert_placement_matches_terminal(&driver, &closed, "after the close");
    }

    // A reconstruction replaces what scrollback holds, so the count describes
    // the replay and not what came before it.
    #[test]
    fn transition_reconstruction_resets_the_count() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 8, &["composer"], false);
        // A longer transcript, so the count after must differ from the count
        // before. Replaying the same frame leaves it at three either way, and a
        // reset that never happens passes.
        let grown = transcript_frame(size, 12, &["composer"], false);

        driver
            .render(&settled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert_eq!(
            driver.placement.banked, 3,
            "three rows banked before the rebuild"
        );

        driver
            .render_reflow_with_emission(
                &grown,
                complete_emission_state(&grown),
                ReplayScope::Complete,
            )
            .unwrap();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03", "c04", "c05", "c06", "c07"],
            "the replay re-banks what does not fit"
        );
        assert_eq!(screen, ["c08", "c09", "c10", "c11", "c12", "composer"]);
        assert_eq!(
            driver.placement.banked, 7,
            "counted against the replay, not carried over from the three before"
        );
        assert!(driver.placement.canonical_offset().is_some());
    }

    // The accounting spec, contributed in review. Each of these reproduces a
    // way the eviction count diverges from what native scrollback holds; the
    // count is what the restore indexes the transcript by, so a divergence is
    // a lost or duplicated row.
    fn accounting_frame(
        size: Size,
        first: u64,
        last: u64,
        live: usize,
        overlay: bool,
    ) -> RenderFrame {
        RenderFrame {
            lines: (first..=last)
                .map(|id| RenderLine {
                    cement_id: Some(id),
                    ..RenderLine::new(Region::Cement, format!("c{id:02}"))
                })
                .chain((0..live).map(|i| {
                    RenderLine::new(
                        if overlay {
                            Region::Palette
                        } else {
                            Region::InputChrome
                        },
                        format!("live{i}"),
                    )
                }))
                .collect(),
            cursor: None,
            viewport: size,
        }
    }

    #[test]
    fn startup_floor_blanks_are_not_counted_as_transcript_rows() {
        let size = Size::new(40, 12);
        let mut driver =
            FrameDriver::with_viewport(VirtualTerminal::new(40, 12), size, Position::new(0, 2));
        let frame = accounting_frame(size, 1, 5, 1, false);
        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        eprintln!(
            "banked={:?} history={:?} screen={:?}",
            driver.placement,
            driver.backend().scrollback_lines(),
            driver.backend().visible_lines()
        );
        assert_placement_matches_terminal(&driver, &frame, "initial shell floor");
    }

    #[test]
    fn live_growth_evictions_are_counted() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let initial = accounting_frame(size, 1, 4, 1, false);
        let grown = accounting_frame(size, 1, 4, 4, false);
        driver
            .render(&initial, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&grown, &initial).unwrap().expect_drawn();
        eprintln!(
            "banked={:?} history={:?}",
            driver.placement,
            driver.backend().scrollback_lines()
        );
        assert_placement_matches_terminal(&driver, &grown, "after live growth");
    }

    #[test]
    fn an_unknown_offset_asks_the_caller_to_reconstruct_on_close() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let canonical = accounting_frame(size, 1, 10, 1, false);
        let bounded = accounting_frame(size, 3, 10, 1, false);
        driver
            .render_reflow_with_emission(
                &bounded,
                complete_emission_state(&canonical),
                ReplayScope::Bounded,
            )
            .unwrap();
        assert!(
            driver.placement.canonical_offset().is_none(),
            "a bounded replay leaves no offset into the canonical rows"
        );

        let covered = accounting_frame(size, 1, 10, 6, true);
        driver.render(&covered, &bounded).unwrap().expect_drawn();
        assert_eq!(
            driver.render(&canonical, &covered).unwrap(),
            FrameOutcome::ReconstructionRequired(ReconstructionReason::OverlayCloseWithoutOffset),
            "a close with no offset cannot tell which owed rows are already banked"
        );

        driver
            .render_reflow_with_emission(
                &canonical,
                complete_emission_state(&canonical),
                ReplayScope::Complete,
            )
            .unwrap();

        let after = driver.backend().scrollback_lines();
        assert_eq!(after.iter().filter(|row| row.trim() == "c03").count(), 1);
        // The rebuild made scrollback a prefix of the canonical rows again.
        // Without this the driver can declare its own reconstruction bounded and
        // every later close rebuilds too: the rows above are already correct, so
        // nothing else here notices.
        assert_eq!(
            driver.placement.canonical_offset(),
            Some(5),
            "a full rebuild restores the canonical offset"
        );
    }

    // A later full reconstruction replaces the bounded rows, so it also
    // replaces what they implied. Keeping the scope on the driver left the
    // bounded verdict behind and made every subsequent overlay close rebuild.
    #[test]
    fn a_full_reconstruction_clears_a_previous_bounded_scope() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let canonical = accounting_frame(size, 1, 10, 1, false);
        let bounded = accounting_frame(size, 3, 10, 1, false);

        driver
            .render_reflow_with_emission(
                &bounded,
                complete_emission_state(&canonical),
                ReplayScope::Bounded,
            )
            .unwrap();
        assert!(driver.placement.canonical_offset().is_none());

        driver
            .render_reflow_with_emission(
                &canonical,
                complete_emission_state(&canonical),
                ReplayScope::Complete,
            )
            .unwrap();
        assert!(
            driver.placement.canonical_offset().is_some(),
            "a complete replay leaves scrollback a prefix of the transcript again"
        );
    }

    #[test]
    fn a_caller_bounded_replay_is_not_canonical() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let canonical = accounting_frame(size, 1, 10, 1, false);
        let bounded = accounting_frame(size, 3, 10, 1, false);
        driver
            .render_reflow_with_emission(
                &bounded,
                complete_emission_state(&canonical),
                ReplayScope::Bounded,
            )
            .unwrap();
        eprintln!(
            "banked={:?} history={:?}",
            driver.placement,
            driver.backend().scrollback_lines()
        );
        assert!(driver.placement.canonical_offset().is_none());
    }

    // A live block filling the pane leaves a reconstruction no band to replay
    // into. The deferral covers the overlay case; an ordinary block that tall —
    // a streamed answer — reaches this one, and the purge has already emptied
    // native scrollback, so rows it cannot place are rows nothing emits again.
    #[test]
    fn a_reconstruction_with_no_band_banks_its_replay_instead_of_dropping_it() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let frame = accounting_frame(size, 1, 5, 6, false);

        driver
            .render_reflow_with_emission(
                &frame,
                complete_emission_state(&frame),
                ReplayScope::Complete,
            )
            .unwrap();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            history,
            ["c01", "c02", "c03", "c04", "c05"],
            "the replay reaches native scrollback"
        );
        assert_eq!(
            screen,
            ["live0", "live1", "live2", "live3", "live4", "live5"]
        );
        assert_placement_matches_terminal(&driver, &frame, "a reconstruction with no band");
    }

    #[test]
    fn growth_then_overlay_close_keeps_each_cement_row_once() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let initial = accounting_frame(size, 1, 4, 1, false);
        let grown = accounting_frame(size, 1, 4, 4, false);
        let overlay = accounting_frame(size, 1, 4, 6, true);
        driver
            .render(&initial, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&grown, &initial).unwrap().expect_drawn();
        driver.render(&overlay, &grown).unwrap().expect_drawn();
        driver.render(&grown, &overlay).unwrap().expect_drawn();
        let history = driver.backend().scrollback_lines();
        eprintln!("history={history:?}");
        assert_eq!(history.iter().filter(|row| row.trim() == "c01").count(), 1);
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
            viewport: Size::new(80, 24),
        };
        let mut driver = FrameDriver::new(TestBackend::new());
        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();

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

    /// An ordinary same-height update takes the surgical path: it rewrites
    /// only the changed row and clears that row before writing it, instead of
    /// clearing the remainder of the terminal.
    #[test]
    fn stable_live_update_uses_surgical_current_line_repaint() {
        let size = Size::new(80, 24);
        let initial = RenderFrame {
            lines: vec![
                RenderLine::new(Region::Live, "unchanged"),
                RenderLine::new(Region::Live, "before"),
            ],
            cursor: Some(CursorTarget {
                rows_up: 0,
                column: 0,
            }),
            viewport: size,
        };
        let updated = RenderFrame {
            lines: vec![
                RenderLine::new(Region::Live, "unchanged"),
                RenderLine::new(Region::Live, "after"),
            ],
            ..initial.clone()
        };
        let mut driver = FrameDriver::new(TestBackend::new());
        driver
            .render(&initial, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let command_count = driver.backend().commands.len();
        let write_count = driver.backend().lines.len();

        driver.render(&updated, &initial).unwrap().expect_drawn();

        let commands = &driver.backend().commands[command_count..];
        let writes = &driver.backend().lines[write_count..];
        assert!(
            commands.contains(&TerminalCommand::Clear(ClearMode::CurrentLine)),
            "surgical update did not clear its changed row: {commands:?}"
        );
        assert!(
            !commands.contains(&TerminalCommand::Clear(ClearMode::FromCursorDown)),
            "surgical update fell back to a full redraw: {commands:?}"
        );
        assert_eq!(writes.len(), 1, "surgical update rewrote unchanged rows");
        assert_eq!(writes[0].spans[0].text(), "after");
    }

    /// A full-height volatile surface can move the existing transcript into
    /// native scrollback. Returning to a shorter live tail must restore the
    /// canonical cement rows, or the old transcript is replaced by a blank
    /// band above the composer.
    #[test]
    fn full_viewport_live_transition_restores_cemented_history() {
        fn cement(text: &str, id: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(id),
                ..RenderLine::new(Region::Cement, text)
            }
        }

        let size = Size::new(40, 6);
        let baseline = RenderFrame {
            lines: vec![
                cement("prompt", 1),
                cement("receipt", 2),
                RenderLine::new(Region::Live, "reasoning"),
                RenderLine::new(Region::Live, "state"),
                RenderLine::new(Region::Live, "composer"),
            ],
            cursor: None,
            viewport: size,
        };
        let full = RenderFrame {
            lines: vec![
                cement("prompt", 1),
                cement("receipt", 2),
                RenderLine::new(Region::Palette, "palette-1"),
                RenderLine::new(Region::Palette, "palette-2"),
                RenderLine::new(Region::Palette, "palette-3"),
                RenderLine::new(Region::Palette, "palette-4"),
                RenderLine::new(Region::Palette, "palette-5"),
                RenderLine::new(Region::Palette, "palette-6"),
            ],
            cursor: None,
            viewport: size,
        };
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&baseline, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&full, &baseline).unwrap().expect_drawn();
        let scrollback = driver.backend().scrollback_lines();
        driver.render(&baseline, &full).unwrap().expect_drawn();

        let visible = driver.backend().visible_lines();
        assert_eq!(driver.backend().scrollback_lines(), scrollback);
        assert_eq!(visible[0].trim(), "prompt");
        assert_eq!(visible[1].trim(), "receipt");
        assert_eq!(visible[2].trim(), "reasoning");
        assert_eq!(visible[4].trim(), "composer");
    }

    /// A volatile overlay covers the transcript and gives it back; it does not
    /// scroll it away. Evicting the rows it covers banks a copy in native
    /// scrollback that the restore then draws again — one duplicate per
    /// open/close cycle. The live block shrinking across the overlay (the state
    /// band goes away as the composer takes focus, which is what opening a
    /// palette does) is the second way a row comes back from scrollback: the
    /// restore anchors the block where the overlay found it rather than lower,
    /// where the freed rows would be filled from history.
    #[test]
    fn an_overlay_open_and_close_duplicates_no_transcript_row() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let size = Size::new(40, 8);
        let transcript: Vec<RenderLine> = (1..=6).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        // Taller than the pane, so the head is legitimately in scrollback
        // before the overlay opens at all.
        let before = frame_with(vec![
            RenderLine::new(Region::StateBand, "band"),
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);
        let overlay = frame_with(
            (1..=8)
                .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                .collect(),
        );
        // The band is gone: the live block is one row shorter than it was.
        let after = frame_with(vec![
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let banked = driver.backend().scrollback_lines().len();
        driver.render(&overlay, &before).unwrap().expect_drawn();
        assert_eq!(
            driver.backend().scrollback_lines().len(),
            banked,
            "opening the overlay scrolled the transcript it only covers"
        );
        driver.render(&after, &overlay).unwrap().expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=6 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated across the open/close: {seen:?}"
            );
        }
    }

    #[test]
    fn a_resize_under_an_overlay_restores_the_transcript_it_covered() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let before_size = Size::new(40, 8);
        let after_size = Size::new(40, 10);
        let transcript: Vec<RenderLine> = (1..=6).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>, viewport: Size| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport,
        };
        let before = frame_with(
            vec![
                RenderLine::new(Region::StateBand, "band"),
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            before_size,
        );
        // Taller than either pane, so the overlay covers the transcript at both
        // sizes and the close takes the restore path after the resize.
        let overlay = |viewport| {
            frame_with(
                (1..=12)
                    .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                    .collect(),
                viewport,
            )
        };
        // The band is gone, as it is whenever the composer takes focus, so the
        // anchor on close differs from the row the overlay covered.
        let after = frame_with(
            vec![
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            after_size,
        );

        let mut driver =
            FrameDriver::new(VirtualTerminal::new(before_size.width, before_size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver
            .render(&overlay(before_size), &before)
            .unwrap()
            .expect_drawn();

        driver
            .backend_mut()
            .resize(after_size.width, after_size.height);
        driver
            .render(&overlay(after_size), &overlay(before_size))
            .unwrap()
            .expect_drawn();
        driver
            .render(&after, &overlay(after_size))
            .unwrap()
            .expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=6 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated across a resize under the overlay: {seen:?}"
            );
        }
    }

    #[test]
    fn a_resize_under_an_overlay_keeps_transcript_that_outgrows_the_pane() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let before_size = Size::new(40, 8);
        let after_size = Size::new(40, 10);
        // More cement than fits above the composer at either size, so keeping
        // it requires native scrollback rather than only screen rows.
        let transcript: Vec<RenderLine> = (1..=12).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>, viewport: Size| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport,
        };
        let before = frame_with(
            vec![
                RenderLine::new(Region::StateBand, "band"),
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            before_size,
        );
        let overlay = |viewport| {
            frame_with(
                (1..=12)
                    .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                    .collect(),
                viewport,
            )
        };
        let after = frame_with(
            vec![
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            after_size,
        );

        let mut driver =
            FrameDriver::new(VirtualTerminal::new(before_size.width, before_size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver
            .render(&overlay(before_size), &before)
            .unwrap()
            .expect_drawn();

        driver
            .backend_mut()
            .resize(after_size.width, after_size.height);
        driver
            .render(&overlay(after_size), &overlay(before_size))
            .unwrap()
            .expect_drawn();
        driver
            .render(&after, &overlay(after_size))
            .unwrap()
            .expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=12 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated across a resize under the overlay: {seen:?}"
            );
        }
    }

    // The caller of `render_reflow_with_emission` prepares its own bounded
    // history, which may keep rows outside the row cap that a plain suffix
    // truncation would drop. A deferral is therefore reported and left with the
    // caller; the driver keeps no schedule that could replay it.
    #[test]
    fn a_deferred_reflow_is_reported_and_not_replayed_by_the_driver() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("cement{index:02}"))
            }
        }

        let size = Size::new(40, 8);
        let transcript: Vec<RenderLine> = (1..=6).map(cement).collect();
        let overlay = RenderFrame {
            lines: transcript
                .iter()
                .cloned()
                .chain(
                    (1..=8).map(|row| RenderLine::new(Region::Palette, format!("palette-{row}"))),
                )
                .collect(),
            cursor: None,
            viewport: size,
        };
        let closed = RenderFrame {
            lines: transcript
                .iter()
                .cloned()
                .chain([RenderLine::new(Region::InputChrome, "composer")])
                .collect(),
            cursor: None,
            viewport: size,
        };

        let mut driver = FrameDriver::new(TestBackend::new());
        let outcome = driver
            .render_reflow_with_emission(&overlay, EmissionState::default(), ReplayScope::Complete)
            .unwrap();
        assert_eq!(outcome, ReflowOutcome::Deferred);

        let emitted = driver.backend().commands.len();
        let outcome = driver.render(&closed, &overlay).unwrap();
        assert!(
            !driver.backend().commands[emitted..]
                .contains(&TerminalCommand::ClearVisibleAndScrollback),
            "the driver replayed the caller's deferred reflow with a policy of its own"
        );
        // Either the close placed itself or it asked the caller to reconstruct.
        // What it may not do is purge, which is the only way the deferred replay
        // could have been resumed here.
        assert!(matches!(
            outcome,
            FrameOutcome::Drawn | FrameOutcome::ReconstructionRequired(_)
        ));
    }

    // The placement, checked against the terminal and the canonical frame —
    // never against the sites that maintain it. Anything that scrolls the main
    // buffer moves rows between the three states, so agreeing with the sites
    // that bank deliberately makes it a proxy again, which is how `Coverage`
    // and `old_area.y` were both wrong.
    //
    // Both counts name *rows*, not lengths. A count that is right about how
    // many and wrong about which passes a length comparison and then loses the
    // transcript at the next restore, which is exactly how the geometry-derived
    // candidate failed; comparing the rows themselves is what rules that out.
    // Blank cement rows are kept on both sides, so they cannot be mistaken for
    // shell rows or for pane padding.
    fn assert_placement_matches_terminal(
        driver: &FrameDriver<VirtualTerminal>,
        frame: &RenderFrame,
        at: &str,
    ) {
        let canonical: Vec<String> = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
            .map(|line| line.plain_text().trim_end().to_string())
            .collect();
        let placement = driver.placement;
        let live_top = driver.viewport.area().y as usize;
        assert!(
            placement.displayed <= live_top,
            "{at}: {} displayed rows do not fit the {live_top} above the live block",
            placement.displayed
        );

        if !placement.canonical_prefix {
            return;
        }
        assert_eq!(
            placement.banked
                + placement.covered_before
                + placement.displayed
                + placement.covered_after,
            canonical.len(),
            "{at}: {placement:?} does not partition the {} rows placed",
            canonical.len()
        );
        let screen = driver.backend().visible_lines();
        let band: Vec<String> = screen[live_top - placement.displayed..live_top]
            .iter()
            .map(|row| row.trim_end().to_string())
            .collect();
        let band_start = placement.banked + placement.covered_before;
        assert_eq!(
            band,
            canonical[band_start..band_start + placement.displayed],
            "{at}: the band above the live block does not hold the rows `displayed` names"
        );

        let history: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .iter()
            .map(|row| row.trim_end().to_string())
            .collect();
        assert!(
            history.len() >= placement.banked,
            "{at}: {} rows claimed banked, native scrollback holds {}",
            placement.banked,
            history.len()
        );
        assert_eq!(
            history[history.len() - placement.banked..],
            canonical[..placement.banked],
            "{at}: native scrollback does not end with the rows `banked` names"
        );
    }

    #[test]
    fn eviction_accounting_tracks_appends_that_scroll_out_of_the_band() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("cement{index:02}"))
            }
        }

        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let mut previous = RenderFrame::default();
        for count in 1..=12u64 {
            let frame = RenderFrame {
                lines: (1..=count)
                    .map(cement)
                    .chain([
                        RenderLine::new(Region::InputChrome, "composer"),
                        RenderLine::new(Region::Status, "status"),
                    ])
                    .collect(),
                cursor: None,
                viewport: size,
            };
            driver.render(&frame, &previous).unwrap().expect_drawn();
            assert_placement_matches_terminal(
                &driver,
                &frame,
                &format!("after {count} cement rows"),
            );
            previous = frame;
        }
    }

    #[test]
    fn eviction_accounting_survives_an_overlay_open_and_close() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("cement{index:02}"))
            }
        }

        let size = Size::new(40, 6);
        let transcript: Vec<RenderLine> = (1..=8).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        let before = frame_with(vec![RenderLine::new(Region::InputChrome, "composer")]);
        let overlay = frame_with(
            (1..=6)
                .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                .collect(),
        );

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert_placement_matches_terminal(&driver, &before, "before the overlay");
        driver.render(&overlay, &before).unwrap().expect_drawn();
        assert_placement_matches_terminal(&driver, &overlay, "while covered");
        driver.render(&before, &overlay).unwrap().expect_drawn();
        assert_placement_matches_terminal(&driver, &before, "after the close");
    }

    // Cement can arrive while an overlay is up, and if the overlay is shorter
    // than the pane there are rows above it for the append to scroll through.
    // Those evictions are ordinary scrolling, not a call to the flush, and the
    // restore indexes the transcript by their count.
    #[test]
    fn eviction_accounting_tracks_cement_appended_while_an_overlay_is_up() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("cement{index:02}"))
            }
        }

        let size = Size::new(40, 12);
        let tail = || {
            [
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ]
        };
        let palette =
            || (1..=8).map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")));
        let idle = RenderFrame {
            lines: tail().into_iter().collect(),
            cursor: None,
            viewport: size,
        };
        // Shorter than the pane, so rows remain above it.
        let covered = RenderFrame {
            lines: palette().chain(tail()).collect(),
            cursor: None,
            viewport: size,
        };
        let cemented = RenderFrame {
            lines: (1..=4).map(cement).chain(palette()).chain(tail()).collect(),
            cursor: None,
            viewport: size,
        };

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&idle, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&covered, &idle).unwrap().expect_drawn();
        driver.render(&cemented, &covered).unwrap().expect_drawn();

        assert_placement_matches_terminal(&driver, &cemented, "cement appended under an overlay");
    }

    // Banking writes each row over whatever the frame being replaced left in
    // those cells, so a cement row shorter than the one beneath it keeps that
    // row's tail and the pair is banked as a single line. That is how a
    // volatile row reaches native scrollback inside a cement one, which no
    // count-based assertion sees: every cement row is still present.
    #[test]
    fn banking_a_short_cement_row_does_not_carry_the_row_beneath_it() {
        let size = Size::new(40, 4);
        let frame = |region: Region, live_rows: usize| RenderFrame {
            lines: (1..=5)
                .map(|index| RenderLine {
                    cement_id: Some(index),
                    ..RenderLine::new(Region::Cement, format!("c{index:02}"))
                })
                .chain(
                    (0..live_rows)
                        .map(|index| RenderLine::new(region, format!("long-volatile-row-{index}"))),
                )
                .collect(),
            cursor: None,
            viewport: size,
        };
        let before = frame(Region::InputChrome, 1);
        let covered = frame(Region::Palette, 4);
        let closed = frame(Region::Live, 4);

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&covered, &before).unwrap().expect_drawn();
        driver.render(&closed, &covered).unwrap().expect_drawn();

        let history: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .map(|row| row.trim_end().to_string())
            .collect();
        assert_eq!(history, ["c01", "c02", "c03", "c04", "c05"]);
    }

    // Closing an overlay redraws the cement it covered from the canonical
    // frame, which needs rows above the live block. A block that grew while the
    // overlay was up can leave none, and the covered rows were never banked —
    // the exemption that stops them being evicted on the way up is what makes
    // the restore responsible for them.
    //
    // The transcript spans both cases on purpose: rows 01-02 were already in
    // native scrollback before the overlay opened and must not be written
    // again, rows 03-05 were only ever on screen and have nowhere else to come
    // from.
    #[test]
    fn closing_an_overlay_over_a_grown_live_block_keeps_the_covered_transcript() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let size = Size::new(40, 4);
        let transcript: Vec<RenderLine> = (1..=5).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        // One live row, so three cement rows sit on screen and two have already
        // scrolled into native history.
        let before = frame_with(vec![RenderLine::new(Region::InputChrome, "composer")]);
        let overlay = frame_with(
            (1..=4)
                .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                .collect(),
        );
        // The live block grew across the overlay, so the restore has no rows
        // above it to redraw the covered transcript into.
        let after = frame_with(
            (1..=4)
                .map(|row| RenderLine::new(Region::Live, format!("answer-{row}")))
                .collect(),
        );

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&overlay, &before).unwrap().expect_drawn();
        driver.render(&after, &overlay).unwrap().expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=5 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated when the overlay closed: {seen:?}"
            );
        }
    }

    // Cement is durable and emitted once. A live block filling the viewport
    // leaves no rows above it, but the cement still has to reach native
    // scrollback — the watermark advances either way, so a frame that skips it
    // loses those rows for good.
    #[test]
    fn cement_pending_under_a_viewport_filling_live_block_still_reaches_scrollback() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let size = Size::new(40, 4);
        let frame = RenderFrame {
            lines: (1..=3)
                .map(cement)
                .chain((1..=5).map(|row| RenderLine::new(Region::Live, format!("liverow{row}"))))
                .collect(),
            cursor: None,
            viewport: size,
        };

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        // A second identical frame: the watermark has advanced, so nothing is
        // re-appended and whatever the first frame failed to emit is gone.
        driver.render(&frame, &frame).unwrap().expect_drawn();

        let history: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .iter()
            .map(|row| row.trim_end().to_string())
            .collect();
        // Exact, not a count: the flush scrolls rows through the viewport, so
        // banking blank padding or a stale live row is the way to get this
        // wrong while every cement row is still present.
        assert_eq!(
            history,
            vec![
                "uniquecement01".to_string(),
                "uniquecement02".to_string(),
                "uniquecement03".to_string()
            ],
            "history must hold the cement rows in order and nothing else"
        );
    }

    // A palette shorter than the pane still grows the live block, and the
    // transcript above it was scrolled into native history to make room — for
    // a surface that is about to close and give the room back.
    #[test]
    fn an_overlay_shorter_than_the_pane_does_not_scroll_the_transcript_away() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let size = Size::new(40, 30);
        let transcript: Vec<RenderLine> = (1..=20).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        let before = frame_with(vec![
            RenderLine::new(Region::StateBand, "band"),
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);
        // Shorter than the pane, so this never reaches the full-height path.
        // The composer sits below it, as it does whenever a palette is open.
        let overlay = frame_with(
            (1..=16)
                .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                .chain([
                    RenderLine::new(Region::InputChrome, "composer"),
                    RenderLine::new(Region::Status, "status"),
                ])
                .collect(),
        );
        let after = frame_with(vec![
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let banked = driver.backend().scrollback_lines().len();

        driver.render(&overlay, &before).unwrap().expect_drawn();
        assert_eq!(
            driver.backend().scrollback_lines().len(),
            banked,
            "opening the overlay scrolled the transcript it only covers"
        );

        driver.render(&after, &overlay).unwrap().expect_drawn();
        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=20 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated across the open/close: {seen:?}"
            );
        }
    }

    // An overlay shorter than the pane, over a transcript longer than it, with
    // the live block shrinking across the cycle: the state band goes as the
    // composer takes focus, so the block the close returns is not the one the
    // overlay covered. The close must still land it on the row the overlay
    // found it on, and lose or duplicate nothing.
    //
    // This does not show the saved anchor is what achieves that. Replacing it
    // with `None` passes here and everywhere else; see the Phase 4 finding in
    // `docs/plans/done/RENDER_COORDINATION_STATE_MACHINE.md`.
    #[test]
    fn a_shorter_overlay_returns_the_live_block_to_the_row_it_covered() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let size = Size::new(40, 12);
        let transcript: Vec<RenderLine> = (1..=20).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        let before = frame_with(vec![
            RenderLine::new(Region::StateBand, "band"),
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);
        let overlay = frame_with(
            (1..=6)
                .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                .chain([
                    RenderLine::new(Region::InputChrome, "composer"),
                    RenderLine::new(Region::Status, "status"),
                ])
                .collect(),
        );
        // The state band is gone once the composer takes focus, so the live
        // block the close returns is shorter than the one the overlay covered.
        let after = frame_with(vec![
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        assert!(
            !driver.backend().scrollback_lines().is_empty(),
            "the fixture must bank rows before the overlay opens"
        );
        assert!(
            !crate::driver::overlay_fills_viewport(&overlay),
            "the overlay must not fill the viewport, or it takes the other path"
        );
        let covered_top = driver.viewport.area().y;

        driver.render(&overlay, &before).unwrap().expect_drawn();
        driver.render(&after, &overlay).unwrap().expect_drawn();

        assert_eq!(
            driver.viewport.area().y,
            covered_top,
            "the close recomputed the anchor instead of returning the block \
             to the row the overlay covered"
        );
        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=20 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated across the open/close: {seen:?}"
            );
        }
    }

    // The caller's bounded replay keeps rows a plain suffix truncation would
    // drop — the runtime replays the root header outside its row cap. A deferral
    // must therefore leave no reflow the driver can finish on its own, or the
    // next update purges and replays that suffix, losing the header until the
    // caller's reconstruction repairs it.
    #[test]
    fn a_deferral_preserves_history_the_callers_replay_kept_outside_its_cap() {
        fn cement(index: u64, text: &str) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, text)
            }
        }

        let size = Size::new(40, 8);
        // What a bounded replay with a two-row cap produces: the header, then
        // the newest rows. A plain suffix of this drops the header.
        let prepared = [
            cement(1, "sessionheader"),
            cement(9, "tailrow09"),
            cement(10, "tailrow10"),
        ];
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: prepared.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        let overlay = frame_with(
            (1..=8)
                .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                .collect(),
        );
        let closed = frame_with(vec![
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);

        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 0),
        );
        assert_eq!(
            driver
                .render_reflow_with_emission(
                    &overlay,
                    EmissionState::default(),
                    ReplayScope::Complete
                )
                .unwrap(),
            ReflowOutcome::Deferred
        );

        driver.render(&closed, &overlay).unwrap().expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        assert_eq!(
            seen.iter().filter(|row| *row == "sessionheader").count(),
            1,
            "the closing update replayed a plain suffix and dropped the header: {seen:?}"
        );
    }

    // Filtering moves the live placement without reconstructing the
    // transcript, so the placement to return to is still the one the overlay
    // first covered.
    #[test]
    fn filtering_an_overlay_without_a_resize_keeps_the_transcript() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let size = Size::new(40, 8);
        let transcript: Vec<RenderLine> = (1..=12).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport: size,
        };
        let palette = |rows: usize| {
            frame_with(
                (1..=rows)
                    .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                    .collect(),
            )
        };
        let before = frame_with(vec![
            RenderLine::new(Region::StateBand, "band"),
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);
        let after = frame_with(vec![
            RenderLine::new(Region::InputChrome, "composer"),
            RenderLine::new(Region::Status, "status"),
        ]);

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver.render(&palette(10), &before).unwrap().expect_drawn();
        // Shorter than the original live block, so the placement moves.
        driver
            .render(&palette(2), &palette(10))
            .unwrap()
            .expect_drawn();
        driver
            .render(&palette(10), &palette(2))
            .unwrap()
            .expect_drawn();
        driver.render(&after, &palette(10)).unwrap().expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=12 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated by filtering without a resize: {seen:?}"
            );
        }
    }

    #[test]
    fn filtering_an_overlay_after_a_resize_keeps_the_transcript() {
        fn cement(index: u64) -> RenderLine {
            RenderLine {
                cement_id: Some(index),
                ..RenderLine::new(Region::Cement, format!("uniquecement{index:02}"))
            }
        }

        let before_size = Size::new(40, 8);
        let after_size = Size::new(40, 10);
        let transcript: Vec<RenderLine> = (1..=12).map(cement).collect();
        let frame_with = |live: Vec<RenderLine>, viewport: Size| RenderFrame {
            lines: transcript.iter().cloned().chain(live).collect(),
            cursor: None,
            viewport,
        };
        let palette = |rows: usize, viewport| {
            frame_with(
                (1..=rows)
                    .map(|row| RenderLine::new(Region::Palette, format!("palette-{row}")))
                    .collect(),
                viewport,
            )
        };
        let before = frame_with(
            vec![
                RenderLine::new(Region::StateBand, "band"),
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            before_size,
        );
        let after = frame_with(
            vec![
                RenderLine::new(Region::InputChrome, "composer"),
                RenderLine::new(Region::Status, "status"),
            ],
            after_size,
        );

        let mut driver =
            FrameDriver::new(VirtualTerminal::new(before_size.width, before_size.height));
        driver
            .render(&before, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        driver
            .render(&palette(12, before_size), &before)
            .unwrap()
            .expect_drawn();

        driver
            .backend_mut()
            .resize(after_size.width, after_size.height);
        driver
            .render(&palette(12, after_size), &palette(12, before_size))
            .unwrap()
            .expect_drawn();
        // Filtering shrinks the palette below the viewport, so the deferred
        // reconstruction runs while the overlay is still open.
        driver
            .render(&palette(4, after_size), &palette(12, after_size))
            .unwrap()
            .expect_drawn();
        driver
            .render(&palette(12, after_size), &palette(4, after_size))
            .unwrap()
            .expect_drawn();
        driver
            .render(&after, &palette(12, after_size))
            .unwrap()
            .expect_drawn();

        let seen: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|row| row.trim().to_string())
            .collect();
        for index in 1..=12 {
            let row = format!("uniquecement{index:02}");
            assert_eq!(
                seen.iter().filter(|seen| **seen == row).count(),
                1,
                "{row} was lost or duplicated by filtering after a resize: {seen:?}"
            );
        }
    }

    /// A live block that fills the viewport is redrawn from row zero, so the
    /// relative path's erase would cover the entire display — which an
    /// xterm-family terminal performs by moving the visible rows into native
    /// scrollback, not by discarding them. Every repaint of a long streamed
    /// answer then appended another copy of it to the transcript.
    #[test]
    fn a_full_viewport_relative_repaint_leaks_no_rows_into_scrollback() {
        fn frame(rows: usize, size: Size) -> RenderFrame {
            RenderFrame {
                lines: (0..rows)
                    .map(|row| RenderLine::new(Region::Live, format!("uniqueliverow{row:02}")))
                    .collect(),
                cursor: Some(CursorTarget {
                    rows_up: 0,
                    column: 0,
                }),
                viewport: size,
            }
        }

        let size = Size::new(40, 6);
        let filled = frame(6, size);
        let shorter = frame(5, size);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));

        driver
            .render(&filled, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        // The block shrinks by a row and grows back, the shape a spinner row
        // arriving and leaving produces mid-stream. Both are relative repaints.
        driver.render(&shorter, &filled).unwrap().expect_drawn();
        driver.render(&filled, &shorter).unwrap().expect_drawn();

        let leaked: Vec<String> = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .filter(|row| !row.trim().is_empty())
            .collect();
        assert!(
            leaked.is_empty(),
            "live rows reached scrollback: {leaked:?}"
        );
        let visible = driver.backend().visible_lines();
        for row in 0..6 {
            assert_eq!(
                visible[row].trim(),
                format!("uniqueliverow{row:02}"),
                "row {row} was not restored: {visible:?}"
            );
        }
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

        let size = Size::new(40, 3);
        let initial = RenderFrame {
            lines: vec![
                line(Region::Cement, "old-visible", Some(1)),
                line(Region::Live, "live-1", None),
                line(Region::Live, "live-2", None),
            ],
            cursor: Some(CursorTarget {
                rows_up: 0,
                column: 0,
            }),
            viewport: size,
        };
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver
            .render(&initial, &RenderFrame::default())
            .unwrap()
            .expect_drawn();

        let resized = RenderFrame {
            lines: vec![
                line(Region::Cement, "old-visible", Some(1)),
                line(Region::Cement, "new-1", Some(2)),
                line(Region::Cement, "new-2", Some(3)),
                line(Region::Cement, "new-3", Some(4)),
                line(Region::Live, "live-1", None),
                line(Region::Live, "live-2", None),
            ],
            cursor: Some(CursorTarget {
                rows_up: 0,
                column: 0,
            }),
            viewport: size,
        };
        driver.render(&resized, &initial).unwrap().expect_drawn();
        driver.render(&resized, &resized).unwrap().expect_drawn();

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
            cursor: Some(CursorTarget {
                rows_up: 1,
                column: 2,
            }),
            viewport: Size::new(40, 8),
        }
    }

    #[test]
    fn every_reflow_backend_failure_attempts_terminal_cleanup() {
        let frame = cleanup_reflow_frame();
        let mut successful = FrameDriver::with_viewport(
            FailingBackend::default(),
            frame.viewport,
            Position::new(0, 0),
        );
        successful
            .render_reflow_with_emission(
                &frame,
                complete_emission_state(&frame),
                ReplayScope::Complete,
            )
            .unwrap();
        let boundary_count = successful.backend().boundaries.len();

        for fail_at in 0..boundary_count {
            let mut driver = FrameDriver::with_viewport(
                FailingBackend::failing_at(fail_at),
                frame.viewport,
                Position::new(0, 0),
            );
            let error = driver
                .render_reflow_with_emission(
                    &frame,
                    complete_emission_state(&frame),
                    ReplayScope::Complete,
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
