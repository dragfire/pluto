use std::time::{Duration, Instant};

use anyhow::Result;

use crate::ui::state::UiState;
use pluto_tui::backend::CrosstermBackend;
use pluto_tui::driver::{FrameDriver, overlay_fills_viewport};
use pluto_tui::frame::FrameCompiler;
use pluto_tui::geometry::{Position, Size, inline_content_width};
use pluto_tui::render::{ReflowOutcome, RenderFrame, RenderIntent, ReplayScope};
use pluto_tui::theme::Theme;

/// The active render pipeline. Built from the new `FrameCompiler` +
/// `FrameDriver` path only.
pub(super) struct ActiveRenderer {
    compiler: FrameCompiler,
    driver: FrameDriver<CrosstermBackend<std::io::Stdout>>,
    previous: RenderFrame,
    reflow: TranscriptReflowState,
    resize_reflow_max_rows: Option<usize>,
    /// Set when the last reflow found an overlay filling the viewport and
    /// replayed nothing. The loop must reissue the reflow rather than mark it
    /// done, so the bounded history this renderer prepares is the one replayed.
    reflow_deferred: bool,
}

#[derive(Debug)]
struct TranscriptReflowState {
    last_observed_size: Option<Size>,
    last_reflowed_size: Option<Size>,
    pending_until: Option<Instant>,
    preview_dirty: bool,
    resize_during_stream: bool,
    followup_recheck_pending: bool,
    /// A reflow found the viewport covered and replayed nothing. The timer is
    /// disarmed while this holds: every retry would format the bounded history
    /// again only to discover the same overlay. The first frame that uncovers
    /// the transcript re-arms it.
    blocked: bool,
}

const RESIZE_QUIET_PERIOD: Duration = Duration::from_millis(75);

impl TranscriptReflowState {
    fn new() -> Self {
        Self {
            last_observed_size: None,
            last_reflowed_size: None,
            pending_until: None,
            preview_dirty: false,
            resize_during_stream: false,
            followup_recheck_pending: false,
            blocked: false,
        }
    }

    fn observe_resize(&mut self, size: Size, stream_active: bool, now: Instant) {
        if self.last_observed_size == Some(size) {
            if self.pending_until.is_some() {
                self.pending_until = Some(now + RESIZE_QUIET_PERIOD);
                self.preview_dirty = true;
                self.resize_during_stream |= stream_active;
            } else if self.last_reflowed_size != Some(size) {
                self.pending_until = Some(now + RESIZE_QUIET_PERIOD);
                self.preview_dirty = true;
                self.resize_during_stream |= stream_active;
                self.followup_recheck_pending = false;
            }
            return;
        }
        self.last_observed_size = Some(size);
        self.pending_until = Some(now + RESIZE_QUIET_PERIOD);
        self.preview_dirty = true;
        self.resize_during_stream |= stream_active;
        self.followup_recheck_pending = false;
    }

    fn preview_due(&self, _now: Instant) -> bool {
        self.preview_dirty && self.pending_until.is_some()
    }

    fn reflow_due(&self, now: Instant) -> bool {
        self.pending_until.is_some_and(|deadline| deadline <= now)
    }

    fn mark_previewed(&mut self) {
        self.preview_dirty = false;
    }

    fn mark_preview_dirty(&mut self) {
        if self.pending_until.is_some() {
            self.preview_dirty = true;
        }
    }

    fn mark_reflowed(&mut self, size: Size) {
        self.last_reflowed_size = Some(size);
        self.pending_until = None;
        self.preview_dirty = false;
        self.followup_recheck_pending = true;
    }

    fn take_stream_finish_reflow(&mut self) -> bool {
        if !self.resize_during_stream {
            return false;
        }
        self.resize_during_stream = false;
        self.schedule_immediate_reflow();
        true
    }

    fn schedule_immediate_reflow(&mut self) {
        self.pending_until = Some(Instant::now());
    }

    fn mark_blocked(&mut self) {
        self.pending_until = None;
        self.preview_dirty = false;
        self.blocked = true;
    }

    /// Re-arm a blocked reflow now that a frame has uncovered the transcript.
    fn observe_uncovered(&mut self) -> bool {
        if !self.blocked {
            return false;
        }
        self.blocked = false;
        self.schedule_immediate_reflow();
        true
    }
}

impl ActiveRenderer {
    pub(super) fn new(
        theme: Theme,
        width: u16,
        height: u16,
        initial_cursor: Position,
        resize_reflow_max_rows: Option<usize>,
    ) -> Self {
        let size = Size::new(width, height);
        Self {
            compiler: FrameCompiler::new(theme),
            driver: FrameDriver::with_viewport(
                CrosstermBackend::new(),
                size,
                initial_cursor,
                resize_reflow_max_rows,
            ),
            previous: RenderFrame::default(),
            reflow: TranscriptReflowState::new(),
            resize_reflow_max_rows,
            reflow_deferred: false,
        }
    }

    pub(super) fn set_theme(&mut self, theme: Theme) {
        self.compiler.set_theme(theme);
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
        self.reflow.schedule_immediate_reflow();
    }

    /// Record a pending resize. No terminal I/O occurs until the next render.
    pub(super) fn observe_resize(
        &mut self,
        width: u16,
        height: u16,
        stream_active: bool,
        now: Instant,
    ) {
        self.reflow
            .observe_resize(Size::new(width, height), stream_active, now);
        self.driver.on_resize();
    }

