use std::time::{Duration, Instant};

use anyhow::Result;
use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::Renderer;
use crate::ui::backend::CrosstermBackend;
use crate::ui::frame::FrameCompiler;
use crate::ui::geometry::Size;
use crate::ui::render::{RenderFrame, RenderIntent};
use crate::ui::shadow::{NewDriver, ShadowController};
use crate::ui::state::UiState;
use crate::ui::term::{StdoutSink, TeeSink, VirtualTerminal};

/// The active render pipeline. `New` is the production path; `Legacy` is an
/// explicit rollback. `Shadow` keeps legacy authoritative for stdout while
/// comparing it with the new pipeline in memory.
enum RendererPipeline {
    New(Box<NewRenderer>),
    Legacy(Box<Renderer<StdoutSink>>),
    Shadow(Box<ShadowRenderer>),
}

pub(super) struct ActiveRenderer {
    pipeline: RendererPipeline,
    reflow: TranscriptReflowState,
    resize_reflow_max_rows: Option<usize>,
}

#[derive(Debug)]
struct TranscriptReflowState {
    last_observed_size: Option<Size>,
    last_reflowed_size: Option<Size>,
    pending_until: Option<Instant>,
    preview_dirty: bool,
    resize_during_stream: bool,
    followup_recheck_pending: bool,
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
}

pub(super) struct NewRenderer {
    compiler: FrameCompiler,
    driver: NewDriver<CrosstermBackend<std::io::Stdout>>,
    previous: RenderFrame,
}

pub(super) struct ShadowRenderer {
    renderer: Renderer<TeeSink>,
    controller: ShadowController,
}

