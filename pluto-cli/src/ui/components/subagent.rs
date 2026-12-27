//! Bounded read-only expansion of one child transcript attachment.

use crate::ui::components::transcript::{
    LiveRenderLiveness, render_cemented_block, render_child_live_item,
};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::screen::subagents::status_label;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain, wrap_styled};

const MAX_PANEL_ROWS: usize = 10;
const MAX_HISTORY_ROWS: usize = 5;

#[derive(Debug)]
pub(crate) struct SubagentInspectionView;

impl RegionView for SubagentInspectionView {
    fn render(&self, ctx: &mut ViewContext) {
        self.render_limited(ctx, MAX_PANEL_ROWS);
    }
}

impl SubagentInspectionView {
    pub(crate) fn render_limited(&self, ctx: &mut ViewContext, max_rows: usize) {
        let max_rows = max_rows.min(MAX_PANEL_ROWS);
        if max_rows == 0 {
            return;
        }
        let screen = ctx.env.screen;
        let Some(child) = screen.expanded_subagent_child() else {
            return;
        };
        let start = ctx.lines.len();
        let needs_boundary =
            matches!(ctx.lines.last(), Some(line) if line.region != Region::Cement);
        if needs_boundary && max_rows < 2 {
            return;
        }
        if needs_boundary {
            ctx.push_plain(Region::Live, "", None);
        }
        push_panel_text(
            ctx,
            start,
            &format!(
                "↳ Child #{} {} [{}] · {} · {} · {} tokens · {}",
                child.snapshot.ordinal,
                safe_text(&child.snapshot.agent, 48),
                child.snapshot.id,
                safe_text(&child.snapshot.title, 72),
                child.tool_count_label(),
                child.token_spend().total(),
                status_label(&child.snapshot.status),
            ),
            ctx.theme.status,
            max_rows,
        );
        push_panel_text(
            ctx,
            start,
            &format!(
                "model {} · {} elapsed",
                safe_text(&child.model, 48),
                super::super::screen::subagents::elapsed_label(child.elapsed()),
            ),
            ctx.theme.muted,
            max_rows,
        );
        if let Some(plan) = child.plan() {
            push_panel_text(
                ctx,
                start,
                &format!("plan: {} of {} steps complete", plan.done, plan.total),
                ctx.theme.muted,
                max_rows,
            );
        }
        if let Some(outcome) = child.outcome() {
            push_panel_text(
                ctx,
                start,
                &format!(
                    "result: {:?} · {} tracked paths ({} shared) · {}",
                    outcome.status,
                    outcome.changed_files.tracked.len(),
                    outcome.changed_files.shared.len(),
                    safe_text(&outcome.summary, 140),
                ),
                ctx.theme.foreground,
                max_rows,
            );
        }
        if child.dropped_oldest() {
            push_panel_text(
                ctx,
                start,
                "… older child output omitted …",
                ctx.theme.muted,
                max_rows,
            );
        }
        if let Some(error) = child.transcript_error() {
            push_panel_text(
                ctx,
                start,
                &format!("child transcript unavailable: {}", safe_text(error, 100)),
                ctx.theme.error,
                max_rows,
            );
        }
        for notice in child.lifecycle_notices() {
            push_panel_text(ctx, start, notice, ctx.theme.muted, max_rows);
        }

        let available = max_rows.saturating_sub(ctx.lines.len() - start);
        if available == 0 {
            return;
        }
        let tick = screen.subagent_tick();
        let live_rows = if matches!(
            child.transcript().live(),
            crate::ui::transcript::LiveContent::Empty
        ) {
            Vec::new()
        } else {
            render_child_live_item(
                child.transcript().live(),
                ctx.width,
                tick,
                LiveRenderLiveness::new(child.phase_elapsed(), child.model_update_age()),
                ctx.theme,
                screen.statusline_state().layout(),
                // The child's own accumulator, not the root's: a grandchild
                // belongs to this child, and the root's ordinals do not name
                // it.
                child.transcript().children(),
            )
        };
        let history = child.transcript().cemented();
        let reserve_history = usize::from(!history.is_empty() && !live_rows.is_empty());
        let live_budget = live_rows
            .len()
            .min(2)
            .min(available.saturating_sub(reserve_history));
        let history_budget = available.saturating_sub(live_budget).min(MAX_HISTORY_ROWS);
        let mut recent_rows = Vec::new();
        if history_budget > 0 {
            for item in history.iter().rev() {
                let rows = render_cemented_block(
                    item,
                    ctx.width,
                    tick,
                    ctx.theme,
                    screen.statusline_state().layout(),
                    None,
                );
                for row in rows.into_iter().rev() {
                    recent_rows.push(row);
                    if recent_rows.len() >= history_budget {
                        break;
                    }
                }
                if recent_rows.len() >= history_budget {
                    break;
                }
            }
        }
        recent_rows.reverse();
        for row in recent_rows.into_iter().take(history_budget) {
            ctx.push(Region::Live, row, None);
        }
        for row in live_rows.into_iter().take(live_budget) {
            ctx.push(Region::Live, row, None);
        }
    }
}

