use pluto_engine::config::ReasoningEffort;

use crate::ui::components::picker::{
    PickerLegend, render_unified_footer, render_unified_header, render_unified_message,
    render_unified_remaining, render_unified_row,
};
use crate::ui::components::{RegionView, ViewContext};
use unicode_width::UnicodeWidthStr;
use pluto_tui::render::{Attributes, Region, Span};
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct ModelPickerView;

impl RegionView for ModelPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx.env.screen.model_picker() else {
            return;
        };
        let width = ctx.width as usize;
        let legend = if picker.persists_on_enter() {
            PickerLegend::new("Enter save").before_navigation("Tab/Shift+Tab provider")
        } else {
            PickerLegend::new("Enter session")
                .before_navigation("Tab/Shift+Tab provider")
                .after_enter("Alt+S save")
        };
        render_unified_header(ctx, "Select a model ", picker.search(), legend);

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
        let tabs_text = tabs.iter().map(Span::text).collect::<String>();
        if UnicodeWidthStr::width(tabs_text.as_str()) <= width {
            ctx.push(Region::Palette, tabs, None);
        } else {
            ctx.push_plain(Region::Palette, truncate_plain(&tabs_text, width), None);
        }

        let (indices, remaining) = picker.visible_indices(8);
        if indices.is_empty() {
            render_unified_message(
                ctx,
                if picker.models().is_empty() {
                    "  no models yet — run /provider add to configure one"
                } else {
                    "  no matching models"
                },
            );
        } else {
            for index in indices {
                let model = &picker.models()[index];
                let selected = picker.is_selected_model(index);
                let current = model.id == ctx.env.screen.model;
                let current_marker = if current { " ← current" } else { "" };
                render_unified_row(
                    ctx,
                    format!(
                        "{:<32} {:<12}{current_marker}",
                        model.display_name, model.provider
                    ),
                    selected,
                    current,
                );
            }
            render_unified_remaining(ctx, remaining);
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
        let effort_text = effort.iter().map(Span::text).collect::<String>();
        if UnicodeWidthStr::width(effort_text.as_str()) <= width {
            ctx.push(Region::Palette, effort, None);
        } else {
            ctx.push_plain(Region::Palette, truncate_plain(&effort_text, width), None);
        }
        render_unified_footer(ctx);
    }
}
