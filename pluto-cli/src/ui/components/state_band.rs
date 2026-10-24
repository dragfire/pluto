//! Persistent turn-state chrome above the composer.
//!
//! The band is deliberately a view over the existing `Screen` state rather
//! than a second state machine. The reducer still owns approval precedence and
//! turn transitions; this component only gives the current state a bounded,
//! volatile rendering.

use std::time::Duration;

use crate::ui::components::task_list::TaskListView;
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::contract::format_elapsed;
use crate::ui::screen::MODEL_UPDATE_QUIET_AFTER;
use crate::ui::screen::subagents::{clean_display, elapsed_label, status_label};
use crate::ui::transcript::LiveContent;
use pluto_engine::identity::SubagentId;
use pluto_tui::geometry::str_width;
use pluto_tui::markdown::Row;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain};

/// A quiet, single-cell pulse for work the user can still interrupt. Keeping
/// every frame one column wide lets narrow state bands reuse their existing
/// fitting policy without a layout jump.
const ACTIVITY_MARKER_FRAMES: [&str; 4] = ["◇", "◈", "◆", "◈"];
const ACTIVITY_MARKER_HOLD_TICKS: usize = 3;

/// The volatile state strip selected by the `state-band` experiment.
#[derive(Debug)]
pub struct StateBandView;

impl StateBandView {
    pub(crate) fn selected_child_target_fits(ctx: &ViewContext) -> bool {
        ctx.env
            .screen
            .selected_subagent_child()
            .is_some_and(|child| child_band_row(ctx, child, true).is_some())
    }

    /// Render at most `max_rows` rows and report whether any state chrome was
    /// present. Composition computes this budget after reserving the composer,
    /// so model/provider status never evicts the editor or triggers transcript
    /// cementing merely because the band grew.
    pub(crate) fn render_limited(
        ctx: &mut ViewContext,
        max_rows: usize,
    ) -> (bool, Vec<SubagentId>) {
        if max_rows == 0 {
            return (false, Vec::new());
        }

        let ordinary = Self::rows(ctx);
        let mut children = ctx
            .env
            .screen
            .subagents()
            .band_children()
            .filter_map(|child| {
                let selected = ctx.env.screen.selected_subagent() == Some(&child.snapshot.id);
                child_band_row(ctx, child, selected)
                    .map(|row| (child.snapshot.id.clone(), row, selected))
            })
            .collect::<Vec<_>>();
        children.sort_by_key(|(_, _, selected)| !*selected);

        let mut visible_children = Vec::new();
        let mut emitted = 0usize;
        for (id, row, _) in children.iter().filter(|(_, _, selected)| *selected) {
            if emitted >= max_rows {
                break;
            }
            ctx.push(Region::StateBand, row.clone(), None);
            visible_children.push(id.clone());
            emitted += 1;
        }
        for row in ordinary.into_iter().take(max_rows.saturating_sub(emitted)) {
            // A state-band row is always volatile chrome. In particular it may
            // never borrow a transcript item's cement id.
            ctx.push(Region::StateBand, row, None);
            emitted += 1;
        }
        let ordinary_count = emitted;
        for (id, row, _) in children.iter().filter(|(_, _, selected)| !*selected) {
            if emitted >= max_rows {
                break;
            }
            ctx.push(Region::StateBand, row.clone(), None);
            visible_children.push(id.clone());
            emitted += 1;
        }
        let tasks_rendered =
            TaskListView::render_limited(ctx, max_rows.saturating_sub(emitted), ordinary_count > 0);
        (emitted > 0 || tasks_rendered, visible_children)
    }

