use std::time::{Duration, Instant};

use anyhow::Result;

use crate::ui::components::transcript::TranscriptHistoryState;
use crate::ui::state::UiState;
use pluto_tui::backend::{Backend, CrosstermBackend};
use pluto_tui::driver::{FrameDriver, overlay_fills_viewport};
use pluto_tui::frame::{FrameCompiler, PartialHistory};
use pluto_tui::geometry::{Position, Size, inline_content_width};
use pluto_tui::render::{FrameOutcome, ReflowOutcome, RenderFrame, RenderIntent};
use pluto_tui::theme::Theme;

#[cfg(test)]
mod program_status_tests;

/// The active render pipeline. Built from the new `FrameCompiler` +
/// `FrameDriver` path only.
///
/// Generic over the backend so the coordination this type owns — the
/// reconstruction request it answers, the replay policy it applies, the deferral
/// it keeps — can be driven against a virtual terminal. Production instantiates
/// it at `CrosstermBackend<Stdout>`, which is the default, so no call site names
/// the parameter.
pub(crate) struct ActiveRenderer<B: Backend = CrosstermBackend<std::io::Stdout>> {
    compiler: FrameCompiler,
    driver: FrameDriver<B>,
    previous: RenderFrame,
    reflow: TranscriptReflowState,
    resize_reflow_max_rows: Option<usize>,
    /// How many times `reconstruct` has been entered.
    ///
    /// The cost of a reconstruction is a bounded history formatted and
    /// replayed, and entering the path is what spends it — so "a blocked
    /// request is not retried" has to be counted here, not at the terminal: a
    /// deferred attempt formats the replay and purges nothing, so a backend
    /// counting purges cannot see it. Read by the coordination tests and by
    /// `profile_blocked_reflow_workload`.
    reconstruction_entries: usize,
    /// Facts from the last canonical frame successfully placed in the
    /// terminal. Settled history is append-only, so ordinary frames can skip
    /// formatting it until one of these facts changes.
    rendered_history: Option<RenderedHistory>,
    last_status: Option<pluto_tui::program_status::State>,
}

#[derive(Debug, Clone, Copy)]
struct RenderedHistory {
    transcript: TranscriptHistoryState,
    layout: crate::ui::screen::statusline::UiLayout,
    activity_detail: crate::ui::transcript::ActivityDetail,
    overlay_active: bool,
    /// The terminal width these row counts were wrapped at. `transcript` is a
    /// function of it, so a width the cache was not built at would number a
    /// continuing block from a stale offset. Comparing it here, rather than
    /// relying on the event loop never drawing before its reflow lands, makes
    /// the cache answer for itself.
    width: u16,
}

impl RenderedHistory {
    #[cfg(test)]
    fn live_separator_emitted(self) -> bool {
        self.transcript.last_visible_id.is_some()
            && self.transcript.separator_owner == self.transcript.last_visible_id
    }
}

struct UpdateLayout {
    layout: crate::ui::view::Frame,
    partial_history: Option<PartialHistory>,
    history: TranscriptHistoryState,
    overlay_active: bool,
}

/// What the coordinator may be asked to draw.
///
/// Reconstruction is deliberately absent: it is `reconstruct_now`, which
/// returns the outcome its caller must handle. Routing one through the
/// ordinary draw path is therefore a type error rather than a convention, and
/// `RenderIntent::ResizeReflow` has no way to reach `render`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameRequest {
    Update,
    ResizePreview,
}

impl From<FrameRequest> for RenderIntent {
    fn from(request: FrameRequest) -> Self {
        match request {
            FrameRequest::Update => RenderIntent::Update,
            FrameRequest::ResizePreview => RenderIntent::ResizePreview,
        }
    }
}

/// Whether a reconstruction is owed, and if so whether it can be attempted.
///
/// One representation: a deadline with a separate `blocked` flag could leave a
/// request both scheduled and blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReflowLifecycle {
    /// Nothing is owed.
    Idle,
    /// A reconstruction is owed at `due`. `preview_owed` is whether the live
    /// block still has to be redrawn at the observed size before then.
    Scheduled { due: Instant, preview_owed: bool },
    /// A reconstruction is owed, and the last attempt found the viewport
    /// covered and replayed nothing. Deliberately carries no deadline: every
    /// retry would format the bounded history again only to rediscover the
    /// same overlay. The first frame that uncovers the transcript, or any
    /// event that schedules a fresh request, leaves this state.
    Blocked,
}

/// The reconstruction request, plus the geometry and stream facts that outlive
/// it.
///
/// The fields beside `lifecycle` are not duplicates of it:
/// `last_observed_size` and `last_reflowed_size` answer "which geometry"
/// rather than "owed or not", and both are read while the lifecycle is `Idle`;
/// `resize_during_stream` records that a resize happened during a turn, which
/// outlives the reconstruction that resize scheduled.
#[derive(Debug)]
struct TranscriptReflowState {
    lifecycle: ReflowLifecycle,
    last_observed_size: Option<Size>,
    last_reflowed_size: Option<Size>,
    resize_during_stream: bool,
}

const RESIZE_QUIET_PERIOD: Duration = Duration::from_millis(75);

impl TranscriptReflowState {
    fn new() -> Self {
        Self {
            lifecycle: ReflowLifecycle::Idle,
            last_observed_size: None,
            last_reflowed_size: None,
            resize_during_stream: false,
        }
    }

    fn observe_resize(&mut self, size: Size, stream_active: bool, now: Instant) {
        let repeat = self.last_observed_size == Some(size);
        if repeat && !self.is_scheduled() && self.last_reflowed_size == Some(size) {
            // The size is already on screen and nothing is owed. A duplicate
            // notification for it is not a new request.
            return;
        }
        self.resize_during_stream |= stream_active;
        self.last_observed_size = Some(size);
        self.lifecycle = ReflowLifecycle::Scheduled {
            due: now + RESIZE_QUIET_PERIOD,
            preview_owed: true,
        };
    }

    fn is_scheduled(&self) -> bool {
        matches!(self.lifecycle, ReflowLifecycle::Scheduled { .. })
    }

    fn is_blocked(&self) -> bool {
        self.lifecycle == ReflowLifecycle::Blocked
    }

    fn deadline(&self) -> Option<Instant> {
        match self.lifecycle {
            ReflowLifecycle::Scheduled { due, .. } => Some(due),
            ReflowLifecycle::Idle | ReflowLifecycle::Blocked => None,
        }
    }

    fn preview_due(&self, _now: Instant) -> bool {
        matches!(
            self.lifecycle,
            ReflowLifecycle::Scheduled {
                preview_owed: true,
                ..
            }
        )
    }

    fn reflow_due(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|due| due <= now)
    }

    fn mark_previewed(&mut self) {
        if let ReflowLifecycle::Scheduled { preview_owed, .. } = &mut self.lifecycle {
            *preview_owed = false;
        }
    }

    fn mark_preview_dirty(&mut self) {
        if let ReflowLifecycle::Scheduled { preview_owed, .. } = &mut self.lifecycle {
            *preview_owed = true;
        }
    }

    /// A reconstruction ran, however it was issued.
    ///
    /// The request is discharged in full — a replay is the thing a blocked
    /// request was waiting for, so leaving the block standing holds a request
    /// that has already been met. Reached from both entry points, because a
    /// refused frame reconstructs without the event loop's scheduled path ever
    /// running.
    fn mark_reconstructed(&mut self, size: Size) {
        self.last_reflowed_size = Some(size);
        self.lifecycle = ReflowLifecycle::Idle;
    }

    fn take_stream_finish_reflow(&mut self) -> bool {
        if !self.resize_during_stream {
            return false;
        }
        self.resize_during_stream = false;
        self.schedule_immediate_reflow();
        true
    }

    /// Ask for a reconstruction now: a theme swap, a transcript clear, or a
    /// turn that ended after a resize.
    ///
    /// A blocked request absorbs this one. It is already owed, and none of
    /// these events changes the coverage that blocked it, so arming a deadline
    /// would buy exactly one formatting of the bounded history for the same
    /// overlay to refuse again. Nothing is lost by waiting: the reconstruction
    /// that eventually runs formats from current state, so the new theme or
    /// the cleared transcript is what it replays.
    ///
    /// A resize is the exception and does not come through here — it changes
    /// the geometry the coverage was measured against, so it must be allowed
    /// to re-evaluate.
    fn schedule_immediate_reflow(&mut self) {
        if self.is_blocked() {
            return;
        }
        self.arm_now();
    }

    /// Schedule a reconstruction with no quiet period. Keeps an owed preview
    /// owed: the size has not changed, so nothing discharges it.
    fn arm_now(&mut self) {
        let preview_owed = matches!(
            self.lifecycle,
            ReflowLifecycle::Scheduled {
                preview_owed: true,
                ..
            }
        );
        self.lifecycle = ReflowLifecycle::Scheduled {
            due: Instant::now(),
            preview_owed,
        };
    }

    fn mark_blocked(&mut self) {
        self.lifecycle = ReflowLifecycle::Blocked;
    }

    /// Push a scheduled reconstruction back by one quiet period, for a frame
    /// the coordinator cannot draw yet. Only a scheduled request can be
    /// postponed: there is no deadline to move otherwise.
    fn postpone(&mut self, now: Instant) {
        if let ReflowLifecycle::Scheduled { due, .. } = &mut self.lifecycle {
            *due = now + RESIZE_QUIET_PERIOD;
        }
    }

    /// Re-arm a blocked reflow now that a frame has uncovered the transcript.
    fn observe_uncovered(&mut self) -> bool {
        if !self.is_blocked() {
            return false;
        }
        self.arm_now();
        true
    }
}

impl ActiveRenderer<CrosstermBackend<std::io::Stdout>> {
    pub(super) fn new(
        theme: Theme,
        width: u16,
        height: u16,
        initial_cursor: Position,
        resize_reflow_max_rows: Option<usize>,
    ) -> Self {
        Self::with_backend(
            CrosstermBackend::new(),
            theme,
            width,
            height,
            initial_cursor,
            resize_reflow_max_rows,
        )
    }
}

impl<W: std::io::Write> ActiveRenderer<CrosstermBackend<W>> {
    pub(crate) fn report_status(&mut self, state: &UiState) {
        let status = crate::ui::program_status::status(state);
        if self.last_status == Some(status) {
            return;
        }
        let report = match crate::ui::program_status::report(status) {
            Ok(report) => report,
            Err(error) => {
                tracing::debug!(%error, "could not encode terminal program status");
                return;
            }
        };
        match self.driver.backend_mut().program_status(report) {
            Ok(()) => self.last_status = Some(status),
            Err(error) => tracing::debug!(%error, "could not send terminal program status"),
        }
    }

