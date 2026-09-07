//! `/resume` overlay. Lists past sessions with a search-as-you-type filter,
//! mirroring the agent and model pickers so the three overlays read as one
//! interaction family.

use crate::ui::components::picker::{
    PickerLegend, render_unified_footer, render_unified_header, render_unified_message,
    render_unified_remaining, render_unified_row,
};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::filter_list::PAGE;
use crate::ui::overlay::OverlayState;

#[derive(Debug)]
pub struct SessionPickerView;

impl RegionView for SessionPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(picker) = ctx
            .env
            .screen
            .modals()
            .overlay()
            .and_then(OverlayState::session_picker_ref)
        else {
            return;
        };
        render_unified_header(
            ctx,
            "Resume a past session ",
            picker.search(),
            PickerLegend::new("Enter resume"),
        );

        let (indices, remaining) = picker.visible_indices(PAGE);
        if indices.is_empty() {
            render_unified_message(ctx, "  no past sessions");
        } else {
            for index in indices {
                let session = &picker.sessions()[index];
                let selected = picker.is_selected_session(index);
                let current = picker.current_id() == Some(session.id.as_str());
                let preview = single_line(&session.opening_prompt);
                let meta = if session.messages > 0 {
                    format!(" · {} msgs", session.messages)
                } else {
                    String::new()
                };
                let origin = match &session.elsewhere {
                    Some(workspace) => format!(" · {workspace}"),
                    None => String::new(),
                };
                let current_marker = if current { "  ← current" } else { "" };
                render_unified_row(
                    ctx,
                    format!("{preview}{meta}{origin}{current_marker}"),
                    selected,
                    current,
                );
            }
            render_unified_remaining(ctx, remaining);
        }

        render_unified_footer(ctx);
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