    fn rows(ctx: &ViewContext) -> Vec<Row> {
        let screen = ctx.env.screen;

        if screen.turn().is_cancelling() {
            return ordinary_rows(
                ctx,
                &[
                    "◇ cancelling".to_string(),
                    "◇ stopping".to_string(),
                    "◇ stop".to_string(),
                ],
                ctx.theme.status,
            );
        }

        if matches!(screen.transcript().live(), LiveContent::WaitingChildren)
            && screen.turn().is_busy()
        {
            return ordinary_rows(
                ctx,
                &[
                    "◇ Waiting for subagents".to_string(),
                    "◇ Waiting".to_string(),
                    "◇".to_string(),
                ],
                ctx.theme.status,
            );
        }

        // Tool preparation, running calls, and settled receipts belong to the
        // activity rail. The band yields while a call is in flight so the same
        // tool name, spinner, count, and elapsed clock cannot appear twice.
        if screen.transcript().live_tool_count() > 0 {
            return Vec::new();
        }

        match screen.transcript().live() {
            // A partial tool call has not executed yet, but it is still tool
            // activity and the rail already has the safe preparation wording.
            LiveContent::ToolCallPreparation(_) if screen.turn().is_busy() => Vec::new(),
            LiveContent::Spinner { .. } if screen.turn().is_busy() => {
                let update_age = screen
                    .turn()
                    .model_update_age()
                    .unwrap_or(screen.turn().elapsed());
                working_rows(ctx, update_age, screen.turn().elapsed())
            }
            // Verbose reasoning already owns its live heading, elapsed clock,
            // stream marker, and cancellation hint. Repeating the phase here
            // creates a second competing status surface beneath the block.
            LiveContent::Reasoning(_) if screen.turn().is_busy() => Vec::new(),
            LiveContent::Activity(activity)
                if screen.turn().is_busy() && activity.preparing.is_some() =>
            {
                Vec::new()
            }
            // Compact activity retains provider reasoning behind its stable
            // headline. The rail shows the detail; the band reports only the
            // model phase and elapsed time.
            LiveContent::Activity(activity)
                if screen.turn().is_busy()
                    && activity.calls.is_empty()
                    && activity.has_reasoning() =>
            {
                reasoning_rows(
                    ctx,
                    screen.turn().model_update_age(),
                    screen.turn().reasoning_elapsed(),
                    screen.turn().elapsed(),
                )
            }
            // A compact rail may keep settled receipts live while the provider
            // resumes. The band may report that renewed model wait, but it does
            // not repeat the receipts themselves.
            LiveContent::Activity(activity)
                if screen.turn().is_busy() && !activity.calls.is_empty() =>
            {
                working_rows(
                    ctx,
                    screen
                        .turn()
                        .model_update_age()
                        .unwrap_or(screen.turn().elapsed()),
                    screen.turn().elapsed(),
                )
            }
            LiveContent::Markdown(_) if screen.turn().is_busy() => {
                let elapsed = format_elapsed(screen.turn().elapsed());
                ordinary_rows(
                    ctx,
                    &[format!("◇ writing · {elapsed}"), format!("◇ {elapsed}")],
                    ctx.theme.status,
                )
            }
            // Errors, rejection feedback, and terminal blocks render through
            // the transcript or their dedicated surface, never as generic
            // state-band rows.
            LiveContent::Error(_)
            | LiveContent::ApprovalRejected { .. }
            | LiveContent::BudgetExhausted { .. } => Vec::new(),
            LiveContent::Empty
            | LiveContent::Spinner { .. }
            | LiveContent::WaitingChildren
            | LiveContent::ToolCallPreparation(_)
            | LiveContent::Markdown(_)
            | LiveContent::Reasoning(_)
            | LiveContent::ThoughtReceipt { .. }
            | LiveContent::Activity(_)
            | LiveContent::ActivityReceipt(_)
            | LiveContent::ActivityExpanded(_)
            | LiveContent::ToolComplete { .. }
            | LiveContent::ToolExpanded { .. }
            | LiveContent::ReasoningExpanded(_)
            | LiveContent::ToolGroup { .. }
            | LiveContent::ToolGroupExpanded { .. }
            | LiveContent::ChildAttachment { .. }
            | LiveContent::Notice(_)
            | LiveContent::Echo(_)
            | LiveContent::SessionHeader { .. }
            | LiveContent::SessionUpdate(_) => {
                if screen.turn().is_busy() {
                    working_rows(
                        ctx,
                        screen
                            .turn()
                            .model_update_age()
                            .unwrap_or(screen.turn().elapsed()),
                        screen.turn().elapsed(),
                    )
                } else {
                    Vec::new()
                }
            }
        }
    }
}

/// Freshness changes the activity wording, not the information density. The
/// user gets one elapsed clock; the provider's last-update age stays diagnostic
/// state instead of becoming an extra sentence in the status band.
fn reasoning_rows(
    ctx: &ViewContext,
    update_age: Option<Duration>,
    reasoning_elapsed: Duration,
    turn_elapsed: Duration,
) -> Vec<Row> {
    let update_age = update_age.unwrap_or(turn_elapsed);
    if update_age >= MODEL_UPDATE_QUIET_AFTER {
        return working_rows(ctx, update_age, turn_elapsed);
    }
    let headlines = thinking_headlines(reasoning_elapsed);
    ordinary_rows(ctx, &headlines, ctx.theme.status)
}

/// Generic provider work must not claim reasoning tokens exist. Freshness can
/// make the wait less assertive without changing that semantic boundary.
fn working_rows(ctx: &ViewContext, update_age: Duration, turn_elapsed: Duration) -> Vec<Row> {
    let quiet = update_age >= MODEL_UPDATE_QUIET_AFTER;
    let phase = if quiet { "Still working" } else { "Working" };
    let elapsed = format_elapsed(turn_elapsed);
    ordinary_rows(
        ctx,
        &[
            format!("◇ {phase} · {elapsed}"),
            format!("◇ {phase}"),
            "◇".to_string(),
        ],
        ctx.theme.status,
    )
}

