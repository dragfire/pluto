//! Compact list and action editor for child conversations.

use crate::ui::components::picker::{render_unified_message, render_unified_row};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::contract::SubagentActionKind;
use crate::ui::overlay::OverlayState;
use crate::ui::screen::subagents::status_label;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub(crate) struct SubagentPickerView;

impl SubagentPickerView {
    pub(crate) fn render_limited(&self, ctx: &mut ViewContext, rows: usize) {
        if rows == 0 {
            return;
        }
        let first_line = ctx.lines.len();
        self.render_content(ctx, rows);
        ctx.lines.truncate(first_line.saturating_add(rows));
    }

    fn render_content(&self, ctx: &mut ViewContext, rows: usize) {
        let Some(picker) = ctx
            .env
            .screen
            .modals()
            .overlay()
            .and_then(OverlayState::subagent_picker_ref)
        else {
            return;
        };
        let width = ctx.width as usize;
        if rows == 1 {
            ctx.push_plain(Region::Palette, truncate_plain("Subagents", width), None);
            return;
        }
        ctx.push_plain(Region::Palette, "─".repeat(width.max(1)), None);

        if let Some(pending) = picker.pending() {
            let label = match pending.kind {
                SubagentActionKind::Message => "Sending message",
                SubagentActionKind::Cancel => "Stopping child",
                SubagentActionKind::FollowUp => "Starting follow-up",
            };
            ctx.push_plain(
                Region::Palette,
                truncate_plain(&format!("{label} for #{}…", pending.ordinal), width),
                None,
            );
            if rows > 2 {
                ctx.push_plain(Region::Palette, truncate_plain("Esc close", width), None);
            }
            return;
        }

        if let Some(draft) = picker.editing() {
            let label = match draft.kind {
                SubagentActionKind::Message => "Message",
                SubagentActionKind::FollowUp => "Follow up",
                SubagentActionKind::Cancel => "Interrupt",
            };
            ctx.push_plain(
                Region::Palette,
                truncate_plain(&format!("{label} #{}", draft.ordinal), width),
                None,
            );
            if rows > 2 {
                let preview = single_line(&draft.text);
                ctx.push(
                    Region::Palette,
                    vec![styled(
                        &truncate_plain(&format!("❯ {preview}"), width),
                        ctx.theme.prompt,
                    )],
                    None,
                );
            }
            if rows > 3 {
                let hint = picker.notice().unwrap_or("Enter send · Esc back");
                ctx.push_plain(Region::Palette, truncate_plain(hint, width), None);
            }
            return;
        }

        let conversations = ctx.env.screen.subagent_conversations();
        let heading = match picker.notice() {
            Some(notice) => format!("Subagents · {} · {notice}", conversations.len()),
            None => format!("Subagents · {}", conversations.len()),
        };
        ctx.push_plain(Region::Palette, truncate_plain(&heading, width), None);
        let selected = picker
            .selected_session_id()
            .or_else(|| conversations.first().map(|row| row.session_id.as_str()));
        let selected_row = selected.and_then(|session_id| {
            conversations
                .iter()
                .find(|row| row.session_id == session_id)
        });
        if rows > 2 {
            let legend = match selected_row {
                Some(row) if row.is_live() && width >= 75 => {
                    "↑↓ select · Enter open · m message · c interrupt · Esc close"
                }
                Some(row) if row.is_live() && width >= 48 => {
                    "↑↓ select · Enter open · m message · c stop"
                }
                Some(row) if row.is_live() => "↑↓ select · Enter open · m/c actions",
                Some(_) if !ctx.env.screen.turn().is_busy() && width >= 75 => {
                    "↑↓ select · Enter open · f follow up · Esc close"
                }
                Some(_) if !ctx.env.screen.turn().is_busy() => {
                    "↑↓ select · Enter open · f follow up"
                }
                Some(_) if width >= 48 => "↑↓ select · Enter open · follow up after turn",
                Some(_) => "↑↓ select · Enter open · f after turn",
                None => "↑↓ select · Enter open · Esc close",
            };
            ctx.push_plain(Region::Palette, truncate_plain(legend, width), None);
        }
        let visible_rows = rows.saturating_sub(3);
        if conversations.is_empty() {
            if visible_rows > 0 {
                render_unified_message(ctx, "No subagent conversations yet.");
            }
            return;
        }
        if visible_rows == 0 {
            return;
        }
        let selected_index = selected.and_then(|session_id| {
            conversations
                .iter()
                .position(|row| row.session_id == session_id)
        });
        let start = selected_index
            .filter(|index| *index >= visible_rows)
            .map_or(0, |index| index + 1 - visible_rows);
        for row in conversations.iter().skip(start).take(visible_rows) {
            let current = selected == Some(row.session_id.as_str());
            render_unified_row(
                ctx,
                format!(
                    "#{} {} · {}",
                    row.ordinal,
                    status_label(&row.status),
                    single_line(&row.title),
                ),
                current,
                false,
            );
        }
    }
}

impl RegionView for SubagentPickerView {
    fn render(&self, ctx: &mut ViewContext) {
        self.render_limited(ctx, usize::MAX);
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
