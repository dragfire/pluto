use crate::ui::components::ViewContext;
use crate::ui::task_list::MAX_TASK_ROWS;
use pluto_engine::tools::{PlanItem, PlanStatus};
use pluto_tui::markdown::Row;
use pluto_tui::render::{Attributes, Region, Span, Style};
use pluto_tui::text::{styled, truncate_plain};

const ACTIVE_MARKER_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
const ACTIVE_MARKER_HOLD_TICKS: usize = 3;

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
        let chrome_rows = usize::from(separate_from_state) + 2;
        if max_rows > chrome_rows {
            if separate_from_state {
                ctx.push_plain(Region::StateBand, String::new(), None);
            }
            ctx.push(Region::StateBand, header_row(ctx, state.report()), None);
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
                    mark(item.status, ctx.env.screen.turn().tick()),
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
        ctx.push(
            Region::StateBand,
            vec![styled(&"─".repeat(ctx.width as usize), ctx.theme.muted)],
            None,
        );
        !indices.is_empty()
    }
}

fn header_row(ctx: &ViewContext, report: &pluto_engine::tools::PlanReport) -> Row {
    let width = ctx.width as usize;
    let label = truncate_plain(&format!(" PLAN · {}/{} ", report.done, report.total), width);
    let remaining = width.saturating_sub(label.chars().count());
    let left = remaining / 2;
    let right = remaining - left;
    vec![
        styled(&"─".repeat(left), ctx.theme.muted),
        styled(&label, ctx.theme.foreground),
        styled(&"─".repeat(right), ctx.theme.muted),
    ]
}

fn mark(status: PlanStatus, tick: usize) -> &'static str {
    match status {
        PlanStatus::Pending => "○",
        PlanStatus::InProgress => {
            ACTIVE_MARKER_FRAMES[(tick / ACTIVE_MARKER_HOLD_TICKS) % ACTIVE_MARKER_FRAMES.len()]
        }
        PlanStatus::Done => "●",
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
    let content = Span::styled(
        content,
        Style {
            foreground: Some(text_color),
            attributes: Attributes {
                strikethrough: item.status == PlanStatus::Done,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    vec![
        styled(
            &format!("{} ", mark(item.status, ctx.env.screen.turn().tick())),
            marker_color,
        ),
        content,
    ]
}
