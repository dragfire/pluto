//! `/resume` overlay. Lists past sessions with a search-as-you-type filter,
//! mirroring the agent and model pickers so the three overlays read as one
//! interaction family.

use crate::ui::components::{RegionView, ViewContext};
use pluto_tui::render::{Attributes, Region, RenderLine};
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct SessionPickerView;

impl RegionView for SessionPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx.env.screen.session_picker() else {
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
            vec![
                styled("Resume a past session ", ctx.theme.status),
                search_hint,
            ],
            None,
        );
        ctx.push_plain(
            Region::Palette,
            truncate_plain("↑↓ navigate • Enter resume • Esc cancel", width),
            None,
        );
        ctx.push_plain(Region::Palette, "", None);

        let (indices, remaining) = picker.visible_indices(8);
        if indices.is_empty() {
            ctx.push_plain(Region::Palette, "  no past sessions", None);
        } else {
            for index in indices {
                let session = &picker.sessions()[index];
                let selected = picker.is_selected_session(index);
                let current = picker.current_id() == Some(session.id.as_str());
                let marker = if selected { "›" } else { " " };
                let preview = single_line(&session.opening_prompt);
                let meta = if session.messages > 0 {
                    format!(" · {} msgs", session.messages)
                } else {
                    String::new()
                };
                // Named, not merely flagged: "another workspace" is not
                // actionable, and with several checkouts of one project open
                // the path tail is the only thing that tells them apart.
                let origin = match &session.elsewhere {
                    Some(workspace) => format!(" · {workspace}"),
                    None => String::new(),
                };
                let current_marker = if current { "  ← current" } else { "" };
                let row = format!("{marker} {preview}{meta}{origin}{current_marker}");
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

        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);
    }
}

/// Collapse a stored opening request into one display row; the composer turns
/// a plain Enter slash-prompt into a single line, but a logged opening prompt
/// may still carry newlines if the user typed them, and a multi-row header on
/// a one-row list item drops everything each picker row aligns on.
fn single_line(prompt: &str) -> String {
    prompt.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::single_line;

    #[test]
    fn an_opening_prompt_collapses_to_one_display_row() {
        assert_eq!(single_line("fix the build"), "fix the build");
        assert_eq!(
            single_line("first line\nsecond  line\n\nlast"),
            "first line second line last"
        );
        assert_eq!(single_line(""), "");
    }
}