fn thinking_headlines(reasoning_elapsed: Duration) -> Vec<String> {
    let elapsed = format_elapsed(reasoning_elapsed);
    vec![
        format!("◇ Thinking · {elapsed}"),
        "◇ Thinking".to_string(),
        "◇".to_string(),
    ]
}

impl RegionView for StateBandView {
    fn render(&self, ctx: &mut ViewContext) {
        Self::render_limited(ctx, usize::MAX);
    }
}

fn child_band_row(
    ctx: &ViewContext,
    child: &crate::ui::screen::subagents::ChildView,
    selected: bool,
) -> Option<Row> {
    use pluto_tui::geometry::str_width;

    let number = child.snapshot.ordinal;
    let status = clean_display(&status_label(&child.snapshot.status), 48);
    let agent = clean_display(&child.snapshot.agent, 40);
    let title = clean_display(&child.snapshot.title, 72);
    let elapsed = elapsed_label(child.elapsed());
    let tokens = child.token_spend().total();
    let marker = if selected { "▸" } else { "◇" };
    let full = if selected && child.live() {
        format!(
            "{marker} #{number} {agent} · {status} · {title} · {} · {tokens} tokens · {elapsed} · Esc cancel · Ctrl+o inspect · Alt+o open",
            child.tool_count_label()
        )
    } else if selected {
        format!(
            "{marker} #{number} {agent} · {status} · {title} · {} · {tokens} tokens · {elapsed} · Ctrl+o inspect · Alt+o open",
            child.tool_count_label()
        )
    } else {
        format!(
            "{marker} #{number} {agent} · {status} · {title} · {} · {tokens} tokens · {elapsed}",
            child.tool_count_label()
        )
    };
    let compact = if selected && child.live() {
        format!("{marker} #{number} {status} · Esc cancel · Ctrl+o inspect · Alt+o open")
    } else if selected {
        format!("{marker} #{number} {status} · Ctrl+o inspect · Alt+o open")
    } else {
        format!("{marker} #{number} {status} · {}", child.tool_count_label())
    };
    let minimal = if selected && child.live() {
        format!("{marker} #{number} · Esc cancel · Ctrl+o inspect")
    } else if selected {
        format!("{marker} #{number} · Ctrl+o inspect")
    } else {
        format!("{marker} #{number} {status}")
    };
    [full, compact, minimal]
        .into_iter()
        .find(|line| str_width(line) <= ctx.width.max(1))
        .map(|line| vec![styled(&line, ctx.theme.status)])
}

fn ordinary_rows(
    ctx: &ViewContext,
    headlines: &[String],
    color: crossterm::style::Color,
) -> Vec<Row> {
    let headline =
        animate_activity_marker(ctx.env.screen.turn().tick(), &fit_headline(ctx, headlines));
    let headline = vec![styled(&headline, color)];
    vec![headline]
}

fn animate_activity_marker(tick: usize, headline: &str) -> String {
    let Some(suffix) = headline.strip_prefix('◇') else {
        return headline.to_string();
    };
    let frame = (tick / ACTIVITY_MARKER_HOLD_TICKS) % ACTIVITY_MARKER_FRAMES.len();
    format!("{}{suffix}", ACTIVITY_MARKER_FRAMES[frame])
}

/// Drop optional state subjects as a whole before truncating. A clipped model
/// id is neither useful identity nor a trustworthy one; the state glyph and
/// elapsed clock remain present at every supported terminal width.
fn fit_headline(ctx: &ViewContext, headlines: &[String]) -> String {
    let width = ctx.width.max(1);
    headlines
        .iter()
        .find(|headline| str_width(headline) <= width)
        .cloned()
        .unwrap_or_else(|| {
            let fallback = headlines.last().map_or("◇", String::as_str);
            truncate_plain(fallback, width as usize)
        })
}

#[cfg(test)]
mod tests {
    use super::{ACTIVITY_MARKER_FRAMES, animate_activity_marker};
    use pluto_tui::geometry::str_width;

    #[test]
    fn activity_marker_pulses_in_place() {
        let frames = [0, 3, 6, 9]
            .into_iter()
            .map(|tick| animate_activity_marker(tick, "◇ Thinking · 20s"))
            .collect::<Vec<_>>();

        assert_eq!(
            frames,
            vec![
                "◇ Thinking · 20s",
                "◈ Thinking · 20s",
                "◆ Thinking · 20s",
                "◈ Thinking · 20s",
            ]
        );
        assert!(
            ACTIVITY_MARKER_FRAMES
                .iter()
                .all(|marker| str_width(marker) == 1),
            "a pulse frame would shift narrow state-band layout"
        );
    }
}