    pub(super) fn finish_status(&mut self) {
        if let Err(error) = self.driver.backend_mut().clear_program_status() {
            tracing::debug!(%error, "could not clear terminal program status");
        }
    }
}

impl<B: Backend<Error = std::io::Error>> ActiveRenderer<B> {
    /// Build one over a given backend.
    ///
    /// The coordination this type owns is only observable at this level, so the
    /// profiling workload for it and the tests for it both drive the real
    /// `ActiveRenderer` over a counting or virtual terminal rather than a
    /// stand-in that would re-implement the decision under test.
    pub(crate) fn with_backend(
        backend: B,
        theme: Theme,
        width: u16,
        height: u16,
        initial_cursor: Position,
        resize_reflow_max_rows: Option<usize>,
    ) -> Self {
        let size = Size::new(width, height);
        Self {
            compiler: FrameCompiler::new(theme),
            driver: FrameDriver::with_viewport(backend, size, initial_cursor),
            previous: RenderFrame::default(),
            reflow: TranscriptReflowState::new(),
            resize_reflow_max_rows,
            reconstruction_entries: 0,
            rendered_history: None,
            last_status: None,
        }
    }

    /// Replay preparations this renderer has entered, deferred ones included.
    pub(crate) fn reconstruction_entries(&self) -> usize {
        self.reconstruction_entries
    }

    pub(super) fn set_theme(&mut self, theme: Theme) {
        self.compiler.set_theme(theme);
        self.rendered_history = None;
        // A theme swap invalidates every cemented row, but cement is emit-once
        // (`FrameCompiler::plan_scrollback` gates on a monotonic watermark), so
        // an append-only `Update` can never revise what is already in
        // scrollback. The reflow path is the only mechanism that rebuilds
        // history from the model, and it already re-renders with whatever theme
        // is installed. Not routed through `observe_resize`, which early-returns
        // when the size is unchanged — exactly the theme-switch case.
        self.reflow.schedule_immediate_reflow();
    }

    /// `/clear` (reducer already reduced the model). Same reasoning as
    /// `set_theme`: clearing visible rows that already reached terminal
    /// scrollback needs the purge render, so schedule the immediate reflow and
    /// let the loop's reflow deadline suppress the ordinary incremental Update
    /// that would otherwise run first (see `LoopTimer::None if ...`).
    pub(super) fn request_transcript_clear(&mut self) {
        self.rendered_history = None;
        self.reflow.schedule_immediate_reflow();
    }

    /// Record a pending resize. No terminal I/O occurs until the next render.
    pub(crate) fn observe_resize(
        &mut self,
        width: u16,
        height: u16,
        stream_active: bool,
        now: Instant,
    ) {
        // Only this schedule records the resize. Telling the driver as well
        // would make it a second reconstruction owner, with a row cap this
        // renderer never chose.
        self.reflow
            .observe_resize(Size::new(width, height), stream_active, now);
    }

    pub(super) fn preview_due(&self, now: Instant) -> bool {
        self.reflow.preview_due(now)
    }

    pub(crate) fn reflow_due(&self, now: Instant) -> bool {
        self.reflow.reflow_due(now)
    }

    pub(super) fn resize_deadline(&self) -> Option<Instant> {
        self.reflow.deadline()
    }

    pub(super) fn mark_previewed(&mut self) {
        self.reflow.mark_previewed();
    }

    pub(super) fn mark_preview_dirty(&mut self) {
        self.reflow.mark_preview_dirty();
    }

    pub(super) fn last_reflowed_size(&self) -> Option<Size> {
        self.reflow.last_reflowed_size
    }

    pub(super) fn on_stream_finished(&mut self) -> bool {
        self.reflow.take_stream_finish_reflow()
    }

    pub(super) fn resize_pending(&self) -> bool {
        self.reflow.is_scheduled()
    }

    /// Normalize/cement once, then emit through the frame driver.
    /// Rows between the caret and the bottom of the frame last drawn — the
    /// composer's lower border and the status line. Anything printed after the
    /// UI has to clear them, or it lands on top of the frame instead of below
    /// it: the terminal cursor is parked in the composer, not at the end.
    pub(super) fn rows_below_cursor(&self) -> u16 {
        self.previous.cursor.map_or(0, |cursor| cursor.rows_up)
    }

    /// The backend this renderer draws into.
    ///
    /// For the profiling workload over the coordination paths: the cost of a
    /// reconstruction is terminal work, and only the backend counts it.
    pub(crate) fn backend_mut(&mut self) -> &mut B {
        self.driver.backend_mut()
    }

    /// Draw an ordinary frame.
    ///
    /// `FrameRequest` has no reconstruction variant, so no caller can route one
    /// through here by passing an intent: reconstruction is `reconstruct_now`,
    /// which returns the outcome its caller has to handle. A refusal from the
    /// driver still reconstructs — that is this coordinator's decision to make,
    /// and it is made below, not asked for by the caller.
    pub(crate) fn render(
        &mut self,
        state: &mut UiState,
        width: u16,
        height: u16,
        request: FrameRequest,
    ) -> Result<()> {
        if inline_content_width(width).is_none() {
            return Ok(());
        }

        let (normalized, partial_history, next_history) = match request {
            FrameRequest::ResizePreview => (
                state.preview_frame(self.compiler.theme(), width, height),
                None,
                None,
            ),
            FrameRequest::Update => {
                let update = self.update_layout(state, width, height);
                (
                    update.layout,
                    update.partial_history,
                    Some((update.history, update.overlay_active)),
                )
            }
        };
        let frame = self
            .compiler
            .compile_layout(normalized, Size::new(width, height));
        let outcome = self.driver.render_with_intent_and_prefix(
            &frame,
            &self.previous,
            RenderIntent::from(request),
            partial_history,
        )?;
        if !overlay_fills_viewport(&frame) {
            self.reflow.observe_uncovered();
        }
        let refused = match outcome {
            FrameOutcome::Drawn => {
                if let Some((transcript, overlay_active)) = next_history {
                    self.rendered_history = Some(RenderedHistory {
                        transcript,
                        layout: state.screen().statusline_state().layout(),
                        activity_detail: state.screen().transcript().activity_detail(),
                        overlay_active,
                        width,
                    });
                }
                self.previous = frame;
                return Ok(());
            }
            FrameOutcome::ReconstructionRequired(reason) => reason,
        };
        // A blocked request means the last reconstruction found the viewport
        // covered and replayed nothing. Answering this refusal with another one
        // formats the bounded history again only to rediscover the same overlay —
        // the retry `mark_blocked` exists to stop, reached by the refusal route
        // instead of by the timer. Draw the volatile block, place no history, and
        // leave the request where it is.
        if self.reflow.is_blocked() {
            tracing::debug!(
                ?refused,
                "deferring: the frame cannot be placed and there is nothing to replay into"
            );
            let drawn = self.draw_without_history(&frame);
            self.previous = frame;
            return drawn;
        }
        self.previous = frame;
        // The driver cannot place this frame without putting native scrollback out
        // of canonical order, and replacing history is not its decision.
        // Reconstruct with this renderer's policy — the retained header, the row
        // cap, the scope that call reports — and the frame's rows arrive with it,
        // because the replay carries them.
        tracing::debug!(
            ?refused,
            "reconstructing: the frame cannot be placed as it is"
        );
        self.reconstruct(state, width, height).map(|_| ())
    }

    /// Run the reconstruction the coordinator has scheduled.
    ///
    /// The scheduled door. Returns what the replay did, because the caller has
    /// to know: a deferral leaves the request owed, and recording the
    /// reconstruction as done would discard it.
    pub(crate) fn reconstruct_now(
        &mut self,
        state: &mut UiState,
        width: u16,
        height: u16,
    ) -> Result<ReflowOutcome> {
        if inline_content_width(width).is_none() {
            // Too narrow to lay a frame out at all. The request stays owed and
            // its deadline moves, so this does not spin on a pane that is one
            // column wide; a replay into a width that cannot hold a row would
            // purge history to write nothing.
            self.reflow.postpone(Instant::now());
            return Ok(ReflowOutcome::Deferred);
        }
        self.reconstruct(state, width, height)
    }

    /// Draw a frame's volatile block and place no history.
    ///
    /// `RenderIntent::ResizePreview` is exactly that operation — live-only and
    /// writing no history — and it is what the deferral inside
    /// `render_reflow_with_emission` performs after formatting a replay it then
    /// discards. This reaches it without the formatting.
    fn draw_without_history(&mut self, frame: &RenderFrame) -> Result<()> {
        match self.driver.render_with_intent(
            frame,
            &RenderFrame::default(),
            RenderIntent::ResizePreview,
        )? {
            FrameOutcome::Drawn => Ok(()),
            // A live-only draw places no history, so the driver has nothing to
            // refuse. Reported rather than asserted: there is no second answer to
            // give here, and a panic in a render path takes the terminal with it.
            FrameOutcome::ReconstructionRequired(reason) => {
                tracing::warn!(?reason, "a live-only draw asked for a reconstruction");
                Ok(())
            }
        }
    }

    fn update_layout(&self, state: &mut UiState, width: u16, height: u16) -> UpdateLayout {
        let screen = state.screen();
        let canonical_required = self.rendered_history.is_none_or(|history| {
            history.width != width
                || history.layout != screen.statusline_state().layout()
                || history.activity_detail != screen.transcript().activity_detail()
                || screen.transcript().cemented().len() < history.transcript.processed_items
        });
        let previous = if canonical_required {
            None
        } else {
            self.rendered_history.map(|history| history.transcript)
        };
        let tracked = state.tracked_frame(self.compiler.theme(), width, height, previous);
        let overlay_active = tracked
            .frame
            .lines
            .iter()
            .any(|line| line.region.is_volatile_overlay());
        let overlay_needs_canonical = !canonical_required
            && previous.is_some_and(|history| {
                (self
                    .rendered_history
                    .is_some_and(|rendered| rendered.overlay_active)
                    && !overlay_active)
                    || (overlay_active
                        && (tracked.history.processed_items > history.processed_items
                            || tracked.first_id_prefix.is_some()))
            });
        let (layout, history, partial_history, overlay_active) = if overlay_needs_canonical {
            // Normalization has already run above. This read-only full layout
            // supplies the rows the overlay repaint indexes by canonical offset;
            // its metadata must replace the partial cache from the same pass.
            let canonical = state.canonical_tracked_frame(self.compiler.theme(), width, height);
            let canonical_overlay_active = canonical
                .frame
                .lines
                .iter()
                .any(|line| line.region.is_volatile_overlay());
            (
                canonical.frame,
                canonical.history,
                None,
                canonical_overlay_active,
            )
        } else {
            let partial = previous.map(|_| PartialHistory {
                canonical_rows: tracked.history.canonical_rows,
                first_id_prefix: tracked.first_id_prefix,
            });
            (tracked.frame, tracked.history, partial, overlay_active)
        };
        UpdateLayout {
            layout,
            partial_history,
            history,
            overlay_active,
        }
    }

