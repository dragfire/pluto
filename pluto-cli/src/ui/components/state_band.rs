//! Persistent turn-state chrome above the composer.
//!
//! The band is deliberately a view over the existing `Screen` state rather
//! than a second state machine. The reducer still owns approval precedence and
//! turn transitions; this component only gives the current state a bounded,
//! volatile rendering.

use std::time::Duration;

use crate::ui::components::transcript::{LiveRenderLiveness, render_item_with_policy};
use crate::ui::components::{RegionView, ViewContext};
use crate::ui::screen::{
    ApprovalAction, ApprovalState, LiveContent, MODEL_UPDATE_QUIET_AFTER, RunningTool, UiLayout,
};
use crate::ui::toolview;
use pluto_tui::geometry::str_width;
use pluto_tui::markdown::Row;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain, wrap_styled};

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
    /// so a long approval never evicts the editor or triggers transcript
    /// cementing merely because the band grew.
    pub(crate) fn render_limited(ctx: &mut ViewContext, max_rows: usize) -> bool {
        if max_rows == 0 {
            return false;
        }

        let rows = Self::rows(ctx, max_rows);
        let rendered = !rows.is_empty();
        for row in rows {
            // A state-band row is always volatile chrome. In particular it may
            // never borrow a transcript item's cement id.
            ctx.push(Region::StateBand, row, None);
        }
        rendered
    }

    fn rows(ctx: &ViewContext, max_rows: usize) -> Vec<Row> {
        let screen = ctx.env.screen;

        if let Some(approval) = screen.approval() {
            return approval_rows(approval, ctx, max_rows);
        }

        if let Some(terminal) = screen.state_band_terminal_item() {
            let rows = render_item_with_policy(
                &terminal.content,
                ctx.width,
                screen.tick,
                LiveRenderLiveness::new(screen.live_elapsed(), screen.model_update_age()),
                ctx.theme,
                screen.layout,
                screen.experiments(),
            );
            return retain_actionable_rows(rows, max_rows);
        }

        if screen.is_cancelling() {
            return ordinary_rows(
                ctx,
                &[
                    "◇ cancelling".to_string(),
                    "◇ stopping".to_string(),
                    "◇ stop".to_string(),
                ],
                "waiting for active work to stop",
                ctx.theme.status,
                max_rows,
            );
        }

        let total_tools = screen.live_tool_count();
        if total_tools > 0 {
            return tool_rows(ctx, screen.running(), total_tools, max_rows);
        }

        match screen.live() {
            // The rail owns the compact form, but when the optional state band
            // is present it must not collapse a named, still-streaming file
            // request back to a generic model wait.
            LiveContent::ToolCallPreparation(_) if screen.is_busy() => retain_actionable_rows(
                render_item_with_policy(
                    screen.live(),
                    ctx.width,
                    screen.tick,
                    LiveRenderLiveness::new(screen.live_elapsed(), screen.model_update_age()),
                    ctx.theme,
                    screen.layout,
                    screen.experiments(),
                ),
                max_rows,
            ),
            LiveContent::Spinner { detail, .. } if screen.is_busy() => {
                let update_age = screen.model_update_age().unwrap_or(screen.turn_elapsed());
                if update_age >= MODEL_UPDATE_QUIET_AFTER {
                    return awaiting_rows(ctx, Some(update_age), screen.turn_elapsed(), max_rows);
                }
                let detail = detail.clone().unwrap_or_else(|| screen.spinner_detail());
                let elapsed = format_elapsed(screen.turn_elapsed());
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
                    connecting_affordance(screen.turn_elapsed()),
                    ctx.theme.status,
                    max_rows,
                )
            }
            LiveContent::Reasoning(_) if screen.is_busy() => reasoning_rows(
                ctx,
                screen.model_update_age(),
                screen.turn_elapsed(),
                max_rows,
            ),
            LiveContent::Activity(activity) if screen.is_busy() && activity.preparing.is_some() => {
                retain_actionable_rows(
                    render_item_with_policy(
                        screen.live(),
                        ctx.width,
                        screen.tick,
                        LiveRenderLiveness::new(screen.live_elapsed(), screen.model_update_age()),
                        ctx.theme,
                        screen.layout,
                        screen.experiments(),
                    ),
                    max_rows,
                )
            }
            // Compact activity retains provider reasoning behind its stable
            // headline. Tool state already won above, so a no-tool activity
            // with reasoning is the same live phase as `LiveContent::Reasoning`.
            // Show that phase without exposing the compact reasoning body.
            LiveContent::Activity(activity) if screen.is_busy() && activity.has_reasoning() => {
                reasoning_rows(
                    ctx,
                    screen.model_update_age(),
                    screen.turn_elapsed(),
                    max_rows,
                )
            }
            LiveContent::Markdown(_) if screen.is_busy() => {
                let elapsed = format_elapsed(screen.turn_elapsed());
                ordinary_rows(
                    ctx,
                    &[format!("◇ writing · {elapsed}"), format!("◇ {elapsed}")],
                    "esc cancels",
                    ctx.theme.status,
                    max_rows,
                )
            }
            LiveContent::Error(_) | LiveContent::ApprovalRejected { .. } => retain_actionable_rows(
                render_item_with_policy(
                    screen.live(),
                    ctx.width,
                    screen.tick,
                    LiveRenderLiveness::new(screen.live_elapsed(), screen.model_update_age()),
                    ctx.theme,
                    screen.layout,
                    screen.experiments(),
                ),
                max_rows,
            ),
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
            | LiveContent::BudgetExhausted { .. }
            | LiveContent::Notice(_)
            | LiveContent::Echo(_)
            | LiveContent::SessionHeader { .. }
            | LiveContent::SessionUpdate(_) => {
                if screen.is_busy() {
                    awaiting_rows(
                        ctx,
                        screen.model_update_age(),
                        screen.turn_elapsed(),
                        max_rows,
                    )
                } else {
                    Vec::new()
                }
            }
        }
    }
}

