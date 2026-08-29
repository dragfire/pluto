use crate::ui::components::ViewContext;
use crate::ui::task_list::MAX_TASK_ROWS;
use pluto_engine::tools::{PlanItem, PlanStatus};
use pluto_tui::markdown::Row;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain};

#[derive(Debug)]
pub struct TaskListView;

impl TaskListView {
    pub(crate) fn render_limited(
        ctx: &mut ViewContext,
        max_rows: usize,
        separate_from_state: bool,
    ) -> bool {
        let Some(state) = ctx.env.screen.task_list().filter(|state| state.is_live()) else {
            return false;
        };
        if max_rows == 0 {
            return false;
        }
        let chrome_rows = usize::from(separate_from_state) + 1;
        if max_rows > chrome_rows {
            if separate_from_state {
                ctx.push_plain(Region::StateBand, String::new(), None);
            }
            ctx.push(
                Region::StateBand,
                vec![
                    styled("─ ", ctx.theme.muted),
                    styled("Plan", ctx.theme.foreground),
                    styled(" ─", ctx.theme.muted),
                ],
                None,
            );
        }
        let max_rows = max_rows.saturating_sub(if max_rows > chrome_rows {
            chrome_rows
        } else {
            0
        });
        let report = state.report();
        if max_rows < 3 {
            let current = report
                .items
                .iter()
                .find(|item| item.status == PlanStatus::InProgress)
                .or_else(|| {
                    report
                        .items
                        .iter()
                        .find(|item| item.status == PlanStatus::Pending)
                })
                .or_else(|| report.items.first());
            if let Some(item) = current {
                let text = format!(
                    "{} {} · {} of {} done",
                    mark(item.status),
                    item.content,
                    report.done,
                    report.total
                );
                ctx.push_plain(
                    Region::StateBand,
                    truncate_plain(&text, ctx.width as usize),
                    None,
                );
                return true;
            }
            return false;
        }
        let truncated = report.items.len() > MAX_TASK_ROWS.min(max_rows);
        let item_budget = if truncated {
            MAX_TASK_ROWS.min(max_rows.saturating_sub(1))
        } else {
            report.items.len().min(max_rows)
        };
        let indices = state.visible_indices(item_budget);
        for index in &indices {
            let item = &report.items[*index];
            ctx.push(Region::StateBand, item_row(ctx, item), None);
        }
        if truncated {
            let hidden = report.items.len().saturating_sub(indices.len());
            ctx.push(
                Region::StateBand,
                vec![styled(&format!("+{hidden} more"), ctx.theme.muted)],
                None,
            );
        }
        !indices.is_empty()
    }
}

fn mark(status: PlanStatus) -> char {
    match status {
        PlanStatus::Pending => '○',
        PlanStatus::InProgress => '◐',
        PlanStatus::Done => '●',
    }
}

fn item_row(ctx: &ViewContext, item: &PlanItem) -> Row {
    let marker_color = match item.status {
        PlanStatus::Pending => ctx.theme.muted,
        PlanStatus::InProgress => ctx.theme.reasoning,
        PlanStatus::Done => ctx.theme.tool_result,
    };
    let text_color = match item.status {
        PlanStatus::Done => ctx.theme.muted,
        PlanStatus::Pending | PlanStatus::InProgress => ctx.theme.foreground,
    };
    let content = truncate_plain(&item.content, (ctx.width as usize).saturating_sub(2));
    vec![
        styled(&format!("{} ", mark(item.status)), marker_color),
        styled(&content, text_color),
    ]
}
