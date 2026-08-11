use crate::ui::components::{TranscriptHints, View, ViewContext, ViewEnv};
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

pub struct AgentPickerView;

impl<'state> View<ViewEnv<'state>, TranscriptHints> for AgentPickerView {
    fn render(&self, ctx: &mut ViewContext<'_, 'state>) {
        let Some(picker) = ctx.state.screen.agent_picker() else {
            return;
        };
        let width = ctx.width as usize;
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
        let search_hint = if picker.search().is_empty() {
            styled("(type to search)", ctx.theme.muted)
        } else {
            styled(&format!("/{}", picker.search()), ctx.theme.status)
        };
        ctx.push(
            Region::Palette,
            vec![styled("Select an agent ", ctx.theme.status), search_hint],
            None,
        );
        ctx.push_plain(
            Region::Palette,
            truncate_plain("↑↓ navigate • Enter select • Esc cancel", width),
            None,
        );
        ctx.push_plain(Region::Palette, "", None);

        let (indices, remaining) = picker.visible_indices(8);
        if indices.is_empty() {
            ctx.push_plain(Region::Palette, "  no matching agents", None);
        } else {
            for index in indices {
                let agent = &picker.agents()[index];
                let selected = picker.is_selected_agent(index);
                let current = agent.name == ctx.state.screen.agent;
                let marker = if selected { "›" } else { " " };
                let current_marker = if current { " ← current" } else { "" };
                let row = format!(
                    "{marker} {:<20} {:<10}{}{current_marker}",
                    agent.name,
                    agent.source,
                    agent.description.as_deref().unwrap_or("")
                );
                let mut line = RenderLine {
                    region: Region::Palette,
                    spans: vec![styled(
                        &truncate_plain(&row, width),
                        if selected {
                            ctx.theme.status
                        } else {
                            ctx.theme.user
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
                };
                if current && !selected {
                    line.spans = vec![styled(&truncate_plain(&row, width), ctx.theme.tool_result)];
                }
                ctx.push_line(line);
            }
            if remaining > 0 {
                ctx.push_plain(Region::Palette, format!("▼ {remaining} more"), None);
            }
        }

        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}