    pub(super) fn preview_due(&self, now: Instant) -> bool {
        self.reflow.preview_due(now)
    }

    pub(super) fn reflow_due(&self, now: Instant) -> bool {
        self.reflow.reflow_due(now)
    }

    pub(super) fn resize_deadline(&self) -> Option<Instant> {
        self.reflow.pending_until
    }

    pub(super) fn mark_previewed(&mut self) {
        self.reflow.mark_previewed();
    }

    pub(super) fn mark_preview_dirty(&mut self) {
        self.reflow.mark_preview_dirty();
    }

    pub(super) fn mark_reflowed(&mut self, size: Size) {
        self.reflow.mark_reflowed(size);
    }

    pub(super) fn take_followup_recheck(&mut self) -> bool {
        std::mem::take(&mut self.reflow.followup_recheck_pending)
    }

    pub(super) fn last_reflowed_size(&self) -> Option<Size> {
        self.reflow.last_reflowed_size
    }

    pub(super) fn on_stream_finished(&mut self) -> bool {
        self.reflow.take_stream_finish_reflow()
    }

    pub(super) fn reflow_deferred(&self) -> bool {
        self.reflow_deferred
    }

    pub(super) fn resize_pending(&self) -> bool {
        self.reflow.pending_until.is_some()
    }

    pub(super) fn postpone_reflow(&mut self, now: Instant) {
        self.reflow.pending_until = Some(now + RESIZE_QUIET_PERIOD);
    }

    /// Normalize/cement once, then emit through the frame driver.
    /// Rows between the caret and the bottom of the frame last drawn — the
    /// composer's lower border and the status line. Anything printed after the
    /// UI has to clear them, or it lands on top of the frame instead of below
    /// it: the terminal cursor is parked in the composer, not at the end.
    pub(super) fn rows_below_cursor(&self) -> u16 {
        self.previous.cursor.map_or(0, |cursor| cursor.rows_up)
    }

    pub(super) fn render(
        &mut self,
        state: &mut UiState,
        width: u16,
        height: u16,
        intent: RenderIntent,
    ) -> Result<()> {
        if inline_content_width(width).is_none() {
            return Ok(());
        }

        if intent == RenderIntent::ResizeReflow {
            let (layout, emission, formatted) = state.reflow_frame(
                self.compiler.theme(),
                width,
                height,
                self.resize_reflow_max_rows,
            );
            let frame = self
                .compiler
                .compile_layout(layout, Size::new(width, height));
            // Provenance of the replay, which the driver cannot recover: the
            // frame is compiled from history this call already truncated.
            let scope = if formatted < state.screen().transcript().cemented().len() {
                ReplayScope::Bounded
            } else {
                ReplayScope::Complete
            };
            let outcome = self
                .driver
                .render_reflow_with_emission(&frame, emission, scope)?;
            self.previous = frame;
            self.reflow_deferred = outcome == ReflowOutcome::Deferred;
            if self.reflow_deferred {
                self.reflow.mark_blocked();
            }
            return Ok(());
        }

        let normalized = match intent {
            RenderIntent::ResizePreview => {
                state.preview_frame(self.compiler.theme(), width, height)
            }
            RenderIntent::Update | RenderIntent::ResizeReflow => {
                state.render_frame(self.compiler.theme(), width, height)
            }
        };
        let frame = self
            .compiler
            .compile_layout(normalized, Size::new(width, height));
        self.driver.render_with_intent(
            &frame,
            &self.previous,
            intent,
            self.resize_reflow_max_rows,
        )?;
        if !overlay_fills_viewport(&frame) {
            self.reflow.observe_uncovered();
        }
        self.previous = frame;
        Ok(())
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
        state.mark_reflowed(Size::new(40, 10));
        assert!(state.take_stream_finish_reflow());
        assert!(state.pending_until.is_some());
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
        state.mark_reflowed(Size::new(80, 20));

        state.observe_resize(final_size, false, now);

        assert_eq!(state.last_observed_size, Some(final_size));
        assert_eq!(state.last_reflowed_size, Some(Size::new(80, 20)));
        assert!(state.pending_until.is_some());
    }

    /// Pins the Change-1 trigger without building an `ActiveRenderer`, which
    /// would need a live terminal: `set_theme`'s whole contribution is this
    /// call, and the event loop keys off `pending_until` alone.
    #[test]
    fn an_immediate_reflow_is_due_at_once() {
        let mut state = TranscriptReflowState::new();
        let now = Instant::now();
        assert!(!state.reflow_due(now));

        state.schedule_immediate_reflow();

        assert!(state.pending_until.is_some());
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

        assert!(state.pending_until.is_some());
        assert_eq!(state.last_reflowed_size, None);
        // Re-arming is one-shot: a later uncovered frame is not another reflow.
        assert!(!state.observe_uncovered());
    }

    #[test]
    fn reflow_schedules_exactly_one_late_size_recheck() {
        let mut state = TranscriptReflowState::new();
        state.mark_reflowed(Size::new(80, 20));
        assert!(std::mem::take(&mut state.followup_recheck_pending));
        assert!(!std::mem::take(&mut state.followup_recheck_pending));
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