/// Tool rows win over model reasoning because they name the external work a
/// user can interrupt. Their subject comes from toolview's argument-free
/// vocabulary; the state band must never turn raw tool payloads into chrome.
fn tool_rows(
    ctx: &ViewContext,
    running_tools: &[RunningTool],
    total_tools: usize,
    max_rows: usize,
) -> Vec<Row> {
    let running = running_tools.len();
    let completed = total_tools.saturating_sub(running);
    let headlines = match running_tools.first() {
        None => {
            let result = if total_tools == 1 {
                "tool result"
            } else {
                "tool results"
            };
            vec![
                format!("◇ finalizing {total_tools} {result}"),
                "◇ finalizing results".to_string(),
                "◇ finalizing".to_string(),
                "◇ tools".to_string(),
            ]
        }
        Some(first) if running_tools.iter().all(|tool| tool.name == first.name) => {
            tool_progress_headlines(
                &toolview::running_activity_summary(&first.name, running),
                running,
                completed,
            )
        }
        Some(_) => {
            let active = tool_count_label(running);
            if completed == 0 {
                vec![
                    format!("◇ {active} active"),
                    format!("◇ {running} active"),
                    "◇ tools active".to_string(),
                    "◇ tools".to_string(),
                ]
            } else {
                vec![
                    format!("◇ {active} active · {completed} complete"),
                    format!("◇ {running} active · {completed} done"),
                    format!("◇ {running} active"),
                    "◇ tools".to_string(),
                ]
            }
        }
    };
    ordinary_rows(
        ctx,
        &headlines,
        "esc aborts · completed results are kept",
        ctx.theme.tool_call,
        max_rows,
    )
}

fn tool_progress_headlines(activity: &str, running: usize, completed: usize) -> Vec<String> {
    let active = tool_count_label(running);
    if completed == 0 {
        return vec![
            format!("◇ {activity} · {active} active"),
            format!("◇ {active} active"),
            format!("◇ {running} active"),
            "◇ tools".to_string(),
        ];
    }
    vec![
        format!("◇ {activity} · {active} active · {completed} complete"),
        format!("◇ {active} active · {completed} complete"),
        format!("◇ {running} active · {completed} done"),
        format!("◇ {running} active"),
        "◇ tools".to_string(),
    ]
}

fn tool_count_label(count: usize) -> String {
    format!("{count} {}", if count == 1 { "tool" } else { "tools" })
}

/// Freshness changes the activity wording, not the information density. The
/// user gets one elapsed clock; the provider's last-update age stays diagnostic
/// state instead of becoming an extra sentence in the status band.
fn reasoning_rows(
    ctx: &ViewContext,
    update_age: Option<Duration>,
    turn_elapsed: Duration,
    max_rows: usize,
) -> Vec<Row> {
    let quiet = update_age.unwrap_or(turn_elapsed) >= MODEL_UPDATE_QUIET_AFTER;
    let headlines = thinking_headlines(turn_elapsed, quiet);
    ordinary_rows(ctx, &headlines, "esc cancels", ctx.theme.status, max_rows)
}

