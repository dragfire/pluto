//! Persistent turn-state chrome above the composer.
//!
//! The band is deliberately a view over the existing `Screen` state rather
//! than a second state machine. The reducer still owns approval precedence and
//! turn transitions; this component only gives the current state a bounded,
//! volatile rendering.

use std::time::Duration;

use crate::ui::components::task_list::TaskListView;
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::screen::MODEL_UPDATE_QUIET_AFTER;
use crate::ui::transcript::LiveContent;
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
    /// Render at most `max_rows` rows and report whether any state chrome was
    /// present. Composition computes this budget after reserving the composer,
    /// so model/provider status never evicts the editor or triggers transcript
    /// cementing merely because the band grew.
    pub(crate) fn render_limited(ctx: &mut ViewContext, max_rows: usize) -> bool {
        if max_rows == 0 {
            return false;
        }

        let rows = Self::rows(ctx);
        let ordinary_count = rows.len().min(max_rows);
        for row in rows.into_iter().take(ordinary_count) {
            // A state-band row is always volatile chrome. In particular it may
            // never borrow a transcript item's cement id.
            ctx.push(Region::StateBand, row, None);
        }
        let tasks_rendered =
            TaskListView::render_limited(ctx, max_rows - ordinary_count, ordinary_count > 0);
        ordinary_count > 0 || tasks_rendered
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
            LiveContent::Spinner { detail, .. } if screen.turn().is_busy() => {
                let update_age = screen
                    .turn()
                    .model_update_age()
                    .unwrap_or(screen.turn().elapsed());
                if update_age >= MODEL_UPDATE_QUIET_AFTER {
                    return awaiting_rows(ctx, Some(update_age), screen.turn().elapsed());
                }
                let detail = detail
                    .clone()
                    .unwrap_or_else(|| screen.selection().spinner_detail());
                let elapsed = format_elapsed(screen.turn().elapsed());
                ordinary_rows(
                    ctx,
                    &[
                        format!(
                            "◇ contacting {} · {} · {elapsed}",
                            detail.provider, detail.model,
                        ),
                        format!("◇ contacting {} · {elapsed}", detail.model),
                        format!("◇ contacting · {elapsed}"),
                        format!("◇ {elapsed}"),
                    ],
                    ctx.theme.status,
                )
            }
            LiveContent::Reasoning(_) if screen.turn().is_busy() => reasoning_rows(
                ctx,
                screen.turn().model_update_age(),
                screen.turn().elapsed(),
            ),
            LiveContent::Activity(activity)
                if screen.turn().is_busy() && activity.preparing.is_some() =>
            {
                Vec::new()
            }
            // Compact activity retains provider reasoning behind its stable
            // headline. The rail shows the detail; the band reports only the
            // model phase and elapsed time.
            LiveContent::Activity(activity)
                if screen.turn().is_busy() && activity.has_reasoning() =>
            {
                reasoning_rows(
                    ctx,
                    screen.turn().model_update_age(),
                    screen.turn().elapsed(),
                )
            }
            // A compact rail may keep settled receipts live while the provider
            // resumes. The band may report that renewed model wait, but it does
            // not repeat the receipts themselves.
            LiveContent::Activity(activity)
                if screen.turn().is_busy() && !activity.calls.is_empty() =>
            {
                awaiting_rows(
                    ctx,
                    screen.turn().model_update_age(),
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
            | LiveContent::ToolCallPreparation(_)
            | LiveContent::Markdown(_)
            | LiveContent::Reasoning(_)
            | LiveContent::ThoughtReceipt(_)
            | LiveContent::Activity(_)
            | LiveContent::ActivityReceipt(_)
            | LiveContent::ActivityExpanded(_)
            | LiveContent::ToolComplete { .. }
            | LiveContent::ToolExpanded { .. }
            | LiveContent::ReasoningExpanded(_)
            | LiveContent::ToolGroup { .. }
            | LiveContent::ToolGroupExpanded { .. }
            | LiveContent::Notice(_)
            | LiveContent::Echo(_)
            | LiveContent::SessionHeader { .. }
            | LiveContent::SessionUpdate(_) => {
                if screen.turn().is_busy() {
                    awaiting_rows(
                        ctx,
                        screen.turn().model_update_age(),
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
    turn_elapsed: Duration,
) -> Vec<Row> {
    let quiet = update_age.unwrap_or(turn_elapsed) >= MODEL_UPDATE_QUIET_AFTER;
    let headlines = thinking_headlines(turn_elapsed, quiet);
    ordinary_rows(ctx, &headlines, ctx.theme.status)
}

/// A busy turn outside the modeled spinner/reasoning/text/tool states still
/// receives the same concise model status. The event age selects `Still
/// thinking` after quiet time without exposing a diagnostic timestamp.
fn awaiting_rows(
    ctx: &ViewContext,
    update_age: Option<Duration>,
    turn_elapsed: Duration,
) -> Vec<Row> {
    let quiet = update_age.unwrap_or(turn_elapsed) >= MODEL_UPDATE_QUIET_AFTER;
    ordinary_rows(
        ctx,
        &thinking_headlines(turn_elapsed, quiet),
        ctx.theme.status,
    )
}

fn thinking_headlines(turn_elapsed: Duration, quiet: bool) -> Vec<String> {
    let phase = if quiet { "Still thinking" } else { "Thinking" };
    let elapsed = format_elapsed(turn_elapsed);
    vec![
        format!("◇ {phase} · {elapsed}"),
        format!("◇ {phase}"),
        "◇".to_string(),
    ]
}

impl RegionView for StateBandView {
    fn render(&self, ctx: &mut ViewContext) {
        Self::render_limited(ctx, usize::MAX);
    }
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

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 60 {
        return format!("{}:{:02}", seconds / 60, seconds % 60);
    }
    let tenths = elapsed.subsec_millis() / 100;
    if tenths == 0 {
        format!("{seconds}s")
    } else {
        format!("{seconds}.{tenths}s")
    }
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
