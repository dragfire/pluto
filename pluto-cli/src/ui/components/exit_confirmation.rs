//! Transient confirmation shown after the first Ctrl-C press.

use crate::ui::components::{RegionView, ViewContext};
use pluto_tui::render::Region;
use pluto_tui::text::{styled, wrap_styled};

#[derive(Debug)]
pub struct ExitConfirmationView;

impl RegionView for ExitConfirmationView {
    fn render(&self, ctx: &mut ViewContext) {
        if !ctx.env.screen.composer().exit_confirmation_visible() {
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
