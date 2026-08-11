use pluto_engine::config::ReasoningEffort;

use crate::ui::components::{TranscriptHints, View, ViewContext, ViewEnv};
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{styled, truncate_plain};

pub struct ModelPickerView;

impl<'state> View<ViewEnv<'state>, TranscriptHints> for ModelPickerView {
    fn render(&self, ctx: &mut ViewContext<'_, 'state>) {
        let Some(picker) = ctx.state.screen.model_picker() else {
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
            vec![styled("Select a model ", ctx.theme.status), search_hint],
            None,
        );
        ctx.push_plain(
            Region::Palette,
            truncate_plain(
                "Tab/Shift+Tab provider • ↑↓ navigate • Enter select • Alt+S session-only • Esc cancel",
                width,
            ),
            None,
        );
        ctx.push_plain(Region::Palette, "", None);

        let mut tabs = Vec::new();
        for (index, provider) in picker.providers().iter().enumerate() {
            if index > 0 {
                tabs.push(styled("  ", ctx.theme.muted));
            }
            let label = format!(" {provider} ");
            tabs.push(if index == picker.provider_index() {
                Span::styled(
                    label,
                    pluto_tui::render::Style {
                        foreground: Some(ctx.theme.user),
                        attributes: Attributes {
                            reverse: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            } else {
                styled(&label, ctx.theme.muted)
            });
        }
        ctx.push(Region::Palette, tabs, None);

        let (indices, remaining) = picker.visible_indices(8);
        if indices.is_empty() {
            ctx.push_plain(Region::Palette, "  no matching models", None);
        } else {
            for index in indices {
                let model = &picker.models()[index];
                let selected = picker.is_selected_model(index);
                let current = model.id == ctx.state.screen.model;
                let marker = if selected { "›" } else { " " };
                let current_marker = if current { " ← current" } else { "" };
                let row = format!(
                    "{marker} {:<32} {:<12}{current_marker}",
                    model.display_name, model.provider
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

        ctx.push_plain(Region::Palette, "", None);
        let options = picker.effort_options();
        let mut effort = vec![styled("Thinking  ", ctx.theme.muted)];
        if options.len() > 1 {
            effort.push(styled("(←→ to switch)  ", ctx.theme.muted));
        }
        for option in options {
            let label = option.map_or("Off", ReasoningEffort::as_str);
            effort.push(if picker.is_selected_effort(option) {
                Span::styled(
                    format!("[ {label} ] "),
                    pluto_tui::render::Style {
                        foreground: Some(ctx.theme.status),
                        attributes: Attributes {
                            bold: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            } else {
                styled(&format!(" {label} "), ctx.theme.user)
            });
        }
        ctx.push(Region::Palette, effort, None);
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}
