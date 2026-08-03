use anyhow::Result;
use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::Renderer;
use crate::ui::backend::CrosstermBackend;
use crate::ui::frame::FrameCompiler;
use crate::ui::geometry::Size;
use crate::ui::render::RenderFrame;
use crate::ui::shadow::{NewDriver, ShadowController};
use crate::ui::state::UiState;
use crate::ui::term::{StdoutSink, TeeSink, VirtualTerminal};

/// The active render pipeline. `New` is the production path; `Legacy` is an
/// explicit rollback. `Shadow` keeps legacy authoritative for stdout while
/// comparing it with the new pipeline in memory.
pub(super) enum ActiveRenderer {
    New(Box<NewRenderer>),
    Legacy(Box<Renderer<StdoutSink>>),
    Shadow(Box<ShadowRenderer>),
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
    pub(super) fn new(theme: Theme, width: u16, height: u16, legacy: bool, shadow: bool) -> Self {
        if shadow {
            let tee = TeeSink::new(StdoutSink::new(), VirtualTerminal::new(width, height));
            Self::Shadow(Box::new(ShadowRenderer {
                renderer: Renderer::with_sink(tee, theme.clone()),
                controller: ShadowController::new(theme, width, height),
            }))
        } else if legacy {
            Self::Legacy(Box::new(Renderer::with_sink(StdoutSink::new(), theme)))
        } else {
            Self::New(Box::new(NewRenderer {
                compiler: FrameCompiler::new(MadSkin::default(), theme),
                driver: NewDriver::new(CrosstermBackend::new()),
                previous: RenderFrame::default(),
            }))
        }
    }

    pub(super) fn set_theme(&mut self, theme: Theme) {
        match self {
            Self::New(renderer) => renderer.compiler.set_theme(theme),
            Self::Legacy(renderer) => renderer.set_theme(theme),
            Self::Shadow(shadow) => {
                shadow.renderer.set_theme(theme.clone());
                shadow.controller.set_theme(theme);
            }
        }
    }

    /// Clear-and-repaint resize: both pipelines forget previous geometry so the
    /// next draw is a full redraw.
    pub(super) fn on_resize(&mut self, width: u16, height: u16) {
        match self {
            Self::New(renderer) => renderer.previous = RenderFrame::default(),
            Self::Legacy(renderer) => renderer.reset_previous(),
            Self::Shadow(shadow) => {
                shadow.renderer.reset_previous();
                shadow
                    .renderer
                    .sink_mut()
                    .shadow_mut()
                    .resize(width, height);
                shadow.controller.on_resize(width, height);
            }
        }
    }

    /// Normalize/cement once, then emit through the selected pipeline.
    pub(super) fn render(&mut self, state: &mut UiState, width: u16, height: u16) -> Result<()> {
        let frame = match self {
            Self::New(renderer) => {
                let normalized = state.render_frame(
                    renderer.compiler.skin(),
                    renderer.compiler.theme(),
                    width,
                    height,
                );
                let frame = renderer
                    .compiler
                    .compile_layout(normalized, Size::new(width, height));
                renderer.driver.render(&frame, &renderer.previous)?;
                renderer.previous = frame;
                return Ok(());
            }
            Self::Legacy(renderer) => {
                state.render_frame(renderer.skin(), renderer.theme(), width, height)
            }
            Self::Shadow(shadow) => state.render_frame(
                shadow.renderer.skin(),
                shadow.renderer.theme(),
                width,
                height,
            ),
        };

        match self {
            Self::New(_) => unreachable!("new renderer returns after rendering"),
            Self::Legacy(renderer) => renderer.draw_frame(frame, height)?,
            Self::Shadow(shadow) => {
                shadow.renderer.draw_frame(frame, height)?;
                shadow.controller.observe(
                    state.screen(),
                    Size::new(width, height),
                    shadow.renderer.sink().shadow(),
                    state.registry(),
                );
            }
        }
        Ok(())
    }
}
