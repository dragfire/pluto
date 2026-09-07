use crate::ui::command::CommandAvailability;
use crate::ui::command::availability::{self, AvailabilityFacts};
use crate::ui::components::picker::{
    PickerLegend, availability_marker, availability_reason, render_unified_footer,
    render_unified_header, render_unified_message, render_unified_remaining, render_unified_row,
};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::filter_list::PAGE;
use crate::ui::overlay::OverlayState;

#[derive(Debug)]
pub struct AgentPickerView;

impl RegionView for AgentPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx
            .env
            .screen
            .modals()
            .overlay()
            .and_then(OverlayState::agent_picker_ref)
        else {
            return;
        };
        let active = &ctx.env.screen.selection().agent();
        let availability = availability::classify(
            crate::ui::command::AGENT_SELECT_COMMAND,
            AvailabilityFacts::new(
                ctx.env.screen.turn().is_busy(),
                ctx.env.screen.turn().is_cancelling(),
            ),
        );
        render_unified_header(
            ctx,
            "Select an agent ",
            picker.search(),
            PickerLegend::new("Enter select"),
        );

        let (indices, remaining) = picker.visible_indices(PAGE);
        if indices.is_empty() {
            render_unified_message(ctx, "  no matching agents");
        } else {
            for index in indices {
                let agent = &picker.agents()[index];
                let selected = picker.is_selected_agent(index);
                let current = agent.name == *active;
                let summary = match availability {
                    CommandAvailability::Available => format!(
                        "{:<10}{}",
                        agent.source,
                        agent.description.as_deref().unwrap_or("")
                    ),
                    CommandAvailability::Deferred(reason)
                    | CommandAvailability::Refused(reason) => {
                        availability_reason(reason).to_string()
                    }
                };
                let marker = availability_marker(availability).map_or_else(String::new, |marker| {
                    if summary.is_empty() {
                        marker.to_string()
                    } else {
                        format!("  {marker}")
                    }
                });
                let current_marker = if current { " ← current" } else { "" };
                render_unified_row(
                    ctx,
                    format!("{:<20} {summary}{marker}{current_marker}", agent.name),
                    selected,
                    current,
                );
            }
            render_unified_remaining(ctx, remaining);
        }

        render_unified_footer(ctx);
    }
}
