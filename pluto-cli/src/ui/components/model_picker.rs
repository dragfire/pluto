use pluto_engine::config::ReasoningEffort;

use crate::ui::components::{RegionView, ViewContext};
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct ModelPickerView;

impl RegionView for ModelPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx.env.screen.model_picker() else {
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
        // The hint states what Enter actually does in this session. A footer
        // reading "Enter session" while Enter saves is worse than no footer:
        // it is the one place the user looks to find out.
        ctx.push_plain(
            Region::Palette,
            truncate_plain(
                if picker.persists_on_enter() {
                    "Tab/Shift+Tab provider • ↑↓ navigate • Enter save • Esc cancel"
                } else {
                    "Tab/Shift+Tab provider • ↑↓ navigate • Enter session • Alt+S save • Esc cancel"
                },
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
                        foreground: Some(ctx.theme.foreground),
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
            // An empty catalog and an over-narrow search read identically as
            // "no matching models", but only one of them has a remedy.
            ctx.push_plain(
                Region::Palette,
                if picker.models().is_empty() {
                    "  no models yet — run /provider add to configure one"
                } else {
                    "  no matching models"
                },
                None,
            );
        } else {
            for index in indices {
                let model = &picker.models()[index];
                let selected = picker.is_selected_model(index);
                let current = model.id == ctx.env.screen.model;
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
                styled(&format!(" {label} "), ctx.theme.foreground)
            });
        }
        ctx.push(Region::Palette, effort, None);
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}
