//! The full child session view: one child's transcript in a volatile overlay.

use crate::ui::child_session::{ChildSessionBody, ChildSessionState};
use crate::ui::components::ViewContext;
use crate::ui::components::transcript::{
    LiveRenderLiveness, render_cemented_block, render_child_live_item, render_running,
};
use crate::ui::screen::subagents::{elapsed_label, status_label};
use crate::ui::transcript::LiveContent;
use pluto_tui::geometry::str_width;
use pluto_tui::markdown::Row;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain};

const OMITTED_MARKER: &str = "… older child output omitted …";

#[derive(Debug)]
pub(crate) struct ChildSessionView;

impl ChildSessionView {
    /// Render into at most `rows` rows and return the body's shape, which the
    /// caller hands back to the overlay state.
    pub(crate) fn render_limited(
        ctx: &mut ViewContext,
        state: &ChildSessionState,
        rows: usize,
    ) -> ChildSessionBody {
        let screen = ctx.env.screen;
        let Some(child) = screen.selected_subagent_child() else {
            return ChildSessionBody::default();
        };
        let width = ctx.width;
        let text_width = usize::from(width);
        let tick = screen.subagent_tick();
        let layout = screen.statusline_state().layout();
        let theme = ctx.theme;

        let mut body: Vec<Row> = Vec::new();
        if child.dropped_oldest() {
            body.push(vec![styled(
                &truncate_plain(OMITTED_MARKER, text_width),
                theme.muted,
            )]);
        }
        if let Some(error) = child.transcript_error() {
            body.push(vec![styled(
                &truncate_plain(
                    &format!("child transcript unavailable: {error}"),
                    text_width,
                ),
                theme.error,
            )]);
        }
        let mut item_starts = Vec::with_capacity(child.transcript().cemented().len());
        for item in child.transcript().cemented() {
            item_starts.push((item.id, body.len()));
            body.extend(render_cemented_block(
                item, width, tick, theme, layout, None,
            ));
        }
        if !matches!(child.transcript().live(), LiveContent::Empty) {
            body.extend(render_child_live_item(
                child.transcript().live(),
                width,
                tick,
                LiveRenderLiveness::new(child.phase_elapsed(), child.model_update_age()),
                theme,
                layout,
                child.transcript().children(),
            ));
        }
        body.extend(render_running(child.transcript(), width, tick, theme));
        for notice in child.lifecycle_notices() {
            body.push(vec![styled(
                &truncate_plain(notice, text_width),
                theme.muted,
            )]);
        }

        let header_rows = 3;
        let body_rows = rows.saturating_sub(header_rows);
        let shape = ChildSessionBody {
            max_top: body.len().saturating_sub(body_rows),
            item_starts,
        };
        let start = state.top(&shape);
        let end = start.saturating_add(body_rows).min(body.len());
        let below = body.len() - end;
        let back = if state.returns_to_subagent_picker() {
            "Esc back"
        } else {
            "Esc close"
        };
        let hints = if below == 0 {
            let compact = if state.returns_to_subagent_picker() {
                "Esc back · Alt+j/k switch"
            } else {
                "Esc · Alt+j/k switch"
            };
            [
                format!("{back} · Alt+j/k switch · ↑↓ PgUp PgDn scroll"),
                compact.to_string(),
                back.to_string(),
            ]
        } else {
            let compact = if state.returns_to_subagent_picker() {
                format!("Esc back · End · {below} below")
            } else {
                format!("Esc · End · {below} below")
            };
            [
                format!("{back} · End follow newest · {below} newer rows below"),
                compact,
                back.to_string(),
            ]
        };
        let hint = hints
            .into_iter()
            .find(|hint| str_width(hint) <= width)
            .unwrap_or_else(|| "Esc".to_string());
        let title = format!(
            "#{} {} · {} · {} · {}",
            ctx.env.screen.subagent_conversation_ordinal(child),
            clean(&child.snapshot.agent),
            clean(&child.snapshot.title),
            status_label(&child.snapshot.status),
            elapsed_label(child.elapsed()),
        );
        for (text, color) in [
            ("─".repeat(text_width.max(1)), theme.muted),
            (title, theme.status),
            (hint, theme.muted),
        ]
        .into_iter()
        .take(rows)
        {
            ctx.push(
                Region::Palette,
                vec![styled(&truncate_plain(&text, text_width), color)],
                None,
            );
        }

        for row in body.drain(start..end) {
            ctx.push(Region::Palette, row, None);
        }
        shape
    }
}

fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(72)
        .collect()
}
