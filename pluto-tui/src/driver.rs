//! The frame driver (`FrameDriver`): renders a compiled `RenderFrame`
//! onto any `Backend` — the production `CrosstermBackend`, or the
//! `VirtualTerminal` model under test. It uses a surgical in-place update when
//! the live block is stable, otherwise a full redraw or explicit reflow, with
//! scrollback planned by the watermark in `frame::plan_scrollback`.

use crate::backend::{Backend, ClearMode, TerminalCommand};
use crate::frame::{EmissionState, complete_emission_state, plan_scrollback};
use crate::geometry::capped_u16;
use crate::geometry::{InlineViewport, Position, Rect, Size};
use crate::render::{
    CursorTarget, ReflowOutcome, Region, RenderFrame, RenderIntent, RenderLine, ReplayScope,
    ScrollbackPlan, encode_line,
};

/// Renders a compiled frame onto any `Backend`. This
/// selects a surgical in-place update when the live block is stable; otherwise
/// it redraws (rewind → emit append++live_tail, erasing row by row → park).
///
/// The driver is generic over the terminal boundary: line content goes through
/// `Backend::write` (one structured `RenderLine` per body row, advanced with
/// `TerminalCommand::NewLine` between rows — never after the final row), while
/// cursor/screen state goes through `Backend::command`. Tests bind it to
/// `VirtualTerminal`; `CrosstermBackend` is the production shape.
#[derive(Debug)]
pub struct FrameDriver<B> {
    backend: B,
    emission: EmissionState,
    pending_resize: bool,
    viewport: InlineViewport,
    resize_reflow_max_rows: Option<usize>,
    /// What the transcript looked like when a volatile overlay covered it.
    covered: Option<Coverage>,
    /// How much of the transcript is already in native scrollback.
    banked: BankedHistory,
}

/// What native scrollback holds, for the one question the restore asks of it:
/// how much of the transcript is already there.
///
/// `rows` is an offset into *the sequence the terminal actually holds*, which
/// is the canonical transcript only while `canonical_prefix` is true. Ordinary
/// appends keep that true — they extend the prefix. A bounded replay does not:
/// `render_history_tail` keeps the root header and truncates the middle, so
/// what the terminal holds is neither a prefix nor a suffix of the canonical
/// rows, and `canonical[rows..]` names rows that are not the ones in history.
///
/// Resetting the count at a purge is therefore not enough on its own. A purge
/// that replays the whole transcript restores the prefix relationship; one that
/// replays a bounded subset breaks it, and until something replays in full
/// again no consumer may index the canonical transcript by this count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BankedHistory {
    rows: usize,
    canonical_prefix: bool,
}

impl Default for BankedHistory {
    fn default() -> Self {
        // Empty scrollback is a prefix of every transcript.
        Self {
            rows: 0,
            canonical_prefix: true,
        }
    }
}

impl BankedHistory {
    /// Rows evicted in scroll order, extending the sequence already there.
    fn evicted(&mut self, rows: usize) {
        self.rows = self.rows.saturating_add(rows);
    }

    /// A purge emptied scrollback and replayed `replayed` rows, leaving
    /// `on_screen` of them visible.
    ///
    /// `scope` comes from whoever owns the replay. It cannot be derived here: a
    /// bounded replay is compiled from already-truncated history, so its row
    /// count matches the frame's cement count exactly as a complete one does.
    fn reconstructed(&mut self, replayed: usize, scope: ReplayScope, on_screen: usize) {
        self.rows = replayed.saturating_sub(on_screen);
        self.canonical_prefix = scope == ReplayScope::Complete;
    }