impl ActiveRenderer {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        theme: Theme,
        width: u16,
        height: u16,
        initial_cursor: crate::ui::geometry::Position,
        resize_reflow_max_rows: Option<usize>,
        legacy: bool,
        shadow: bool,
    ) -> Self {
        let size = Size::new(width, height);
        let pipeline = if shadow {
            let tee = TeeSink::new(StdoutSink::new(), VirtualTerminal::new(width, height));
            RendererPipeline::Shadow(Box::new(ShadowRenderer {
                renderer: Renderer::with_viewport(
                    tee,
                    theme.clone(),
                    size,
                    initial_cursor,
                    resize_reflow_max_rows,
                ),
                controller: ShadowController::new(theme, width, height),
            }))
        } else if legacy {
            RendererPipeline::Legacy(Box::new(Renderer::with_viewport(
                StdoutSink::new(),
                theme,
                size,
                initial_cursor,
                resize_reflow_max_rows,
            )))
        } else {
            RendererPipeline::New(Box::new(NewRenderer {
                compiler: FrameCompiler::new(MadSkin::default(), theme),
                driver: NewDriver::with_viewport(
                    CrosstermBackend::new(),
                    size,
                    initial_cursor,
                    resize_reflow_max_rows,
                ),
                previous: RenderFrame::default(),
            }))
        };
        Self {
            pipeline,
            reflow: TranscriptReflowState::new(),
            resize_reflow_max_rows,
        }
    }

    pub(super) fn set_theme(&mut self, theme: Theme) {
        match &mut self.pipeline {
            RendererPipeline::New(renderer) => renderer.compiler.set_theme(theme),
            RendererPipeline::Legacy(renderer) => renderer.set_theme(theme),
            RendererPipeline::Shadow(shadow) => {
                shadow.renderer.set_theme(theme.clone());
                shadow.controller.set_theme(theme);
            }
        }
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
        match &mut self.pipeline {
            RendererPipeline::New(renderer) => renderer.driver.on_resize(),
            RendererPipeline::Legacy(renderer) => renderer.on_resize(),
            RendererPipeline::Shadow(shadow) => {
                shadow.renderer.on_resize();
                shadow
                    .renderer
                    .sink_mut()
                    .shadow_mut()
                    .resize(width, height);
                shadow.controller.on_resize(width, height);
            }
        }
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

    pub(super) fn resize_pending(&self) -> bool {
        self.reflow.pending_until.is_some()
    }

    pub(super) fn postpone_reflow(&mut self, now: Instant) {
        self.reflow.pending_until = Some(now + RESIZE_QUIET_PERIOD);
    }

    /// Normalize/cement once, then emit through the selected pipeline.
    pub(super) fn render(
        &mut self,
        state: &mut UiState,
        width: u16,
        height: u16,
        intent: RenderIntent,
    ) -> Result<()> {
        if crate::ui::geometry::inline_content_width(width).is_none() {
            return Ok(());
        }

        if intent == RenderIntent::ResizeReflow {
            match &mut self.pipeline {
                RendererPipeline::New(renderer) => {
                    let (layout, emission, _) = state.reflow_frame(
                        renderer.compiler.skin(),
                        renderer.compiler.theme(),
                        width,
                        height,
                        self.resize_reflow_max_rows,
                    );
                    let frame = renderer
                        .compiler
                        .compile_layout(layout, Size::new(width, height));
                    renderer
                        .driver
                        .render_reflow_with_emission(&frame, emission)?;
                    renderer.previous = frame;
                }
                RendererPipeline::Legacy(renderer) => {
                    let (layout, emission, _) = state.reflow_frame(
                        renderer.skin(),
                        renderer.theme(),
                        width,
                        height,
                        self.resize_reflow_max_rows,
                    );
                    renderer.draw_reflow_at(layout, Size::new(width, height), emission)?;
                }
                RendererPipeline::Shadow(shadow) => {
                    let (layout, emission, _) = state.reflow_frame(
                        shadow.renderer.skin(),
                        shadow.renderer.theme(),
                        width,
                        height,
                        self.resize_reflow_max_rows,
                    );
                    shadow.renderer.draw_reflow_at(
                        layout.clone(),
                        Size::new(width, height),
                        emission,
                    )?;
                    shadow.controller.observe_reflow_layout(
                        layout,
                        emission,
                        Size::new(width, height),
                        shadow.renderer.sink().shadow(),
                    );
                }
            }
            return Ok(());
        }

        let frame = match &mut self.pipeline {
            RendererPipeline::New(renderer) => {
                let normalized = match intent {
                    RenderIntent::ResizePreview => state.preview_frame(
                        renderer.compiler.skin(),
                        renderer.compiler.theme(),
                        width,
                        height,
                    ),
                    RenderIntent::Update | RenderIntent::ResizeReflow => state.render_frame(
                        renderer.compiler.skin(),
                        renderer.compiler.theme(),
                        width,
                        height,
                    ),
                };
                let frame = renderer
                    .compiler
                    .compile_layout(normalized, Size::new(width, height));
                renderer.driver.render_with_intent(
                    &frame,
                    &renderer.previous,
                    intent,
                    self.resize_reflow_max_rows,
                )?;
                renderer.previous = frame;
                return Ok(());
            }
            RendererPipeline::Legacy(renderer) => match intent {
                RenderIntent::ResizePreview => {
                    state.preview_frame(renderer.skin(), renderer.theme(), width, height)
                }
                RenderIntent::Update | RenderIntent::ResizeReflow => {
                    state.render_frame(renderer.skin(), renderer.theme(), width, height)
                }
            },
            RendererPipeline::Shadow(shadow) => match intent {
                RenderIntent::ResizePreview => state.preview_frame(
                    shadow.renderer.skin(),
                    shadow.renderer.theme(),
                    width,
                    height,
                ),
                RenderIntent::Update | RenderIntent::ResizeReflow => state.render_frame(
                    shadow.renderer.skin(),
                    shadow.renderer.theme(),
                    width,
                    height,
                ),
            },
        };

        match &mut self.pipeline {
            RendererPipeline::New(_) => unreachable!("new renderer returns after rendering"),
            RendererPipeline::Legacy(renderer) => {
                renderer.draw_frame_with_intent_at(frame, Size::new(width, height), intent)?
            }
            RendererPipeline::Shadow(shadow) => {
                shadow.renderer.draw_frame_with_intent_at(
                    frame,
                    Size::new(width, height),
                    intent,
                )?;
                shadow.controller.observe_with_intent(
                    state.screen(),
                    Size::new(width, height),
                    shadow.renderer.sink().shadow(),
                    state.registry(),
                    intent,
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod resize_state_tests {
    use super::{RESIZE_QUIET_PERIOD, TranscriptReflowState};
    use crate::ui::geometry::Size;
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

    #[test]
    fn reflow_schedules_exactly_one_late_size_recheck() {
        let mut state = TranscriptReflowState::new();
        state.mark_reflowed(Size::new(80, 20));
        assert!(std::mem::take(&mut state.followup_recheck_pending));
        assert!(!std::mem::take(&mut state.followup_recheck_pending));
    }
}