    /// Replace native history with this renderer's replay.
    ///
    /// The single reconstruction owner. `reflow_frame` decides what is retained —
    /// the root header outside the row cap, the bounded tail inside it — and
    /// reports the `ReplayScope` that describes it. Provenance comes from the call
    /// that applied the bound: counting rendered rows here cannot tell a complete
    /// header-only replay from a truncated one.
    fn reconstruct(
        &mut self,
        state: &mut UiState,
        width: u16,
        height: u16,
    ) -> Result<ReflowOutcome> {
        self.reconstruction_entries += 1;
        let (layout, emission, _, scope) = state.reflow_frame(
            self.compiler.theme(),
            width,
            height,
            self.resize_reflow_max_rows,
        );
        let frame = self
            .compiler
            .compile_layout(layout, Size::new(width, height));
        let outcome = self
            .driver
            .render_reflow_with_emission(&frame, emission, scope)?;
        self.rendered_history = None;
        self.previous = frame;
        match outcome {
            // A deferral keeps the request: an overlay filling the viewport
            // leaves nothing to replay into, so the timer disarms and the first
            // frame that uncovers the transcript re-arms it. No retry loop, no
            // repeated formatting, and the request is not lost.
            ReflowOutcome::Deferred => self.reflow.mark_blocked(),
            // Discharged here rather than only in the event loop's scheduled
            // path: a refused frame reconstructs without that path running, and
            // the request it satisfies — a re-armed timer, a block the replay
            // just ended — would otherwise stay live and buy a second purge.
            ReflowOutcome::Reconstructed => {
                self.reflow.mark_reconstructed(Size::new(width, height));
            }
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod resize_state_tests {
    use super::{RESIZE_QUIET_PERIOD, TranscriptReflowState};
    use pluto_tui::geometry::Size;
    use std::time::{Duration, Instant};

    #[test]
    fn trailing_deadline_moves_and_observed_is_not_reflowed() {
        let start = Instant::now();
        let mut state = TranscriptReflowState::new();
        state.observe_resize(Size::new(80, 20), false, start);
        state.observe_resize(Size::new(100, 30), false, start + Duration::from_millis(50));
        assert!(!state.reflow_due(start + RESIZE_QUIET_PERIOD));
        assert!(state.reflow_due(start + Duration::from_millis(125)));
        assert_eq!(state.last_observed_size, Some(Size::new(100, 30)));
        assert_eq!(state.last_reflowed_size, None);
    }

    #[test]
    fn repeated_same_size_event_moves_the_trailing_deadline() {
        let start = Instant::now();
        let mut state = TranscriptReflowState::new();
        let size = Size::new(80, 20);
        state.observe_resize(size, false, start);
        state.observe_resize(size, false, start + Duration::from_millis(50));

        assert!(!state.reflow_due(start + RESIZE_QUIET_PERIOD));
        assert!(state.reflow_due(start + Duration::from_millis(125)));
    }

    #[test]
    fn resize_during_stream_requests_completion_reflow() {
        let mut state = TranscriptReflowState::new();
        state.observe_resize(Size::new(40, 10), true, Instant::now());
        state.mark_reconstructed(Size::new(40, 10));
        assert!(state.take_stream_finish_reflow());
        assert!(state.is_scheduled());
        assert!(!state.take_stream_finish_reflow());
    }

    #[test]
    fn model_change_during_pending_resize_requests_another_preview() {
        let mut state = TranscriptReflowState::new();
        let now = Instant::now();
        state.observe_resize(Size::new(40, 10), false, now);
        state.mark_previewed();
        assert!(!state.preview_due(now));

        state.mark_preview_dirty();
        assert!(state.preview_due(now));
    }

    #[test]
    fn settled_size_can_be_reobserved_after_an_intermediate_reflow() {
        let mut state = TranscriptReflowState::new();
        let now = Instant::now();
        let final_size = Size::new(100, 30);
        state.observe_resize(final_size, false, now);
        state.mark_reconstructed(Size::new(80, 20));

        state.observe_resize(final_size, false, now);

        assert_eq!(state.last_observed_size, Some(final_size));
        assert_eq!(state.last_reflowed_size, Some(Size::new(80, 20)));
        assert!(state.is_scheduled());
    }

    /// Pins the Change-1 trigger without building an `ActiveRenderer`, which
    /// would need a live terminal: `set_theme`'s whole contribution is this
    /// call, and the event loop keys off the scheduled deadline alone.
    #[test]
    fn an_immediate_reflow_is_due_at_once() {
        let mut state = TranscriptReflowState::new();
        let now = Instant::now();
        assert!(!state.reflow_due(now));

        state.schedule_immediate_reflow();

        assert!(state.is_scheduled());
        assert!(state.reflow_due(Instant::now()));
    }

    // A deferred reflow must not retry on the timer: each attempt formats the
    // bounded history before the driver can discover the overlay still covers
    // the pane, and the overlay stays open for as long as the user leaves it.
    #[test]
    fn a_blocked_reflow_stops_retrying_until_a_frame_uncovers_the_transcript() {
        let mut state = TranscriptReflowState::new();
        state.observe_resize(Size::new(80, 20), false, Instant::now());
        assert!(state.reflow_due(Instant::now() + RESIZE_QUIET_PERIOD));

        state.mark_blocked();

        assert!(!state.reflow_due(Instant::now() + RESIZE_QUIET_PERIOD * 10));
        // Frames while the overlay still covers must not re-arm it either.
        assert!(state.observe_uncovered());
        assert!(state.reflow_due(Instant::now()));
    }

    // The reflow the block deferred still has to happen, and it has to happen
    // through the caller that prepared the bounded history — so re-arming
    // leaves an ordinary pending reflow for the loop to reissue, not a
    // reconstruction recorded as already done.
    #[test]
    fn re_arming_leaves_the_reflow_for_the_caller_to_reissue() {
        let mut state = TranscriptReflowState::new();
        state.observe_resize(Size::new(80, 20), false, Instant::now());
        state.mark_blocked();
        state.observe_uncovered();

        assert!(state.is_scheduled());
        assert_eq!(state.last_reflowed_size, None);
        // Re-arming is one-shot: a later uncovered frame is not another reflow.
        assert!(!state.observe_uncovered());
    }

    /// A reflow that completed ends a block: a replay is what the block was
    /// waiting for. A block that outlives it re-arms the timer on the next
    /// uncovered frame, for a reconstruction of history that was just rebuilt.
    #[test]
    fn a_completed_reflow_ends_a_block() {
        let mut state = TranscriptReflowState::new();
        state.observe_resize(Size::new(80, 20), false, Instant::now());
        state.mark_blocked();
        assert!(state.is_blocked());

        state.mark_reconstructed(Size::new(80, 20));

        assert!(!state.is_blocked());
        assert!(
            !state.observe_uncovered(),
            "a discharged block re-armed the timer"
        );
        assert!(!state.is_scheduled());
    }

    /// `/clear` goes through the same immediate-reflow trigger as `set_theme`,
    /// so the loop's reflow deadline (and its suppression of the ordinary
    /// incremental Update) covers the purge render. Construction performs no
    /// terminal I/O — the backend is a buffered stdout wrapper.
    #[test]
    fn requesting_a_transcript_clear_schedules_the_immediate_reflow() {
        use super::ActiveRenderer;
        use pluto_tui::geometry::Position;
        use pluto_tui::theme::Theme;

        let mut renderer =
            ActiveRenderer::new(Theme::dark(), 80, 24, Position::new(0, 0), Some(10_000));
        let before = Instant::now();
        assert!(!renderer.reflow_due(before));
        assert!(!renderer.resize_pending());

        renderer.request_transcript_clear();

        assert!(renderer.resize_pending());
        assert!(renderer.reflow_due(Instant::now()));
    }
}

/// The coordination boundary: the reconstruction request this renderer answers,
/// the replay policy it applies, and the deferral it keeps.
///
/// Driven through `ActiveRenderer::render` against a `VirtualTerminal`, because
/// none of it is observable one level down. The driver's tests can show that a
/// frame is refused; only this level shows what answers the refusal, which
/// history the answer replays, and whether a blocked request survives.
#[cfg(test)]
mod coordination_tests {
    use super::{ActiveRenderer, FrameRequest};
    use crate::ui::command::test_registry;
    use crate::ui::contract::{Key, PlutoEvent, Reducer, UiEffect, UiEvent};
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::state::UiState;
    use crate::ui::transcript::{CementedItem, LiveContent};
    use pluto_engine::agent::{AgentEvent, ContextBudgetSource, ContextSnapshot};
    use pluto_engine::config::CompactionMode;
    use pluto_engine::history::MessageId;
    use pluto_tui::backend::{Backend, ClearMode, CrosstermBackend, TerminalCommand};
    use pluto_tui::driver::FrameDriver;
    use pluto_tui::frame::{FrameCompiler, complete_emission_state};
    use pluto_tui::geometry::{Position, Size};
    use pluto_tui::render::{ReflowOutcome, Region, RenderFrame, RenderLine};
    use pluto_tui::term::VirtualTerminal;
    use pluto_tui::theme::Theme;
    use std::cell::RefCell;
    use std::io::{self, Write};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    const WIDTH: u16 = 60;
    const HEIGHT: u16 = 12;

    /// A session whose header is the first cemented block, followed by `echoes`
    /// distinctly-named ones. The header matters: the replay policy keeps it
    /// outside the row cap, so it is how a bounded replay is told from a plain
    /// suffix.
    fn session(echoes: usize) -> UiState {
        let mut state = UiState::new(test_registry());
        state.screen_mut().start_session("coordination");
        for index in 0..echoes {
            state
                .screen_mut()
                .transcript_mut()
                .push_cemented_for_test(CementedItem::new(
                    (index + 2) as u64,
                    LiveContent::Echo(format!("uniquerow{index:02}")),
                ));
        }
        state
    }

    fn renderer(max_rows: Option<usize>) -> ActiveRenderer<VirtualTerminal> {
        ActiveRenderer::with_backend(
            VirtualTerminal::new(WIDTH, HEIGHT),
            Theme::dark(),
            WIDTH,
            HEIGHT,
            Position::new(0, 0),
            max_rows,
        )
    }

    fn tall_renderer(height: u16) -> ActiveRenderer<VirtualTerminal> {
        ActiveRenderer::with_backend(
            VirtualTerminal::new(WIDTH, height),
            Theme::dark(),
            WIDTH,
            height,
            Position::new(0, 0),
            None,
        )
    }

    fn assert_matches_canonical_after_events(
        mut fast: UiState,
        mut canonical: UiState,
        events: impl IntoIterator<Item = UiEvent>,
        width: u16,
        height: u16,
    ) -> RenderFrame {
        let start = Position::new(0, 0);
        let size = Size::new(width, height);
        let mut renderer = ActiveRenderer::with_backend(
            VirtualTerminal::new(width, height),
            Theme::dark(),
            width,
            height,
            start,
            None,
        );
        let mut driver =
            FrameDriver::with_viewport(VirtualTerminal::new(width, height), size, start);
        let compiler = FrameCompiler::new(Theme::dark());
        let mut previous = RenderFrame::default();
        for (index, event) in events.into_iter().enumerate() {
            let event_name = format!("{event:?}");
            fast.reduce(event);
            *canonical.screen_mut() = fast.screen().clone();
            let reference = compiler.compile_layout(
                canonical.render_frame(compiler.theme(), width, height),
                size,
            );
            driver
                .render(&reference, &previous)
                .expect("draw canonical frame")
                .expect_drawn();
            renderer
                .render(&mut fast, width, height, FrameRequest::Update)
                .expect("draw incremental frame");

            assert_eq!(
                renderer.driver.backend().visible_lines(),
                driver.backend().visible_lines(),
                "visible rows after event {index} at {width}x{height}: {event_name}"
            );
            assert_eq!(
                renderer.driver.backend().scrollback_lines(),
                driver.backend().scrollback_lines(),
                "scrollback after event {index} at {width}x{height}: {event_name}"
            );
            assert_eq!(
                renderer.driver.backend().cursor(),
                driver.backend().cursor(),
                "cursor after event {index} at {width}x{height}: {event_name}"
            );
            assert_eq!(
                fast.screen(),
                canonical.screen(),
                "model after event {index} at {width}x{height}: {event_name}"
            );
            previous = reference;
        }
        renderer.previous
    }

    /// The fast path is a cache over settled history, and a cache is only
    /// allowed to be wrong where a test is looking. Every other test here pins
    /// one sequence someone thought to write down; this one draws each step
    /// twice — once incrementally, once from the canonical full layout — and
    /// compares what a terminal actually shows: visible rows, scrollback, and
    /// the cursor. Width and height vary because the cached row counts are a
    /// function of the width, and the layouts and activity details because both
    /// change which cemented rows exist at all.
    #[test]
    fn incremental_frames_match_the_canonical_frame_for_random_event_sequences() {
        use crate::ui::screen::statusline::UiLayout;
        use pluto_engine::agent::ToolStatus;

        let alphabet: Vec<UiEvent> = vec![
            UiEvent::Key(Key::Char('a')),
            UiEvent::Key(Key::Char(' ')),
            UiEvent::Key(Key::Char('/')),
            UiEvent::Key(Key::Backspace),
            UiEvent::Key(Key::Down),
            UiEvent::Key(Key::Up),
            UiEvent::Key(Key::Esc),
            UiEvent::Key(Key::Enter),
            UiEvent::Tick,
            UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
                "streamed answer row that wraps across the frame ".into(),
            ))),
            UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
                "thinking about the change ".into(),
            ))),
            UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolCallPreparing {
                name: "write_file".into(),
                args_bytes: 900,
            })),
            UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
                id: "t-1".into(),
                name: "read_file".into(),
                args: r#"{"absolute_path":"src/main.rs"}"#.into(),
            })),
            UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
                id: "t-1".into(),
                name: "read_file".into(),
                output: "ok".into(),
                status: ToolStatus::Ok,
            })),
            UiEvent::App(PlutoEvent::Agent(AgentEvent::PromptTurnComplete {
                response: String::new(),
            })),
        ];

        // A fixed seed: the sweep is a deterministic test, not a lottery. A
        // failure names the event that diverged and the size it was drawn at;
        // the seed reproduces which case reached it.
        let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
        for case in 0..128u32 {
            let mut events = Vec::with_capacity(16);
            for _ in 0..16 {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                events.push(alphabet[((seed >> 33) as usize) % alphabet.len()].clone());
            }
            let mut fast = UiState::new(test_registry());
            fast.screen_mut().start_session("sweep");
            fast.screen_mut().set_layout(if case % 2 == 0 {
                UiLayout::Zen
            } else {
                UiLayout::Transcript
            });
            fast.screen_mut().set_activity_detail(if case % 3 == 0 {
                crate::ui::transcript::ActivityDetail::Verbose
            } else {
                crate::ui::transcript::ActivityDetail::Compact
            });
            let canonical = UiState::new(test_registry());
            let width = [40u16, 62, 90][case as usize % 3];
            let height = [3u16, 12, 24][(case / 3) as usize % 3];
            assert_matches_canonical_after_events(fast, canonical, events, width, height);
        }
    }

    #[test]
    fn composer_redraw_skips_settled_history_and_keeps_it_in_terminal() {
        let mut state = session(24);
        let mut renderer = tall_renderer(100);
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw canonical history");
        assert!(
            renderer
                .previous
                .lines
                .iter()
                .any(|line| line.region == Region::Cement)
        );

        for character in "draft".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("redraw the composer over settled history");

        assert!(
            renderer
                .previous
                .lines
                .iter()
                .all(|line| line.region != Region::Cement),
            "ordinary composer redraw formatted cemented rows"
        );
        let terminal = terminal(&renderer).join("\n");
        assert!(terminal.contains("uniquerow00"), "{terminal}");
        assert!(terminal.contains("uniquerow23"), "{terminal}");
        assert!(terminal.contains("draft"), "{terminal}");
    }

    #[test]
    fn slash_palette_filtering_preserves_the_history_boundary() {
        let mut fast = UiState::new(test_registry());
        fast.screen_mut().start_session("palette seam");
        fast.screen_mut()
            .set_layout(crate::ui::screen::statusline::UiLayout::Zen);
        let canonical = UiState::new(test_registry());
        let frame = assert_matches_canonical_after_events(
            fast,
            canonical,
            [
                UiEvent::Tick,
                UiEvent::Key(Key::Char('/')),
                UiEvent::Key(Key::Char('x')),
            ],
            90,
            20,
        );
        assert!(
            frame.lines.iter().all(|line| line.region != Region::Cement),
            "palette filtering draws the cached boundary without formatting history"
        );
    }

    #[test]
    fn preparing_tool_overlay_close_restores_the_canonical_prompt_separator() {
        let mut fast = UiState::new(test_registry());
        fast.screen_mut().start_session("prepare separator");
        fast.screen_mut()
            .set_layout(crate::ui::screen::statusline::UiLayout::Transcript);
        fast.screen_mut()
            .set_activity_detail(crate::ui::transcript::ActivityDetail::Verbose);
        let canonical = UiState::new(test_registry());
        let frame = assert_matches_canonical_after_events(
            fast,
            canonical,
            [
                UiEvent::Key(Key::Char('a')),
                UiEvent::Key(Key::Enter),
                UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolCallPreparing {
                    name: "write_file".into(),
                    args_bytes: 1024,
                })),
                UiEvent::App(PlutoEvent::Agent(AgentEvent::PromptTurnComplete {
                    response: String::new(),
                })),
                UiEvent::Key(Key::Char('/')),
                UiEvent::Key(Key::Backspace),
                UiEvent::Key(Key::Char('b')),
                UiEvent::Key(Key::Enter),
            ],
            90,
            24,
        );
        // The prompt the last Enter submitted is cemented, and the blank row
        // that keeps it off the block above it came back with it. The
        // incremental pass renders neither, so both are the cached boundary's.
        let echo = frame
            .lines
            .iter()
            .position(|line| line.region == Region::Cement && line.plain_text().contains("❯ b"))
            .expect("the submitted prompt is not in the frame");
        assert!(
            echo > 0
                && frame.lines[echo - 1].region == Region::Cement
                && frame.lines[echo - 1].plain_text().is_empty(),
            "the overlay close lost the separator before the prompt: {:?}",
            frame
                .lines
                .iter()
                .map(|line| (line.region, line.plain_text()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn zen_hidden_reasoning_and_compact_activity_keep_the_busy_band() {
        let mut fast = UiState::new(test_registry());
        fast.screen_mut().start_session("zen boundary");
        fast.screen_mut()
            .set_layout(crate::ui::screen::statusline::UiLayout::Zen);
        fast.screen_mut()
            .set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);

        let frame = assert_matches_canonical_after_events(
            fast,
            UiState::new(test_registry()),
            [
                UiEvent::Key(Key::Char('a')),
                UiEvent::Key(Key::Enter),
                UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
                    "checking".into(),
                ))),
                UiEvent::App(PlutoEvent::Agent(AgentEvent::AgentSwitchQueued {
                    agent: "plan".into(),
                })),
                UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolCallPreparing {
                    name: "read_file".into(),
                    args_bytes: 100,
                })),
                UiEvent::Tick,
                UiEvent::Tick,
            ],
            60,
            2,
        );
        assert!(
            frame
                .lines
                .iter()
                .any(|line| line.plain_text().contains("Working")),
            "second tick keeps the busy band visible"
        );
        let state_band = frame
            .lines
            .iter()
            .rposition(|line| line.region == Region::StateBand)
            .expect("busy state band remains visible");
        let composer = frame
            .lines
            .iter()
            .position(|line| line.region == Region::InputContent)
            .expect("composer remains visible");
        assert!(state_band < composer);
        assert!(
            composer - state_band <= 2,
            "state band stays one row above composer"
        );
    }

    #[test]
    fn unsplittable_overheight_markdown_does_not_reformat_history() {
        let mut state = session(24);
        let mut renderer = tall_renderer(100);
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw baseline history");
        let history_len = state.screen().transcript().cemented().len();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "unsplittable ".repeat(1_000),
        ))));

        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("clip unsplittable live Markdown");
        assert_eq!(state.screen().transcript().cemented().len(), history_len);
        let cement_rows: Vec<_> = renderer
            .previous
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
            .collect();
        assert_eq!(
            cement_rows.len(),
            1,
            "only the new live separator is emitted"
        );
        assert!(cement_rows[0].plain_text().is_empty());

        state.reduce(UiEvent::Key(Key::Char('x')));
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("redraw composer during over-height stream");
        assert!(
            renderer
                .previous
                .lines
                .iter()
                .all(|line| line.region != Region::Cement),
            "an unsplittable live block keeps composer redraws off settled history"
        );
    }

    #[test]
    fn first_live_content_emits_its_separator_then_busy_composer_skips_history() {
        let mut state = session(8);
        let mut renderer = tall_renderer(100);
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw canonical history");
        assert!(
            !renderer
                .rendered_history
                .is_some_and(|history| history.live_separator_emitted())
        );

        state
            .screen_mut()
            .on_text_chunk("streaming answer".to_string());
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw live output and its history separator");
        assert!(state.screen().turn().is_busy());
        assert!(
            renderer
                .rendered_history
                .is_some_and(|history| history.live_separator_emitted())
        );

        for character in "steer".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("redraw the busy composer");
        assert!(
            renderer
                .previous
                .lines
                .iter()
                .all(|line| line.region != Region::Cement),
            "busy composer redraw formatted settled rows"
        );
    }

    #[test]
    fn newly_cemented_prompt_is_appended_after_the_fast_path() {
        let mut state = session(0);
        let mut renderer = tall_renderer(100);
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw canonical history");
        let old_last_id = renderer
            .rendered_history
            .expect("initial update establishes history")
            .transcript
            .processed_items;

        for character in "zebra".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw typed input before submission");
        assert!(
            renderer
                .previous
                .lines
                .iter()
                .all(|line| line.region != Region::Cement),
            "typed input did not use the settled-history fast path"
        );

        state.reduce(UiEvent::Key(Key::Enter));
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("append the new prompt history");

        assert!(
            renderer
                .rendered_history
                .is_some_and(|history| history.transcript.processed_items > old_last_id)
        );
        assert!(
            renderer
                .previous
                .lines
                .iter()
                .any(|line| line.region == Region::Cement)
        );
        let terminal = terminal(&renderer).join("\n");
        assert_eq!(terminal.matches("zebra").count(), 1, "{terminal}");
    }

    /// The cached row counts are a function of the width they were wrapped at,
    /// so a frame drawn at another width must not number a continuing block
    /// from them. Nothing else here renders one renderer at two widths: the
    /// resize paths reconstruct, and the sweep builds a renderer per case.
    #[test]
    fn a_width_change_drops_the_settled_cache_rather_than_numbering_rows_at_the_old_one() {
        let mut state = session(24);
        let mut renderer = tall_renderer(100);
        renderer
            .render(&mut state, WIDTH, 100, FrameRequest::Update)
            .expect("draw canonical history");

        let reused = renderer.update_layout(&mut state, WIDTH, 100);
        assert!(
            reused.partial_history.is_some(),
            "the settled cache was not reused at the width it was taken at"
        );

        let widened = renderer.update_layout(&mut state, WIDTH + 10, 100);
        assert!(
            widened.partial_history.is_none(),
            "a width change sent a partial frame numbered from row counts \
             wrapped at {WIDTH}"
        );
        assert_eq!(
            widened.history.processed_items,
            state.screen().transcript().cemented().len(),
            "the canonical layout did not see the whole transcript"
        );
    }

    #[test]
    fn context_progress_keeps_pending_compaction_marker_after_live_cement() {
        const WIDTH: u16 = 100;
        const HEIGHT: u16 = 30;

        let mut state = session(0);
        state.screen_mut().set_input("continue");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("continue".to_string())]
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(ContextSnapshot {
                context_window_tokens: Some(1_048_576),
                advertised_output_tokens: Some(943_718),
                output_reserve_tokens: Some(65_536),
                safety_tokens: Some(8_192),
                context_limit_tokens: Some(974_848),
                system_prompt_bytes: Some(12_000),
                tool_schema_bytes: Some(6_000),
                plan_bytes: Some(0),
                overhead_bytes: Some(18_000),
                overhead_tokens: Some(6_000),
                history_budget_bytes: Some(2_906_544),
                active_pressure_budget_bytes: Some(2_924_544),
                compaction_threshold_bytes: Some(2_034_580),
                budget_source: ContextBudgetSource::Automatic,
                active_pressure_bytes: 1_200_000,
                archived_history_bytes: 700_000,
                compaction_mode: CompactionMode::Summarize,
                summarization_abandoned: false,
                active_checkpoint_id: Some(MessageId::from(44)),
                checkpoint_covers_through_id: Some(MessageId::from(39)),
                active_summary_covered_entries: Some(18),
                bytes_per_token: 3,
            }),
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "a".repeat(5_000),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextCompacting,
        )));
        let mut renderer = ActiveRenderer::with_backend(
            VirtualTerminal::new(WIDTH, HEIGHT),
            Theme::dark(),
            WIDTH,
            HEIGHT,
            Position::new(0, 0),
            None,
        );
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("draw pending compaction over the live response");

        state.screen_mut().set_input("/context");
        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());
        assert!(state.screen().turn().is_busy());
        assert!(state.screen().context_state().is_compacting());
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("draw /context after live content is cemented");

        let terminal = terminal(&renderer).join("\n");
        let visible = renderer
            .driver
            .backend()
            .visible_lines()
            .into_iter()
            .map(|row| row.split_whitespace().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            terminal.contains("Contextwindow:1,048,576tokens"),
            "the full measured context report was not rendered:\n{terminal}"
        );
        assert!(
            terminal.contains("Promptoccupancylimit:974,848tokens"),
            "the full measured context report was not rendered:\n{terminal}"
        );
        assert!(
            terminal.contains("Activehistorydemandusedforcompactionthreshold:1,182,000B"),
            "the full measured context report was not rendered:\n{terminal}"
        );
        assert!(
            terminal.contains("Compactionthreshold(historyonly):2,034,580B"),
            "{terminal}"
        );
        assert!(visible.contains("Summarizingcontext…"), "{visible}");
        assert!(state.screen().turn().is_busy());
        assert!(state.screen().context_state().is_compacting());
    }

    /// A backend whose writes always fail, for the one invariant a working
    /// terminal cannot show: a transaction that failed must not be recorded as
    /// a reconstruction. Commands and flushes succeed so the failure lands
    /// mid-replay rather than before it starts.
    #[derive(Debug, Default)]
    struct FailingBackend;

    impl Backend for FailingBackend {
        type Error = std::io::Error;

        fn command(&mut self, _command: TerminalCommand) -> Result<(), Self::Error> {
            Ok(())
        }

        fn write(&mut self, _line: &RenderLine) -> Result<(), Self::Error> {
            Err(std::io::Error::other("injected write failure"))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// A failed output transaction leaves the request owed.
    ///
    /// The lifecycle must not reach `Idle`: the replay did not land, so the
    /// next eligible frame still has to run it. This claims nothing about the
    /// terminal — some bytes may already have reached the pane — only that the
    /// coordinator did not record a reconstruction that failed.
    #[test]
    fn an_output_failure_during_reconstruction_does_not_discharge_the_request() {
        let mut state = session(8);
        let mut renderer = ActiveRenderer::with_backend(
            FailingBackend,
            Theme::dark(),
            WIDTH,
            HEIGHT,
            Position::new(0, 0),
            Some(4),
        );
        let now = Instant::now();
        renderer.observe_resize(WIDTH, HEIGHT, false, now);
        let due = now + super::RESIZE_QUIET_PERIOD;
        assert!(renderer.reflow_due(due));

        let error = renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect_err("the failing backend must propagate");
        assert!(error.to_string().contains("injected write failure"));

        assert!(
            renderer.reflow_due(due),
            "a failed reconstruction was recorded as done"
        );
        assert!(
            !renderer.reflow.is_blocked(),
            "the failure was not coverage"
        );
        assert_eq!(
            renderer.last_reflowed_size(),
            None,
            "a failed reconstruction committed a reconstructed size"
        );
    }

    fn terminal(renderer: &ActiveRenderer<VirtualTerminal>) -> Vec<String> {
        let backend = renderer.driver.backend();
        backend
            .scrollback_lines()
            .into_iter()
            .chain(backend.visible_lines())
            .map(|row| row.split_whitespace().collect::<String>())
            .collect()
    }

    fn occurrences(rows: &[String], needle: &str) -> usize {
        rows.iter().filter(|row| row.contains(needle)).count()
    }

    /// The preview may bank cement displaced by a smaller live band, but does
    /// not replay history; bounded reconstruction waits for the quiet deadline.
    /// This does not observe event-loop timer dispatch.
    #[test]
    fn resize_preview_preserves_history_and_defers_replay_until_settled() {
        let mut state = session(8);
        let mut renderer = renderer(Some(6));
        renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect("initial bounded reconstruction");
        let initial_entries = renderer.reconstruction_entries;
        let history_before_resize = renderer.backend_mut().scrollback_lines();
        let visible_before_resize = renderer.backend_mut().visible_lines();
        assert!(
            !history_before_resize.is_empty(),
            "the initial frame must put cemented rows in native history"
        );
        let (width, height) = (WIDTH, HEIGHT - 2);
        let old_composer_top = visible_before_resize
            .iter()
            .position(|row| row.trim_start().starts_with('╭'))
            .expect("initial frame has a visible composer");
        let new_composer_top = height as usize - 4;
        let displaced_rows = old_composer_top.saturating_sub(new_composer_top);
        assert_eq!(
            displaced_rows, 2,
            "fixture must shrink the live band by two rows"
        );
        let expected_banked = &visible_before_resize[..displaced_rows];
        let now = Instant::now();

        state.reduce(UiEvent::Resize { width, height });
        renderer.backend_mut().resize(width, height);
        renderer.observe_resize(width, height, false, now);
        assert!(renderer.preview_due(now));
        let before_deadline = now + super::RESIZE_QUIET_PERIOD - Duration::from_millis(1);
        let deadline = now + super::RESIZE_QUIET_PERIOD;
        assert!(!renderer.reflow_due(before_deadline));

        let history_before_preview = renderer.backend_mut().scrollback_lines();
        assert_eq!(history_before_preview, history_before_resize);
        assert!(
            !renderer
                .backend_mut()
                .visible_lines()
                .iter()
                .any(|row| row.contains("transcript ·")),
            "the clipped old frame unexpectedly still has its status row"
        );
        renderer
            .render(&mut state, width, height, FrameRequest::ResizePreview)
            .expect("live-only resize preview");
        renderer.mark_previewed();
        let history_after_preview = renderer.backend_mut().scrollback_lines();
        assert!(
            history_after_preview.starts_with(&history_before_preview),
            "resize preview changed rows already in native history: {history_after_preview:?}"
        );
        assert_eq!(
            &history_after_preview[history_before_preview.len()..],
            expected_banked,
            "resize preview must bank only the visible cement displaced by its smaller band"
        );
        assert_eq!(
            renderer.reconstruction_entries, initial_entries,
            "resize preview entered the reconstruction path"
        );
        let preview_rows = renderer.backend_mut().visible_lines();
        assert!(
            preview_rows.iter().any(|row| row.contains("transcript ·")),
            "resize preview did not draw the new status row: {preview_rows:?}"
        );
        assert_eq!(
            renderer.backend_mut().cursor().1,
            height - 3,
            "resize preview did not move the caret into the resized composer"
        );
        assert!(!renderer.preview_due(before_deadline));
        assert!(!renderer.reflow_due(before_deadline));
        assert!(renderer.reflow_due(deadline));

        let entries_before_update = renderer.reconstruction_entries;
        renderer
            .render(&mut state, width, height, FrameRequest::Update)
            .expect("ordinary update between preview and settled reflow");
        assert_eq!(
            renderer.reconstruction_entries, entries_before_update,
            "resize preview caused an ordinary frame to reconstruct history"
        );
        assert_eq!(
            occurrences(&terminal(&renderer), "uniquerow07"),
            1,
            "resize preview changed the emission watermark and duplicated the newest row"
        );

        renderer
            .reconstruct_now(&mut state, width, height)
            .expect("settled resize reconstruction");
        assert_eq!(
            renderer.reconstruction_entries,
            initial_entries + 1,
            "settled resize did not enter reconstruction exactly once"
        );
        assert_eq!(renderer.backend_mut().dimensions(), (width, height));
        assert!(!renderer.reflow_due(deadline));
        assert_eq!(
            occurrences(&terminal(&renderer), "uniquerow07"),
            1,
            "settled reconstruction did not retain the newest cemented row"
        );
        assert_eq!(
            occurrences(&terminal(&renderer), "uniquerow00"),
            0,
            "settled reconstruction ignored the configured physical-row cap"
        );
    }

    /// The state a blocked request lives in: a bounded replay, a full-height
    /// picker over it, and cement waiting that the picker leaves nowhere to put.
    fn blocked_by_a_filling_overlay() -> (UiState, ActiveRenderer<VirtualTerminal>) {
        let mut state = session(8);
        let mut renderer = renderer(Some(4));
        renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect("bounded reconstruction");
        state.screen_mut().open_model_picker();
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("picker open");
        state
            .screen_mut()
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                99,
                LiveContent::Echo("blockednotice".to_string()),
            ));
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("covered append with no band");
        assert!(
            renderer.reflow.is_blocked(),
            "the fixture did not reach a blocked request"
        );
        (state, renderer)
    }

    /// A blocked request is not retried by the refusal route either.
    ///
    /// `mark_blocked` disarms the timer, which stops the *scheduled* retry. The
    /// refusal route reaches the same work by another door: every ordinary update
    /// is still refused, and it must not format the bounded history again only to
    /// rediscover the same overlay.
    #[test]
    fn a_blocked_request_is_not_re_entered_by_a_refused_update() {
        let (mut state, mut renderer) = blocked_by_a_filling_overlay();
        let before = renderer.reconstruction_entries;
        for _ in 0..3 {
            renderer
                .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
                .expect("covered update");
        }
        assert_eq!(
            renderer.reconstruction_entries, before,
            "three covered updates re-entered a reconstruction that is already blocked"
        );
        assert!(
            renderer.reflow.is_blocked(),
            "the request was discharged without being replayed"
        );
        // The frames were still drawn: the picker fills the viewport, so a
        // live-only draw is all there is to do, and dropping it would freeze the UI.
        assert!(
            occurrences(&terminal(&renderer), "Select") > 0
                || occurrences(&terminal(&renderer), "model") > 0,
            "the deferred frames were not drawn: {:?}",
            terminal(&renderer)
        );
    }

    /// A theme swap under a filling overlay coalesces into the block rather
    /// than arming a deadline of its own.
    ///
    /// A theme swap changes nothing about coverage, so there is nothing to
    /// re-evaluate until a frame uncovers the transcript. An armed timer would
    /// spend a bounded-history formatting on an overlay that must refuse it.
    #[test]
    fn a_theme_swap_while_blocked_arms_no_deadline_of_its_own() {
        let (mut state, mut renderer) = blocked_by_a_filling_overlay();
        let before = renderer.reconstruction_entries;

        renderer.set_theme(Theme::light());

        assert!(
            renderer.reflow.is_blocked(),
            "the theme swap replaced the block with a deadline"
        );
        assert!(
            !renderer.reflow_due(Instant::now() + super::RESIZE_QUIET_PERIOD * 100),
            "the theme swap armed a retry into the same overlay"
        );

        // The request survives and the swap reaches the terminal: closing the
        // picker uncovers the transcript, which re-arms, and the replay that
        // runs is formatted with the theme installed above.
        state.reduce(UiEvent::Key(Key::Esc));
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("picker closed");
        assert_eq!(
            renderer.reconstruction_entries,
            before + 1,
            "the theme swap was discarded with the block"
        );
    }

    /// Repeated resizes while blocked coalesce into one request at the latest
    /// dimensions, and one reconstruction runs once the transcript is
    /// uncovered.
    #[test]
    fn repeated_resizes_while_blocked_coalesce_into_one_reconstruction() {
        let (mut state, mut renderer) = blocked_by_a_filling_overlay();
        let final_height = HEIGHT + 6;
        let now = Instant::now();
        let last = now + Duration::from_millis(20);
        renderer.observe_resize(WIDTH, HEIGHT + 2, false, now);
        renderer.observe_resize(WIDTH, HEIGHT + 4, false, now + Duration::from_millis(10));
        renderer.observe_resize(WIDTH, final_height, false, last);

        assert!(
            !renderer.reflow_due(now + super::RESIZE_QUIET_PERIOD),
            "an earlier notification's deadline survived a later one"
        );
        assert!(renderer.reflow_due(last + super::RESIZE_QUIET_PERIOD));

        let before = renderer.reconstruction_entries;
        state.reduce(UiEvent::Resize {
            width: WIDTH,
            height: final_height,
        });
        state.reduce(UiEvent::Key(Key::Esc));
        let outcome = renderer
            .reconstruct_now(&mut state, WIDTH, final_height)
            .expect("reconstruction once eligible");

        assert_eq!(outcome, ReflowOutcome::Reconstructed);
        assert_eq!(
            renderer.reconstruction_entries,
            before + 1,
            "three coalesced resizes did not produce exactly one reconstruction"
        );
        assert_eq!(
            renderer.last_reflowed_size(),
            Some(Size::new(WIDTH, final_height)),
            "the reconstruction recorded a size other than the latest observed"
        );
        assert!(!renderer.resize_pending());
    }

    /// A resize while blocked is the exception: it changes the geometry the
    /// coverage was measured against, so the request becomes due again.
    #[test]
    fn a_resize_while_blocked_schedules_a_fresh_attempt() {
        let (_state, mut renderer) = blocked_by_a_filling_overlay();
        let now = Instant::now();

        renderer.observe_resize(WIDTH, HEIGHT + 4, false, now);

        assert!(!renderer.reflow.is_blocked());
        assert!(renderer.resize_pending());
        assert!(renderer.reflow_due(now + super::RESIZE_QUIET_PERIOD));
    }

    /// A reconstruction that ran discharges the request, whichever door it came
    /// through.
    ///
    /// The closing frame uncovers the transcript, which re-arms the blocked
    /// request; the same frame is then refused and reconstructed. Leaving the timer
    /// armed buys a second purge and replay of history that was just rebuilt.
    #[test]
    fn a_reconstruction_from_a_refusal_discharges_the_re_armed_request() {
        let (mut state, mut renderer) = blocked_by_a_filling_overlay();
        state.reduce(UiEvent::Key(Key::Esc));
        let before = renderer.reconstruction_entries;
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("picker closed");

        assert_eq!(
            renderer.reconstruction_entries,
            before + 1,
            "the uncovered frame was not reconstructed"
        );
        assert!(!renderer.reflow.is_blocked());
        assert!(
            !renderer.resize_pending(),
            "a completed reconstruction left a timer armed for a duplicate"
        );
    }

    /// And through the scheduled door: a successful replay ends a block, so the
    /// event loop's own completion call must not leave one alive.
    #[test]
    fn a_scheduled_reconstruction_discharges_a_block_it_replayed_past() {
        let (mut state, mut renderer) = blocked_by_a_filling_overlay();
        renderer.observe_resize(WIDTH, HEIGHT, false, Instant::now());
        state.reduce(UiEvent::Key(Key::Esc));
        let outcome = renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect("scheduled reconstruction");

        assert_eq!(outcome, ReflowOutcome::Reconstructed);
        assert!(
            !renderer.reflow.is_blocked(),
            "a successful scheduled replay left the old blocked request alive"
        );
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("ordinary update");
        assert!(
            !renderer.resize_pending(),
            "a stale block re-armed the timer after the replay that satisfied it"
        );
    }

    /// A covered append after a bounded replay. The driver cannot place it, this
    /// renderer replaces history, and every canonical row survives exactly once.
    ///
    /// A band-scroll fallback for the append would evict past the rows the
    /// overlay hides, putting native scrollback out of canonical order until the
    /// overlay closed.
    #[test]
    fn a_refused_frame_is_reconstructed_and_loses_no_transcript_row() {
        let mut state = session(8);
        // A cap that bites, so the replay leaves no offset into the canonical rows
        // and the next covered append has to be refused.
        let mut renderer = renderer(Some(4));
        renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect("bounded reconstruction");

        // A palette over the transcript: tall enough to hide rows, short enough to
        // leave a band, which is the state where a fresh row still has somewhere
        // to go.
        state
            .screen_mut()
            .set_input_with_registry("/theme", &test_registry());
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("palette open");

        state
            .screen_mut()
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                99,
                LiveContent::Echo("uniquenotice".to_string()),
            ));
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("covered append");

        // The claim is not that every canonical row is here — the bounded policy
        // omitted the middle ones, which contract 10 permits. It is that the rows
        // the replay does carry are each here once, in order, and that the row
        // which arrived under the overlay is among them.
        let rows = terminal(&renderer);
        assert_no_row_twice(&rows);
        assert_rows_in_canonical_order(&rows);
        assert_eq!(
            occurrences(&rows, "PLUTO"),
            1,
            "the replay dropped the session header: {rows:?}"
        );
        // Contract 6: a notice arriving while a band exists appears as it arrives,
        // not at the close. Here the reconstruction is what places it.
        assert_eq!(
            occurrences(&rows, "uniquenotice"),
            1,
            "the row that arrived under the overlay is missing or doubled: {rows:?}"
        );

        // And again at the unobscured checkpoint, where the close owes back every
        // row it was covering.
        state.reduce(UiEvent::Key(Key::Esc));
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("palette closed");
        let rows = terminal(&renderer);
        assert_no_row_twice(&rows);
        assert_rows_in_canonical_order(&rows);
        assert_eq!(
            occurrences(&rows, "uniquenotice"),
            1,
            "the close lost or doubled the notice: {rows:?}"
        );
    }

    fn assert_no_row_twice(rows: &[String]) {
        for index in 0..=99 {
            let row = format!("uniquerow{index:02}");
            let count = occurrences(rows, &row);
            assert!(count <= 1, "{row} appears {count} times: {rows:?}");
        }
        assert!(
            occurrences(rows, "PLUTO") <= 1,
            "the session header appears twice: {rows:?}"
        );
    }

    /// The transcript rows present appear in canonical order across scrollback and
    /// then the screen. A reconstruction that banked a row past a covered one
    /// leaves them out of order, which is the defect the refusal exists to stop.
    fn assert_rows_in_canonical_order(rows: &[String]) {
        let seen: Vec<usize> = rows
            .iter()
            .filter_map(|row| row.split_once("uniquerow"))
            .filter_map(|(_, rest)| rest.get(..2).and_then(|n| n.parse().ok()))
            .collect();
        assert!(
            seen.windows(2).all(|pair| pair[0] < pair[1]),
            "transcript rows are out of canonical order: {seen:?} in {rows:?}"
        );
    }

    #[derive(Clone, Debug, Default)]
    struct SharedBytes(Rc<RefCell<Vec<u8>>>);

    impl Write for SharedBytes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedBytes {
        fn take(&self) -> Vec<u8> {
            std::mem::take(&mut *self.0.borrow_mut())
        }
    }

    fn encode_hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut encoded = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        encoded
    }

    const WRAP_SESSION: &str = "wez-width-fixture";
    const WRAP_HEIGHT: u16 = 10;
    const WRAP_CAP: usize = 24;
    const WRAP_DRAFT: &str = "INPUT-LINE-ONE\nINPUT-LINE-TWO\nINPUT-LINE-THREE";

    fn add_fixture_turn(state: &mut UiState, index: usize) {
        let prompt = format!("fixture request {index:02}");
        let response = format!(
            "ANS{index:02} begin {} middle {} finish",
            "long-transcript-word ".repeat(3),
            "width-sensitive-content ".repeat(3),
        );
        state.reduce(UiEvent::Paste(prompt));
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::SubmitPrompt(_)))
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            response.clone(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete { response },
        )));
    }

    fn fixture_state() -> UiState {
        let mut state = UiState::new(test_registry());
        state.set_agent("build".to_string());
        state.start_session(WRAP_SESSION);
        for index in 0..10 {
            add_fixture_turn(&mut state, index);
        }
        state.reduce(UiEvent::Paste(WRAP_DRAFT.to_string()));
        state
    }

    fn frame_json(frame: &RenderFrame) -> serde_json::Value {
        let lines: Vec<serde_json::Value> = frame
            .lines
            .iter()
            .map(|line| {
                let region = match line.region {
                    Region::Cement => "cement",
                    Region::Live => "live",
                    Region::Palette => "palette",
                    Region::StateBand => "state-band",
                    Region::InputChrome => "input-chrome",
                    Region::InputContent => "input-content",
                    Region::Status => "status",
                };
                serde_json::json!({
                    "region": region,
                    "cement_id": line.cement_id,
                    "text": line.plain_text(),
                    "cells": line.display_width(),
                })
            })
            .collect();
        let cursor = frame.cursor.map(|cursor| {
            serde_json::json!({
                "x": cursor.column,
                "rows_up": cursor.rows_up,
                "y": frame.viewport.height.saturating_sub(1).saturating_sub(cursor.rows_up),
                "visible": true,
            })
        });
        serde_json::json!({
            "geometry": {"columns": frame.viewport.width, "rows": frame.viewport.height},
            "lines": lines,
            "cursor": cursor,
            "complete_emission": {
                "emitted_cement": complete_emission_state(frame).emitted_cement,
                "emitted_rows": complete_emission_state(frame).emitted_rows,
            }
        })
    }

    fn frame_from_reflow(
        state: &mut UiState,
        theme: &Theme,
        width: u16,
        height: u16,
        cap: Option<usize>,
    ) -> (RenderFrame, String, serde_json::Value) {
        let (layout, emission, formatted_items, scope) =
            state.reflow_frame(theme, width, height, cap);
        let frame =
            FrameCompiler::new(theme.clone()).compile_layout(layout, Size::new(width, height));
        let scope = match scope {
            pluto_tui::render::ReplayScope::Complete => "complete",
            pluto_tui::render::ReplayScope::Bounded => "bounded",
        };
        (
            frame,
            scope.to_string(),
            serde_json::json!({
                "scope": scope,
                "emission": {
                    "emitted_cement": emission.emitted_cement,
                    "emitted_rows": emission.emitted_rows,
                },
                "formatted_items": formatted_items,
            }),
        )
    }

    fn glyph_probes(glyphs: &std::collections::BTreeSet<char>) -> Vec<serde_json::Value> {
        glyphs
            .iter()
            .map(|glyph| {
                let shared = SharedBytes::default();
                let mut backend = CrosstermBackend::with_writer(shared.clone());
                backend
                    .command(TerminalCommand::MoveTo { column: 0, row: 0 })
                    .expect("move to glyph probe origin");
                backend
                    .command(TerminalCommand::Clear(ClearMode::CurrentLine))
                    .expect("clear glyph probe row");
                backend
                    .write(&RenderLine::new(Region::Live, format!("A{glyph}B")))
                    .expect("write glyph probe");
                backend.flush().expect("flush glyph probe");
                let bytes = shared.take();
                serde_json::json!({
                    "glyph": glyph.to_string(),
                    "cell_width": pluto_tui::geometry::char_width(*glyph),
                    "expected_row": format!("A{glyph}B"),
                    "expected_cursor_x": 2 + pluto_tui::geometry::char_width(*glyph),
                    "bytes_hex": encode_hex(&bytes),
                })
            })
            .collect()
    }

    fn exported_checkpoint(
        index: usize,
        label: &str,
        kind: &str,
        frame: &RenderFrame,
        bytes: Vec<u8>,
        details: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "index": index,
            "label": label,
            "kind": kind,
            "width": frame.viewport.width,
            "height": frame.viewport.height,
            "bytes_hex": encode_hex(&bytes),
            "expected_frame": frame_json(frame),
            "details": details,
        })
    }

    /// Export production renderer bytes for a reducer-driven UI lifecycle.
    /// Run explicitly with PLUTO_TERMINAL_EXPORT_FILE set; this stays out of
    /// ordinary test execution and never expands the production renderer API.
    #[test]
    #[ignore = "opt-in private terminal experiment exporter"]
    fn export_headless_application_wrap_fixture() {
        let export_path = std::env::var_os("PLUTO_TERMINAL_EXPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("PLUTO_TERMINAL_EXPORT_FILE must name the explicit export destination");
        let theme = Theme::dark();
        let mut actual_state = fixture_state();
        let mut shadow_state = fixture_state();
        let shared = SharedBytes::default();
        let backend = CrosstermBackend::with_writer(shared.clone());
        let mut renderer = ActiveRenderer::with_backend(
            backend,
            theme.clone(),
            40,
            WRAP_HEIGHT,
            Position::new(0, 0),
            None,
        );
        let mut checkpoints = Vec::new();
        let mut index = 0;

        // This initial update uses the normal unlimited renderer policy. It
        // records the real Update/refusal/reconstruction route before the
        // bounded replay below changes that policy.
        renderer
            .render(&mut actual_state, 40, WRAP_HEIGHT, FrameRequest::Update)
            .expect("initial application update");
        let expected = FrameCompiler::new(theme.clone()).compile_layout(
            shadow_state.render_frame(&theme, 40, WRAP_HEIGHT),
            Size::new(40, WRAP_HEIGHT),
        );
        checkpoints.push(exported_checkpoint(
            index,
            "initial-update-40",
            "update",
            &expected,
            shared.take(),
            serde_json::json!({
                "reconstruction_entries": renderer.reconstruction_entries,
                "actual_frame": frame_json(&renderer.previous),
                "expected_marker_ids": (0..10).map(|n| format!("ANS{n:02}")).collect::<Vec<_>>(),
                "physical_contract": "full-frame",
            }),
        ));
        index += 1;

        renderer.resize_reflow_max_rows = Some(WRAP_CAP);
        let replay = renderer
            .reconstruct_now(&mut actual_state, 40, WRAP_HEIGHT)
            .expect("bounded application replay");
        let (expected, _scope, replay_detail) =
            frame_from_reflow(&mut shadow_state, &theme, 40, WRAP_HEIGHT, Some(WRAP_CAP));
        let bounded_markers = expected_cement_markers(&expected);
        checkpoints.push(exported_checkpoint(
            index,
            "bounded-replay-40",
            "replay",
            &expected,
            shared.take(),
            serde_json::json!({
                "reflow_outcome": format!("{replay:?}"),
                "reconstruction_entries": renderer.reconstruction_entries,
                "replay": replay_detail,
                "expected_marker_ids": expected_cement_markers(&expected),
                "physical_contract": "full-frame",
            }),
        ));
        index += 1;

        for (state, label) in [(&mut actual_state, "actual"), (&mut shadow_state, "shadow")] {
            let submitted = state.screen().composer().text().to_string();
            assert_eq!(
                submitted, WRAP_DRAFT,
                "{label} multiline draft changed before submit"
            );
            let effects = state.reduce(UiEvent::Key(Key::Enter));
            assert!(effects.iter().any(|effect| {
                matches!(effect, UiEffect::SubmitPrompt(prompt) if prompt == WRAP_DRAFT)
            }));
            let response = format!(
                "ANS10 begin {} middle {} finish",
                "long-transcript-word ".repeat(3),
                "width-sensitive-content ".repeat(3),
            );
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
                response.clone(),
            ))));
            state.reduce(UiEvent::App(PlutoEvent::Agent(
                AgentEvent::PromptTurnComplete { response },
            )));
            state.reduce(UiEvent::Paste(WRAP_DRAFT.to_string()));
        }
        renderer
            .render(&mut actual_state, 40, WRAP_HEIGHT, FrameRequest::Update)
            .expect("ordinary append after bounded replay");
        let expected = FrameCompiler::new(theme.clone()).compile_layout(
            shadow_state.render_frame(&theme, 40, WRAP_HEIGHT),
            Size::new(40, WRAP_HEIGHT),
        );
        checkpoints.push(exported_checkpoint(
            index,
            "append-after-bounded-40",
            "update",
            &expected,
            shared.take(),
            serde_json::json!({
                "reconstruction_entries": renderer.reconstruction_entries,
                "actual_frame": frame_json(&renderer.previous),
                "expected_marker_ids": bounded_markers.iter().cloned().chain(["ANS10".to_string()]).collect::<Vec<_>>(),
                "physical_contract": "full-frame",
            }),
        ));
        index += 1;

        actual_state.reduce(UiEvent::Resize {
            width: 32,
            height: WRAP_HEIGHT,
        });
        shadow_state.reduce(UiEvent::Resize {
            width: 32,
            height: WRAP_HEIGHT,
        });
        renderer.observe_resize(32, WRAP_HEIGHT, false, Instant::now());
        checkpoints.push(serde_json::json!({
            "index": index,
            "label": "native-resize-32",
            "kind": "native-resize",
            "width": 32,
            "height": WRAP_HEIGHT,
            "bytes_hex": "",
            "expected_frame": {"geometry": {"columns": 32, "rows": WRAP_HEIGHT}, "lines": [], "cursor": null},
            "details": {
                "resize_from": {"columns": 40, "rows": WRAP_HEIGHT},
                "resize_to": {"columns": 32, "rows": WRAP_HEIGHT},
                "physical_contract": "geometry-only",
            },
        }));
        index += 1;

        renderer
            .render(
                &mut actual_state,
                32,
                WRAP_HEIGHT,
                FrameRequest::ResizePreview,
            )
            .expect("32-column resize preview");
        renderer.mark_previewed();
        let expected = FrameCompiler::new(theme.clone()).compile_layout(
            shadow_state.preview_frame(&theme, 32, WRAP_HEIGHT),
            Size::new(32, WRAP_HEIGHT),
        );
        checkpoints.push(exported_checkpoint(
            index,
            "resize-preview-32",
            "update",
            &expected,
            shared.take(),
            serde_json::json!({
                "actual_frame": frame_json(&renderer.previous),
                "physical_contract": "live-frame",
                "expected_live_top": 2,
            }),
        ));
        index += 1;

        let replay = renderer
            .reconstruct_now(&mut actual_state, 32, WRAP_HEIGHT)
            .expect("32-column settled reconstruction");
        let (expected, _scope, replay_detail) =
            frame_from_reflow(&mut shadow_state, &theme, 32, WRAP_HEIGHT, Some(WRAP_CAP));
        checkpoints.push(exported_checkpoint(
            index,
            "resize-replay-32",
            "replay",
            &expected,
            shared.take(),
            serde_json::json!({
                "reflow_outcome": format!("{replay:?}"),
                "reconstruction_entries": renderer.reconstruction_entries,
                "replay": replay_detail,
                "expected_marker_ids": expected_cement_markers(&expected),
                "physical_contract": "full-frame",
            }),
        ));
        index += 1;

        actual_state.reduce(UiEvent::Resize {
            width: 40,
            height: WRAP_HEIGHT,
        });
        shadow_state.reduce(UiEvent::Resize {
            width: 40,
            height: WRAP_HEIGHT,
        });
        renderer.observe_resize(40, WRAP_HEIGHT, false, Instant::now());
        checkpoints.push(serde_json::json!({
            "index": index,
            "label": "native-resize-40",
            "kind": "native-resize",
            "width": 40,
            "height": WRAP_HEIGHT,
            "bytes_hex": "",
            "expected_frame": {"geometry": {"columns": 40, "rows": WRAP_HEIGHT}, "lines": [], "cursor": null},
            "details": {
                "resize_from": {"columns": 32, "rows": WRAP_HEIGHT},
                "resize_to": {"columns": 40, "rows": WRAP_HEIGHT},
                "physical_contract": "geometry-only",
            },
        }));
        index += 1;

        renderer
            .render(
                &mut actual_state,
                40,
                WRAP_HEIGHT,
                FrameRequest::ResizePreview,
            )
            .expect("40-column resize preview");
        renderer.mark_previewed();
        let expected = FrameCompiler::new(theme.clone()).compile_layout(
            shadow_state.preview_frame(&theme, 40, WRAP_HEIGHT),
            Size::new(40, WRAP_HEIGHT),
        );
        checkpoints.push(exported_checkpoint(
            index,
            "resize-preview-40",
            "update",
            &expected,
            shared.take(),
            serde_json::json!({
                "actual_frame": frame_json(&renderer.previous),
                "physical_contract": "live-frame",
                "expected_live_top": 2,
            }),
        ));
        index += 1;

        let replay = renderer
            .reconstruct_now(&mut actual_state, 40, WRAP_HEIGHT)
            .expect("40-column settled reconstruction");
        let (expected, _scope, replay_detail) =
            frame_from_reflow(&mut shadow_state, &theme, 40, WRAP_HEIGHT, Some(WRAP_CAP));
        checkpoints.push(exported_checkpoint(
            index,
            "resize-replay-40",
            "replay",
            &expected,
            shared.take(),
            serde_json::json!({
                "reflow_outcome": format!("{replay:?}"),
                "reconstruction_entries": renderer.reconstruction_entries,
                "replay": replay_detail,
                "expected_marker_ids": expected_cement_markers(&expected),
                "physical_contract": "full-frame",
            }),
        ));

        let mut glyphs = std::collections::BTreeSet::new();
        for checkpoint in &checkpoints {
            if let Some(lines) = checkpoint["expected_frame"]["lines"].as_array() {
                for line in lines {
                    if let Some(text) = line["text"].as_str() {
                        glyphs.extend(text.chars().filter(|character| !character.is_ascii()));
                    }
                }
            }
        }
        let fixed_width_controls: Vec<serde_json::Value> = [40_u16, 32_u16]
            .into_iter()
            .map(|width| {
                let mut control_state = fixture_state();
                let (layout, _, _, _) =
                    control_state.reflow_frame(&theme, width, WRAP_HEIGHT, None);
                let frame = FrameCompiler::new(theme.clone())
                    .compile_layout(layout, Size::new(width, WRAP_HEIGHT));
                let response_rows: Vec<String> = frame
                    .lines
                    .iter()
                    .map(RenderLine::plain_text)
                    .filter(|line| line.contains("ANS00"))
                    .collect();
                let input_rows: Vec<String> = frame
                    .lines
                    .iter()
                    .filter(|line| {
                        matches!(line.region, Region::InputChrome | Region::InputContent)
                    })
                    .map(RenderLine::plain_text)
                    .filter(|line| line.contains("INPUT-LINE"))
                    .collect();
                serde_json::json!({
                    "width": width,
                    "response_rows": response_rows,
                    "input_rows": input_rows,
                    "cursor": frame.cursor.map(|cursor| serde_json::json!({
                        "x": cursor.column,
                        "rows_up": cursor.rows_up,
                        "y": (WRAP_HEIGHT - 1).saturating_sub(cursor.rows_up),
                    })),
                })
            })
            .collect();
        assert_eq!(
            fixed_width_controls[0]["response_rows"],
            serde_json::json!(["ANS00 begin long-transcript-word"])
        );
        assert_eq!(
            fixed_width_controls[1]["response_rows"],
            serde_json::json!(["ANS00 begin"])
        );
        assert_eq!(
            fixed_width_controls[0]["cursor"],
            serde_json::json!({"x": 18, "rows_up": 2, "y": 7})
        );
        assert_eq!(
            fixed_width_controls[0]["input_rows"],
            serde_json::json!([
                "│ ❯ INPUT-LINE-ONE                    │",
                "│ INPUT-LINE-TWO                      │",
                "│ INPUT-LINE-THREE                    │",
            ])
        );
        assert_eq!(
            fixed_width_controls[1]["cursor"],
            serde_json::json!({"x": 18, "rows_up": 3, "y": 6})
        );
        assert_eq!(
            fixed_width_controls[1]["input_rows"],
            serde_json::json!([
                "│ ❯ INPUT-LINE-ONE            │",
                "│ INPUT-LINE-TWO              │",
                "│ INPUT-LINE-THREE            │",
            ])
        );
        let document = serde_json::json!({
            "schema": "pluto.application-wrap.v1",
            "session_id": WRAP_SESSION,
            "history_cap_rows": WRAP_CAP,
            "draft": WRAP_DRAFT,
            "checkpoints": checkpoints,
            "glyph_probes": glyph_probes(&glyphs),
            "fixed_width_controls": fixed_width_controls,
            "fixed_controls": {
                "multiline_caret": {"draft": WRAP_DRAFT, "expected_lines": 3},
            },
        });
        std::fs::write(
            &export_path,
            serde_json::to_vec_pretty(&document).expect("serialize application fixture"),
        )
        .expect("write application fixture export");
    }

    fn expected_cement_markers(frame: &RenderFrame) -> Vec<String> {
        let mut markers = Vec::new();
        for line in frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
        {
            let text = line.plain_text();
            for token in text.split_whitespace() {
                if token.starts_with("ANS") && token.len() == 5 {
                    let marker = token.to_string();
                    if markers.last() != Some(&marker) {
                        markers.push(marker);
                    }
                }
            }
        }
        markers
    }

    /// The replay is this renderer's, with its retention bound and its retained
    /// header — not a suffix the driver chose.
    ///
    /// The row cap is two, far short of the transcript, so a plain suffix could
    /// not contain the session header. Its presence is what says the bound was
    /// applied by `reflow_frame` and reported as `ReplayScope::Bounded`.
    #[test]
    fn the_reconstruction_replays_this_renderers_bounded_history() {
        let mut state = session(8);
        let mut renderer = renderer(Some(2));
        renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect("bounded reconstruction");

        let rows = terminal(&renderer);
        assert_eq!(
            occurrences(&rows, "PLUTO"),
            1,
            "the bounded replay dropped the session header: {rows:?}"
        );
        assert_eq!(
            occurrences(&rows, "uniquerow07"),
            1,
            "the bounded replay dropped the newest row: {rows:?}"
        );
        assert_eq!(
            occurrences(&rows, "uniquerow00"),
            0,
            "the bound did not bite, so this proves nothing about it: {rows:?}"
        );
    }

    /// An overlay filling the viewport leaves nothing to replay into. The
    /// reconstruction defers, the request stays pending rather than being marked
    /// done, and the timer disarms so nothing retries into the same overlay. The
    /// first frame that uncovers the transcript re-arms it.
    #[test]
    fn a_deferred_reconstruction_stays_pending_and_is_re_armed_when_uncovered() {
        let mut state = session(8);
        let mut renderer = renderer(Some(4));
        // A model picker over a twelve-row pane fills it, which is the state with
        // no band to replay into.
        state.screen_mut().open_model_picker();
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("picker open");

        let now = Instant::now();
        renderer.observe_resize(WIDTH, HEIGHT - 1, false, now);
        assert!(renderer.reflow_due(now + super::RESIZE_QUIET_PERIOD));

        let outcome = renderer
            .reconstruct_now(&mut state, WIDTH, HEIGHT)
            .expect("deferred reconstruction");
        assert_eq!(
            outcome,
            ReflowOutcome::Deferred,
            "the deferral was not reported, so the loop would mark the reflow done"
        );
        assert!(
            !renderer.reflow_due(now + super::RESIZE_QUIET_PERIOD * 100),
            "a blocked reconstruction kept retrying into the same overlay"
        );

        state.reduce(UiEvent::Key(Key::Esc));
        assert!(
            state.screen().model_picker().is_none(),
            "the picker is still up"
        );
        renderer
            .render(&mut state, WIDTH, HEIGHT, FrameRequest::Update)
            .expect("picker closed");
        assert!(
            renderer.reflow_due(Instant::now()),
            "the request was lost when the transcript was uncovered again"
        );
    }
}