fn push_panel_text(
    ctx: &mut ViewContext,
    start: usize,
    text: &str,
    color: crossterm::style::Color,
    max_rows: usize,
) {
    if ctx.lines.len().saturating_sub(start) >= max_rows {
        return;
    }
    let bounded = truncate_plain(text, ctx.width as usize);
    for row in wrap_styled(&[styled(&bounded, color)], ctx.width.max(1)) {
        if ctx.lines.len().saturating_sub(start) >= max_rows {
            break;
        }
        ctx.push(Region::Live, row, None);
    }
}

fn safe_text(value: &str, limit: usize) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::command::test_registry;
    use crate::ui::components::{ViewContext, ViewEnv};
    use crate::ui::screen::Screen;
    use pluto_engine::history::{
        HistoryEntry, IdentifiedHistoryEntry, Message, MessageId, NoticeState, SubagentRecord,
        SubagentRecordStatus, SubagentTerminalStatus, ToolCallOccurrence,
    };
    use pluto_engine::history::{Role, SubagentMode};
    use pluto_engine::identity::SubagentId;
    use pluto_engine::providers::ToolCallId;
    use pluto_tui::render::Region;
    use pluto_tui::theme::Theme;

    #[test]
    fn renders_every_recent_restored_row_when_the_history_budget_is_exact() {
        let id = SubagentId::try_from(format!("sa_{:032x}", 1)).unwrap();
        let mut screen = Screen::new();
        screen.start_session("root");
        screen.restore_subagents([SubagentRecord {
            id: id.clone(),
            parent_session_id: "root".to_string(),
            child_session_id: "child".to_string(),
            continuation_of: None,
            history_start_message_id: 0.into(),
            ordinal: 1,
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: MessageId::from(10),
                call_id: ToolCallId::from("delegate-call"),
            },
            operation_id: None,
            agent: "review".to_string(),
            model: "test/model".to_string(),
            mode: SubagentMode::Spawn,
            notice: NoticeState::Pending {
                kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
            },
            prompt: "inspect".to_string(),
            title: "Review changes".to_string(),
            status: SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed),
            outcome: None,
            input_tokens: None,
            output_tokens: None,
            started_at: std::time::SystemTime::UNIX_EPOCH,
            ended_at: Some(std::time::SystemTime::UNIX_EPOCH),
            retired_at: Some(std::time::SystemTime::UNIX_EPOCH),
        }]);
        assert_eq!(screen.cycle_subagent_selection(true), Some(id.clone()));
        assert_eq!(
            screen.select_subagent_for_inspection(),
            Some((id.clone(), true))
        );
        let Some(crate::ui::contract::UiEffect::LoadSubagentTranscript { request, .. }) =
            screen.request_subagent_transcript(&id)
        else {
            panic!("the inspected child has no transcript request");
        };
        screen.install_subagent_transcript(
            &id,
            request,
            Ok((1i64..=5)
                .map(|row| IdentifiedHistoryEntry {
                    id: MessageId::from(100 + row),
                    entry: HistoryEntry::Message(Message {
                        role: Role::Assistant,
                        content: format!("restored child row {row}"),
                        tool_call_id: None,
                        tool_calls: Vec::new(),
                        reasoning: None,
                        tool_status: None,
                    }),
                })
                .collect()),
        );

        let registry = test_registry();
        let theme = Theme::dark();
        let mut context = ViewContext::new(
            ViewEnv {
                screen: &screen,
                registry: &registry,
            },
            120,
            &theme,
        );
        SubagentInspectionView.render_limited(&mut context, 7);
        let rendered = context
            .lines
            .iter()
            .filter(|line| line.region == Region::Live)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");

        for row in 1..=5 {
            assert!(
                rendered.contains(&format!("restored child row {row}")),
                "{rendered}"
            );
        }
    }
}
