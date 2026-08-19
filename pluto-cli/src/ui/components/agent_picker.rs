use crate::ui::components::picker::{PickerChrome, PickerRow, render_picker};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::filter_list::PAGE;

#[derive(Debug)]
pub struct AgentPickerView;

impl RegionView for AgentPickerView {
    fn render(&self, ctx: &mut ViewContext) {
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