/// A busy turn outside the modeled spinner/reasoning/text/tool states still
/// receives the same concise model status. The event age selects `Still
/// thinking` after quiet time without exposing a diagnostic timestamp.
fn awaiting_rows(
    ctx: &ViewContext,
    update_age: Option<Duration>,
    turn_elapsed: Duration,
    max_rows: usize,
) -> Vec<Row> {
    let quiet = update_age.unwrap_or(turn_elapsed) >= MODEL_UPDATE_QUIET_AFTER;
    ordinary_rows(
        ctx,
        &thinking_headlines(turn_elapsed, quiet),
        "esc cancels",
        ctx.theme.status,
        max_rows,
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
    affordance: &str,
    color: crossterm::style::Color,
    max_rows: usize,
) -> Vec<Row> {
    let headline = animate_activity_marker(ctx.env.screen.tick, &fit_headline(ctx, headlines));
    let headline = vec![styled(&headline, color)];
    if max_rows == 1 || matches!(ctx.env.screen.layout, UiLayout::Zen) {
        return vec![headline];
    }
    vec![
        headline,
        vec![styled(
            &truncate_plain(affordance, ctx.width as usize),
            ctx.theme.muted,
        )],
    ]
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

fn approval_rows(approval: &ApprovalState, ctx: &ViewContext, max_rows: usize) -> Vec<Row> {
    let count = approval.calls().len();
    let noun = if count == 1 { "call" } else { "calls" };
    let verb = if count == 1 { "needs" } else { "need" };
    let heading = vec![styled(
        &truncate_plain(
            &format!("◆ HELD · {count} {noun} {verb} approval"),
            ctx.width as usize,
        ),
        // Violet is the blocked-on-a-human signal. Other state-band headlines
        // use the status/tool colors so this remains pre-attentive.
        ctx.theme.reasoning,
    )];
    if max_rows == 1 || matches!(ctx.env.screen.layout, UiLayout::Zen) {
        return vec![heading];
    }

    let mut call_rows = Vec::new();
    for (index, call) in approval.calls().iter().enumerate() {
        // Raw tool arguments can contain credentials. The band carries the
        // decision state, tool identity, and reason but deliberately omits
        // them; no credential-like input is copied into a volatile frame.
        call_rows.extend(wrap_styled(
            &[
                styled(
                    &format!("  {}. {} · ", index + 1, call.name),
                    ctx.theme.tool_call,
                ),
                styled(&call.reason.to_string(), ctx.theme.muted),
            ],
            ctx.width,
        ));
    }

    let choices = ApprovalAction::ALL
        .into_iter()
        .enumerate()
        .map(|(index, action)| {
            let marker = if index == approval.selected() {
                "›"
            } else {
                " "
            };
            vec![styled(
                &truncate_plain(
                    &format!("{marker} {}. {}", index + 1, action.label()),
                    ctx.width as usize,
                ),
                if index == approval.selected() {
                    ctx.theme.reasoning
                } else {
                    ctx.theme.foreground
                },
            )]
        })
        .collect::<Vec<_>>();
    let hint = vec![styled(
        &truncate_plain("↑/↓ select · 1–5 choose · ↵ confirm", ctx.width as usize),
        ctx.theme.muted,
    )];

    let full_len = 1 + call_rows.len() + choices.len() + 1;
    if full_len <= max_rows {
        let mut rows = vec![heading];
        rows.append(&mut call_rows);
        rows.extend(choices);
        rows.push(hint);
        return rows;
    }

    // A short terminal must retain the state and the currently actionable
    // choice. Additional call details are expendable before either of those.
    let selected = choices[approval.selected()].clone();
    if max_rows == 2 {
        return vec![heading, selected];
    }
    vec![heading, selected, hint]
}

/// Preserve the top-level state and final recovery/interaction row when a
/// terminal block cannot fit beside the composer. Its explanatory middle can
/// return on a taller resize; losing the recovery affordance cannot.
fn retain_actionable_rows(mut rows: Vec<Row>, max_rows: usize) -> Vec<Row> {
    if rows.len() <= max_rows {
        return rows;
    }
    if max_rows == 1 {
        rows.truncate(1);
        return rows;
    }
    let last = rows.pop();
    rows.truncate(max_rows.saturating_sub(1));
    if let Some(last) = last {
        rows.push(last);
    }
    rows
}

fn connecting_affordance(elapsed: Duration) -> &'static str {
    if elapsed >= Duration::from_secs(20) {
        "still waiting · esc cancels"
    } else if elapsed >= Duration::from_secs(5) {
        "slow response · esc cancels"
    } else {
        "no tokens yet · esc cancels"
    }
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