    /// How much of `canonical` the restore may treat as already in history.
    ///
    /// `None` when scrollback holds a sequence the canonical rows cannot index,
    /// which is a reason to reconstruct rather than restore.
    fn canonical_offset(&self) -> Option<usize> {
        self.canonical_prefix.then_some(self.rows)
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

impl<B: Backend> FrameDriver<B> {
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
            covered: None,
            banked: BankedHistory::default(),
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
            return self.render_explicit(frame, &[], None);
        }
        if intent == RenderIntent::ResizeReflow {
            if overlay_fills_viewport(frame) {
                return self.defer_reflow(frame);
            }
            let history = frame
                .lines
                .iter()
                .filter(|line| line.region == Region::Cement)
                .collect::<Vec<_>>();
            let history = match self.resize_reflow_max_rows {
                Some(limit) => &history[history.len().saturating_sub(limit)..],
                None => history.as_slice(),
            };
            // This branch applies its own row cap, so it knows directly
            // whether it left anything out.
            let scope = if history.len() == cement_rows(frame) {
                ReplayScope::Complete
            } else {
                ReplayScope::Bounded
            };
            let result = self.render_explicit(frame, history, Some(scope));
            if result.is_ok() {
                self.emission = complete_emission_state(frame);
                self.pending_resize = false;
            }
            return result;
        }

        let plan = plan_scrollback(frame, self.emission);

        let prev_live = live_lines(prev);
        let next_live = live_lines(frame);
        // Remember where the transcript sat the moment an overlay first covers
        // it, so closing the overlay can put it back there rather than
        // wherever the canonical history would place it now.
        let covered = self.covered;
        // Keyed on an overlay appearing, not on it growing to fill the
        // viewport: filtering moves the live placement without reconstructing
        // the transcript, so the row to return to is still the one the overlay
        // first covered. Reconstruction is the only thing that invalidates it,
        // and `render_explicit` re-establishes it there.
        let covers = next_live
            .iter()
            .any(|line| line.region.is_volatile_overlay());
        if !covers {
            self.covered = None;
        } else if !prev_live
            .iter()
            .any(|line| line.region.is_volatile_overlay())
            && !prev_live.is_empty()
        {
            // Only a surface that covers a frame already on screen has a
            // placement to put back. One that is up from the very first render
            // covered nothing, and the canonical anchor is all there is.
            self.covered = Some(Coverage {
                top: self.viewport.area().y,
                cement_rows: cement_rows(frame),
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
        let closes_overlay =
            overlay_is_restored_on_close(prev_live) && !overlay_is_restored_on_close(next_live);
        if closes_overlay {
            let history = frame
                .lines
                .iter()
                .filter(|line| line.region == Region::Cement)
                .collect::<Vec<_>>();
            if !history.is_empty() {
                // Restoring places `history[banked..]`, which needs scrollback
                // to be a prefix of these rows. After a bounded replay it holds
                // a sequence they cannot index, and treating that as "nothing
                // banked" redraws the retained history under itself. Rebuild
                // instead: a purge is the one operation that does not depend on
                // knowing what is already there.
                let result = match self.banked.canonical_offset() {
                    Some(banked) => self.render_visible_reflow(frame, &history, covered, banked),
                    // Rebuilding from the canonical frame, so scrollback is a
                    // prefix of it again afterwards.
                    None => self.render_explicit(frame, &history, Some(ReplayScope::Complete)),
                };
                if result.is_ok() {
                    self.emission = complete_emission_state(frame);
                    self.pending_resize = false;
                }
                return result;
            }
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
        self.pending_resize = false;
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
        Ok(())
    }

    pub fn render_reflow_with_emission(
        &mut self,
        frame: &RenderFrame,
        emission: EmissionState,
        scope: ReplayScope,
    ) -> Result<ReflowOutcome, B::Error> {
        // Deferring hands the reconstruction to the caller, so the driver gives
        // up its own pending reflow with it. Leaving it armed lets the next
        // ordinary update promote itself into the driver's reflow branch, whose
        // plain suffix of the frame's cement drops whatever the caller keeps
        // outside its row cap — the reconstruction the caller then performs
        // repairs that, but only after it has already happened.
        if overlay_fills_viewport(frame) {
            self.render_explicit(frame, &[], None)?;
            self.pending_resize = false;
            return Ok(ReflowOutcome::Deferred);
        }
        let history = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
            .collect::<Vec<_>>();
        self.render_explicit(frame, &history, Some(scope))?;
        self.emission = emission;
        self.pending_resize = false;
        Ok(ReflowOutcome::Reconstructed)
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
    fn bank_rows(&mut self, rows: &[&RenderLine], viewport: Size) -> Result<(), B::Error> {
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
        self.banked.evicted(rows.len());
        self.backend.command(TerminalCommand::ResetScrollRegion)
    }

    /// Repaint an overlay at the new size and leave the resize pending.
    ///
    /// The reflow purges native scrollback and replays the transcript into the
    /// rows above the live block. An overlay filling the viewport leaves none,
    /// so the replay writes nothing and the purged history is not restored.
    /// The frame that closes the overlay has room, and `pending_resize`
    /// promotes it to the reflow this one skipped.
    fn defer_reflow(&mut self, frame: &RenderFrame) -> Result<(), B::Error> {
        let result = self.render_explicit(frame, &[], None);
        if result.is_ok() {
            self.pending_resize = true;
        }
        result
    }

    /// Restore the visible canonical transcript after a full-height volatile
    /// overlay closes, without clearing or appending native scrollback. The
    /// surface may already have pushed cement rows into scrollback; direct
    /// writes to the visible rows rebuild the screen while preserving that
    /// append-only history.
    fn render_visible_reflow(
        &mut self,
        frame: &RenderFrame,
        history: &[&RenderLine],
        covered: Option<Coverage>,
        already_banked: usize,
    ) -> Result<(), B::Error> {
        let live = live_lines(frame);
        let old_area = self.viewport.area();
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
        );
        let area = self.viewport.area();
        let floor = self.viewport.shell_floor().min(area.y);
        // What fits above the live block. The rest was covered and has no
        // other way back — the exemption that stops those rows being evicted
        // on the way up is what makes this restore responsible for them — so
        // it is banked rather than dropped.
        let capacity = area.y.saturating_sub(floor) as usize;
        let banked_now = placeable.len().saturating_sub(capacity);
        let overflowed = placeable[..banked_now].to_vec();
        let visible_history = placeable[banked_now..].iter();
        let history_top = area
            .y
            .saturating_sub(capped_u16(placeable.len() - banked_now))
            .max(floor);
        let clear_top = old_area.y.min(area.y).min(history_top);
        let clear_bottom = frame.viewport.height.max(1);

        self.transaction(|this| {
            // Before the repaint: banking scrolls the viewport, so anything
            // drawn first would be carried into history with it.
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
        let purging = purge.is_some();
        let mut clipped = if purging {
            self.viewport
                .layout_after_purge(frame.viewport, live.len(), history.len())
        } else {
            self.viewport
                .layout(frame.viewport, live.len(), history.len())
        };
        let mut area = self.viewport.area();
        // A palette close can shrink the live region by several rows while a
        // model-change event adds only one or two cement rows. The ordinary
        // anchor reserves that entire vacated band, producing visible blanks
        // between the durable event and the composer. Fill the new cement at
        // the old live top, then place the remaining live rows immediately
        // after it; no native history is replayed or discarded.
        let inline_rows = if purging {
            0
        } else {
            cement_inline_rows(history.len(), area.y, old_area.y)
        };
        let compact_top = old_area.y.saturating_add(capped_u16(inline_rows));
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
            // Scrollback was emptied and this sequence replayed into it. When
            // it is the whole transcript the prefix relationship holds again;
            // when a caller bounded it, no canonical offset describes what the
            // terminal now holds.
            self.banked.reconstructed(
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

            if !purging && !history.is_empty() {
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
            let restored_when_it_closes = overlay_is_restored_on_close(live);
            let shrink_rows = if purging || restored_when_it_closes {
                0
            } else {
                old_area.y.saturating_sub(area.y)
            };
            if shrink_rows > 0 && old_area.y > 0 {
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: old_area.y,
                })?;
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: old_area.y.saturating_sub(1),
                })?;
                for _ in 0..shrink_rows {
                    this.backend.command(TerminalCommand::NewLine)?;
                }
                this.backend.command(TerminalCommand::ResetScrollRegion)?;
            }

            // Growth repair: when the live block shrank, the region absorbed
            // the just-cleared old live rows. Write the head of the append
            // into that vacated band in place (no scroll) so no eviction can
            // emit blank rows, and only scroll for the remaining lines, whose
            // evictions are genuine cement in scroll order.
            for (index, line) in history.iter().take(inline_rows).enumerate() {
                this.backend.command(TerminalCommand::MoveTo {
                    column: 0,
                    row: old_area.y.saturating_add(capped_u16(index)),
                })?;
                this.backend.write(line)?;
            }
            let scrolled = &history[inline_rows..];

            // A live block filling the viewport leaves no band above it to
            // scroll cement through, but the watermark advances regardless, so
            // skipping the emission loses those rows for good. Scroll them
            // through the whole viewport instead and flush the tail past row
            // zero, then let the live write below repaint over the blanks.
            // An overlay is exempt: its covered rows are redrawn on close.
            if !scrolled.is_empty() && area.y == 0 && !restored_when_it_closes && !purging {
                this.bank_rows(scrolled, frame.viewport)?;
            }

            if !scrolled.is_empty() && area.y > 0 {
                this.backend.command(TerminalCommand::SetScrollRegion {
                    top: 0,
                    bottom: area.y,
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
                for (index, line) in scrolled.iter().enumerate() {
                    if index > 0 || !purging {
                        this.backend.command(TerminalCommand::NewLine)?;
                    }
                    this.backend.write(line)?;
                }
                if !purging {
                    // One `NewLine` per row written, each evicting the oldest
                    // row the band still held, in scroll order.
                    this.banked.evicted(scrolled.len());
                }
            }
            this.backend.command(TerminalCommand::ResetScrollRegion)?;

            let (clear_top, clear_bottom) = if purging {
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
    use crate::frame::{EmissionState, complete_emission_state};
    use crate::geometry::{Position, Size};
    use crate::render::{
        CursorTarget, ReflowOutcome, Region, RenderFrame, RenderLine, ReplayScope,
    };
    use crate::term::VirtualTerminal;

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

    // Appending past the band: the rows that no longer fit move into history in
    // order, and the band shows the tail.
    #[test]
    fn transition_append_past_the_band_banks_the_head_and_shows_the_tail() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let frame = transcript_frame(size, 8, &["composer"], false);

        driver.render(&frame, &RenderFrame::default()).unwrap();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, ["c01", "c02", "c03"], "history after the append");
        assert_eq!(
            screen,
            ["c04", "c05", "c06", "c07", "c08", "composer"],
            "screen after the append"
        );
        assert_eq!(driver.banked.rows, 3, "rows the driver believes it banked");
    }

    // Growing the live block displaces transcript rows. They belong in history,
    // in order, and the count has to follow them.
    #[test]
    fn transition_live_growth_banks_the_rows_it_displaces() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 4, &["composer"], false);
        let grown = transcript_frame(size, 4, &["a", "b", "c", "d"], false);

        driver.render(&settled, &RenderFrame::default()).unwrap();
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
        assert_eq!(driver.banked.rows, 0);

        driver.render(&grown, &settled).unwrap();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, ["c01", "c02"], "rows the growth displaced");
        assert_eq!(
            screen,
            ["c03", "c04", "a", "b", "c", "d"],
            "screen after growth"
        );
        assert_eq!(driver.banked.rows, 2, "rows the driver believes it banked");
    }

    // Covering is not eviction. An overlay leaves history exactly as it was;
    // the rows it hides are neither banked nor displayed until it closes.
    #[test]
    fn transition_opening_an_overlay_leaves_history_untouched() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 8, &["composer"], false);
        let covered = transcript_frame(size, 8, &["p1", "p2", "p3", "p4", "p5", "p6"], true);

        driver.render(&settled, &RenderFrame::default()).unwrap();

        driver.render(&covered, &settled).unwrap();

        let (history, screen) = terminal_state(&driver);
        // Stated, not carried over from the previous capture: comparing output
        // with output passes when both are wrong the same way.
        assert_eq!(
            history,
            ["c01", "c02", "c03"],
            "covering must not bank the rows it hides"
        );
        assert_eq!(screen, ["p1", "p2", "p3", "p4", "p5", "p6"]);
        assert_eq!(driver.banked.rows, 3, "the count is unchanged by covering");
    }

    // Closing puts back exactly what was covered, and nothing that is already
    // in history.
    #[test]
    fn transition_closing_an_overlay_restores_exactly_the_covered_rows() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let settled = transcript_frame(size, 8, &["composer"], false);
        let covered = transcript_frame(size, 8, &["p1", "p2", "p3", "p4", "p5", "p6"], true);

        driver.render(&settled, &RenderFrame::default()).unwrap();
        driver.render(&covered, &settled).unwrap();
        driver.render(&settled, &covered).unwrap();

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
        assert_eq!(driver.banked.rows, 3, "the close banks nothing");
    }

