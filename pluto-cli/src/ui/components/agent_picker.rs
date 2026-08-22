use crate::ui::command::CommandAvailability;
use crate::ui::components::picker::{
    PickerChrome, PickerLegend, PickerRow, availability_marker, availability_reason, render_picker,
    render_unified_footer, render_unified_header, render_unified_message, render_unified_remaining,
    render_unified_row,
};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::filter_list::PAGE;

#[derive(Debug)]
pub struct AgentPickerView;

impl RegionView for AgentPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        if ctx.env.screen.experiments().unified_pickers() {
            render_unified(ctx);
            return;
        }

        let Some(picker) = ctx.env.screen.agent_picker() else {
            return;
        };
        let active = &ctx.env.screen.agent;
        let (indices, remaining) = picker.visible_indices(PAGE);
        let rows = indices
            .into_iter()
            .map(|index| {
                let agent = &picker.agents()[index];
                let selected = picker.is_selected_agent(index);
                let marker = if selected { "›" } else { " " };
                let current = agent.name == *active;
                let current_marker = if current { " ← current" } else { "" };
                PickerRow::new(
                    format!(
                        "{marker} {:<20} {:<10}{}{current_marker}",
                        agent.name,
                        agent.source,
                        agent.description.as_deref().unwrap_or("")
                    ),
                    selected,
                )
                .current(current)
            })
            .collect();

        render_picker(
            ctx,
            PickerChrome {
                title: "Select an agent ",
                hint: "↑↓ navigate • Enter select • Esc cancel",
                empty: "  no matching agents",
            },
            picker.search(),
            rows,
            remaining,
        );
    }
}

fn render_unified(ctx: &mut ViewContext) {
    let Some(picker) = ctx.env.screen.agent_picker() else {
        return;
    };
    let active = &ctx.env.screen.agent;
    let availability = ctx.env.screen.agent_picker_availability();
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
                CommandAvailability::Deferred(reason) | CommandAvailability::Refused(reason) => {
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
