//! Rendering for the completed built-in plan handoff modal.

use crate::ui::components::{RegionView, ViewContext};
use crate::ui::overlay::OverlayState;
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct PlanHandoffView;

impl RegionView for PlanHandoffView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(plan) = ctx
            .env
            .screen
            .modals()
            .overlay()
            .and_then(OverlayState::plan_handoff_ref)
        else {
            return;
        };
        let width = ctx.width as usize;
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
        ctx.push_plain(
            Region::Palette,
            truncate_plain("Implementation plan is ready. What next?", width),
            None,
        );
        ctx.push(
            Region::Palette,
            vec![styled(
                "↑↓ choose • 1-3 select • Enter confirm • Esc edit plan",
                ctx.theme.muted,
            )],
            None,
        );
        for (index, label) in [
            "Implement in this session",
            "Implement in a new session",
            "Modify the plan",
        ]
        .into_iter()
        .enumerate()
        {
            let selected = index == plan.selected();
            let row = format!("{} {label}", index + 1);
            ctx.push_line(RenderLine {
                region: Region::Palette,
                spans: vec![styled(
                    &truncate_plain(&row, width),
                    if selected {
                        ctx.theme.status
                    } else {
                        ctx.theme.foreground
                    },
                )],
                cement_id: None,
                attributes: if selected {
                    Attributes {
                        reverse: true,
                        ..Default::default()
                    }
                } else {
                    Attributes::default()
                },
            });
        }
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}
