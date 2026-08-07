//! Status region: the token/context summary line below the input box.
//! Stateless view; no behavior.

use crate::ui::components::text::themed_wrapped;
use crate::ui::components::{View, ViewContext};
use crate::ui::view::Region;

/// Renders the status line: `[mode] layout  ctx used/limit  in N  out N`.
pub struct StatusView;

impl View for StatusView {
    fn render(&self, ctx: &mut ViewContext) {
        let text = format!(
            "[{}] {}  ctx {}/{}  in {}  out {}",
            ctx.screen.mode.label(),
            ctx.screen.layout.label(),
            ctx.screen.context_tokens,
            ctx.screen.context_limit,
            ctx.screen.input_tokens,
            ctx.screen.output_tokens,
        );
        for span in themed_wrapped(&text, ctx.width, ctx.theme.status) {
            ctx.push(Region::Status, vec![span], None);
        }
    }
}