    // A nonzero startup floor means rows above the block belong to the shell.
    // Scrolling them into history is allowed; counting them as transcript is
    // not — the restore then skips that many real rows.
    #[test]
    fn transition_a_startup_floor_banks_no_transcript_rows() {
        let size = Size::new(40, 8);
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(size.width, size.height),
            size,
            Position::new(0, 2),
            None,
        );
        let frame = transcript_frame(size, 5, &["composer"], false);

        driver.render(&frame, &RenderFrame::default()).unwrap();

        let (history, screen) = terminal_state(&driver);
        assert_eq!(
            screen,
            ["c01", "c02", "c03", "c04", "c05", "composer", "", ""],
            "every transcript row fits above the block"
        );
        // Exact: `all(is_empty)` also accepts an empty history, which would be
        // a different behaviour passing the same assertion.
        assert_eq!(history, ["", ""], "the two shell rows, and nothing else");
        assert_eq!(
            driver.banked.rows, 0,
            "no transcript row reached history, so none may be counted"
        );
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

        driver.render(&idle, &RenderFrame::default()).unwrap();
        driver.render(&covered, &idle).unwrap();
        driver.render(&cemented, &covered).unwrap();

        // Covered is the third state: these rows are on neither side, and the
        // count must not claim them.
        let (history, screen) = terminal_state(&driver);
        assert_eq!(history, Vec::<String>::new(), "covered rows are not banked");
        assert_eq!(screen, ["p1", "p2", "p3", "p4", "p5", "p6"]);
        assert_eq!(
            driver.banked.rows, 0,
            "nothing reached history while covered"
        );

