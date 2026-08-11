//! Transient confirmation shown after the first Ctrl-C press.

use crate::ui::components::{TranscriptHints, View, ViewContext, ViewEnv};
use pluto_tui::render::Region;
use pluto_tui::text::{styled, wrap_styled};

pub struct ExitConfirmationView;

impl<'state> View<ViewEnv<'state>, TranscriptHints> for ExitConfirmationView {
    fn render(&self, ctx: &mut ViewContext<'_, 'state>) {
        if !ctx.state.screen.exit_confirmation_visible() {
            return;
        }
        for row in wrap_styled(
            &[styled("Press Ctrl+C again to exit", ctx.theme.muted)],
            ctx.width,
        ) {
            ctx.push(Region::Status, row, None);
        }
    }
}