        driver.render(&closed, &cemented).unwrap();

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
        assert_eq!(driver.banked.rows, 0);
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

        driver.render(&settled, &RenderFrame::default()).unwrap();
        assert_eq!(
            driver.banked.rows, 3,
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
            driver.banked.rows, 7,
            "counted against the replay, not carried over from the three before"
        );
        assert!(driver.banked.canonical_offset().is_some());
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
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(40, 12),
            size,
            Position::new(0, 2),
            None,
        );
        let frame = accounting_frame(size, 1, 5, 1, false);
        driver.render(&frame, &RenderFrame::default()).unwrap();
        eprintln!(
            "banked={:?} history={:?} screen={:?}",
            driver.banked,
            driver.backend().scrollback_lines(),
            driver.backend().visible_lines()
        );
        assert_banked_matches_scrollback(&driver, "initial shell floor");
    }

    #[test]
    fn live_growth_evictions_are_counted() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let initial = accounting_frame(size, 1, 4, 1, false);
        let grown = accounting_frame(size, 1, 4, 4, false);
        driver.render(&initial, &RenderFrame::default()).unwrap();
        driver.render(&grown, &initial).unwrap();
        eprintln!(
            "banked={:?} history={:?}",
            driver.banked,
            driver.backend().scrollback_lines()
        );
        assert_banked_matches_scrollback(&driver, "after live growth");
    }

    #[test]
    fn an_unknown_offset_reconstructs_instead_of_restoring() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let frame = accounting_frame(size, 1, 10, 1, false);
        driver
            .render_with_intent(
                &frame,
                &RenderFrame::default(),
                crate::render::RenderIntent::ResizeReflow,
                Some(8),
            )
            .unwrap();
        assert!(
            driver.banked.canonical_offset().is_none(),
            "a bounded replay leaves no offset into the canonical rows"
        );

        let covered = accounting_frame(size, 1, 10, 6, true);
        driver.render(&covered, &frame).unwrap();
        driver.render(&frame, &covered).unwrap();

        let after = driver.backend().scrollback_lines();
        assert_eq!(after.iter().filter(|row| row.trim() == "c03").count(), 1);
        // The close rebuilt from the canonical frame, so scrollback is a prefix
        // of it again. Without this the branch can declare its own
        // reconstruction bounded and every later close rebuilds too: the rows
        // above are already correct, so nothing else here notices.
        assert_eq!(
            driver.banked.canonical_offset(),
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
        assert!(driver.banked.canonical_offset().is_none());

        driver
            .render_reflow_with_emission(
                &canonical,
                complete_emission_state(&canonical),
                ReplayScope::Complete,
            )
            .unwrap();
        assert!(
            driver.banked.canonical_offset().is_some(),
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
            driver.banked,
            driver.backend().scrollback_lines()
        );
        assert!(driver.banked.canonical_offset().is_none());
    }

    #[test]
    fn growth_then_overlay_close_keeps_each_cement_row_once() {
        let size = Size::new(40, 6);
        let mut driver = FrameDriver::new(VirtualTerminal::new(40, 6));
        let initial = accounting_frame(size, 1, 4, 1, false);
        let grown = accounting_frame(size, 1, 4, 4, false);
        let overlay = accounting_frame(size, 1, 4, 6, true);
        driver.render(&initial, &RenderFrame::default()).unwrap();
        driver.render(&grown, &initial).unwrap();
        driver.render(&overlay, &grown).unwrap();
        driver.render(&grown, &overlay).unwrap();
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
        driver.render(&initial, &RenderFrame::default()).unwrap();
        let command_count = driver.backend().commands.len();
        let write_count = driver.backend().lines.len();

        driver.render(&updated, &initial).unwrap();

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
        driver.render(&baseline, &RenderFrame::default()).unwrap();
        driver.render(&full, &baseline).unwrap();
        let scrollback = driver.backend().scrollback_lines();
        driver.render(&baseline, &full).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        let banked = driver.backend().scrollback_lines().len();
        driver.render(&overlay, &before).unwrap();
        assert_eq!(
            driver.backend().scrollback_lines().len(),
            banked,
            "opening the overlay scrolled the transcript it only covers"
        );
        driver.render(&after, &overlay).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        driver.render(&overlay(before_size), &before).unwrap();

        driver.on_resize();
        driver
            .backend_mut()
            .resize(after_size.width, after_size.height);
        driver
            .render(&overlay(after_size), &overlay(before_size))
            .unwrap();
        driver.render(&after, &overlay(after_size)).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        driver.render(&overlay(before_size), &before).unwrap();

        driver.on_resize();
        driver
            .backend_mut()
            .resize(after_size.width, after_size.height);
        driver
            .render(&overlay(after_size), &overlay(before_size))
            .unwrap();
        driver.render(&after, &overlay(after_size)).unwrap();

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
    // history, which may keep rows outside the row cap that the driver's plain
    // suffix truncation would drop. A deferral must therefore be reported, not
    // resumed by the driver.
    #[test]
    fn a_deferred_reflow_does_not_resume_through_the_drivers_own_history_policy() {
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
        // The resize notification is what arms the driver's own reflow, so
        // without it this cannot observe the driver taking the handoff over.
        driver.on_resize();
        let outcome = driver
            .render_reflow_with_emission(&overlay, EmissionState::default(), ReplayScope::Complete)
            .unwrap();
        assert_eq!(outcome, ReflowOutcome::Deferred);

        let emitted = driver.backend().commands.len();
        driver.render(&closed, &overlay).unwrap();
        assert!(
            !driver.backend().commands[emitted..]
                .contains(&TerminalCommand::ClearVisibleAndScrollback),
            "the driver resumed the caller's reflow with its own replay policy"
        );
    }

    // `banked.rows` counts evictions and the restore indexes the transcript
    // with it. Anything that scrolls the main buffer evicts — ordinary appends
    // through the band above the live block, the flush, the repair scrolls — so
    // counting only the sites that bank deliberately makes it a proxy again,
    // which is how `Coverage` and `old_area.y` were wrong.
    //
    // Checked against the terminal rather than against those sites: while
    // scrollback is a canonical prefix, its length is what the count must equal.
    fn assert_banked_matches_scrollback(driver: &FrameDriver<VirtualTerminal>, at: &str) {
        if !driver.banked.canonical_prefix {
            return;
        }
        let actual = driver
            .backend()
            .scrollback_lines()
            .iter()
            .filter(|row| !row.trim().is_empty())
            .count();
        assert_eq!(
            driver.banked.rows, actual,
            "{at}: counted {} evictions, native scrollback holds {actual} rows",
            driver.banked.rows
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
            driver.render(&frame, &previous).unwrap();
            assert_banked_matches_scrollback(&driver, &format!("after {count} cement rows"));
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
        driver.render(&before, &RenderFrame::default()).unwrap();
        assert_banked_matches_scrollback(&driver, "before the overlay");
        driver.render(&overlay, &before).unwrap();
        assert_banked_matches_scrollback(&driver, "while covered");
        driver.render(&before, &overlay).unwrap();
        assert_banked_matches_scrollback(&driver, "after the close");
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
        driver.render(&idle, &RenderFrame::default()).unwrap();
        driver.render(&covered, &idle).unwrap();
        driver.render(&cemented, &covered).unwrap();

        assert_banked_matches_scrollback(&driver, "cement appended under an overlay");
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
        driver.render(&before, &RenderFrame::default()).unwrap();
        driver.render(&covered, &before).unwrap();
        driver.render(&closed, &covered).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        driver.render(&overlay, &before).unwrap();
        driver.render(&after, &overlay).unwrap();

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
        driver.render(&frame, &RenderFrame::default()).unwrap();
        // A second identical frame: the watermark has advanced, so nothing is
        // re-appended and whatever the first frame failed to emit is gone.
        driver.render(&frame, &frame).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        let banked = driver.backend().scrollback_lines().len();

        driver.render(&overlay, &before).unwrap();
        assert_eq!(
            driver.backend().scrollback_lines().len(),
            banked,
            "opening the overlay scrolled the transcript it only covers"
        );

        driver.render(&after, &overlay).unwrap();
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

    // The caller's bounded replay may keep rows the driver's row cap would
    // drop — the runtime replays the root header outside it. A deferral must
    // therefore leave no driver-owned reflow armed, or the next update purges
    // and replays a plain suffix, losing the header until the caller's
    // reconstruction repairs it.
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
            Some(2),
        );
        driver.on_resize();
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

        driver.render(&closed, &overlay).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        driver.render(&palette(10), &before).unwrap();
        // Shorter than the original live block, so the placement moves.
        driver.render(&palette(2), &palette(10)).unwrap();
        driver.render(&palette(10), &palette(2)).unwrap();
        driver.render(&after, &palette(10)).unwrap();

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
        driver.render(&before, &RenderFrame::default()).unwrap();
        driver.render(&palette(12, before_size), &before).unwrap();

        driver.on_resize();
        driver
            .backend_mut()
            .resize(after_size.width, after_size.height);
        driver
            .render(&palette(12, after_size), &palette(12, before_size))
            .unwrap();
        // Filtering shrinks the palette below the viewport, so the deferred
        // reconstruction runs while the overlay is still open.
        driver
            .render(&palette(4, after_size), &palette(12, after_size))
            .unwrap();
        driver
            .render(&palette(12, after_size), &palette(4, after_size))
            .unwrap();
        driver.render(&after, &palette(12, after_size)).unwrap();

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

        driver.render(&filled, &RenderFrame::default()).unwrap();
        // The block shrinks by a row and grows back, the shape a spinner row
        // arriving and leaving produces mid-stream. Both are relative repaints.
        driver.render(&shorter, &filled).unwrap();
        driver.render(&filled, &shorter).unwrap();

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
            cursor: Some(CursorTarget {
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
            Some(10_000),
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
                Some(10_000),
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
