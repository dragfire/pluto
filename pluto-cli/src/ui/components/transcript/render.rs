//! Transcript block and item rendering.

use crate::ui::contract::{LLM_LIVE_COMPACT_WIDTH, format_elapsed, format_whole_seconds};
use crate::ui::screen::MODEL_UPDATE_QUIET_AFTER;
use crate::ui::screen::statusline::UiLayout;
use crate::ui::screen::turn::TurnState;
use crate::ui::toolview::subagent::ChildIndex;
use crate::ui::toolview::{self, tool_view};
use crate::ui::transcript::policy::{
    REASONING_WINDOW_ROWS, is_promoted_call, reasoning_body_width,
};
use crate::ui::transcript::{
    ActivityCall, ActivityDetail, ActivityState, CementedItem, LiveContent, PreparingCall, Rail,
    ReasoningState, ToolCallPreparation, ToolGroupMember, Transcript,
};
use crossterm::style::Color;
use pluto_engine::agent::{BudgetKind, BudgetUsage, ToolStatus};
use pluto_tui::geometry::str_width;
use pluto_tui::markdown::{self, Row};
use pluto_tui::render::Span;
use pluto_tui::text::{
    styled, styled_bold, themed_wrapped, trim_trailing_blank_rows, truncate_middle,
    truncate_middle_spans, truncate_plain, wrap_styled, wrap_text,
};
use pluto_tui::theme::Theme;
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

/// The model-facing clocks required by volatile transcript rendering.
///
/// A repaint tick is intentionally not part of this value: it controls visual
/// animation, while these two durations describe provider liveness. Keeping
/// them together prevents a caller from updating a phase age without deciding
/// whether the provider-update age changed too.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LiveRenderLiveness {
    phase_elapsed: Duration,
    model_update_age: Option<Duration>,
}

impl LiveRenderLiveness {
    pub(crate) fn new(phase_elapsed: Duration, model_update_age: Option<Duration>) -> Self {
        Self {
            phase_elapsed,
            model_update_age,
        }
    }
}

use super::header::{render_session_header, render_session_update};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// Five seconds is long enough that an ordinary request deserves a clearer
// hint; twenty seconds separates a genuinely slow response from a spinner a
// user is likely to mistake for a stalled session.
const SLOW_RESPONSE_AFTER: Duration = Duration::from_secs(5);
const STILL_WAITING_AFTER: Duration = Duration::from_secs(20);

/// Gutter markers used by the settled reasoning window and compact activity.
/// The frames rotate the three dots of `∴` rather than swapping in unrelated
/// glyphs, so the motion reads as one mark turning over — quieter than the tool
/// spinner, which is what a background activity should be. Frame 0 is the
/// resting shape every cemented block renders with.
const REASONING_FRAMES: [&str; 2] = ["∴", "∵"];

/// Ticks each reasoning frame holds. The tick drives the tool spinner at one
/// frame per tick; the marker moves at a quarter of that.
const REASONING_FRAME_TICKS: usize = 4;

/// Columns the turn rail's gutter occupies (`│ `). Taken off the content width,
/// so a railed block wraps inside its rail instead of under it.
const RAIL_WIDTH: u16 = 2;

/// Least whitespace between a headline and the target it introduces.
const TARGET_GAP: usize = 2;

/// Blank columns kept between a headline and the right-margin ordinal. Below
/// this the two read as one string, so the ordinal is dropped instead — it is
/// an `/expand` handle, not content, and it may never push the headline around.
const ORDINAL_GAP: usize = 2;

/// Keep the live rail useful during a long tool barrage without allowing it to
/// push the composer permanently off-screen. The complete chronology remains
/// in `ActivityState` and is available through expansion.
const MAX_LIVE_ACTIVITY_ROWS: usize = 8;

/// Verbose live tool rail: every in-flight call and every result still held
/// by an open batch, in dispatch order inside one `╭─` / `│` / `╰─` frame.
///
/// The rail stays live until its calls settle because cement cannot be
/// revised: a running row animates on [`SPINNER_FRAMES`], and a batch-mate's
/// result flips that row to `✓`/`✗`/`⊘` in place. `flush_batch` then moves the
/// whole batch into scrollback with its full output. `subagent_result` rows
/// render through child rows instead; when only they remain, one spinner
/// keeps liveness.
pub(crate) fn render_running(
    transcript: &Transcript,
    width: u16,
    tick: usize,
    theme: &Theme,
) -> Vec<Row> {
    if transcript.activity_detail() == ActivityDetail::Compact {
        return Vec::new();
    }
    let rows = transcript.live_tool_rows();
    let tool_rows: Vec<_> = rows
        .iter()
        .filter(|row| !is_subagent_result(&row.name))
        .collect();
    let frame = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
    if tool_rows.is_empty() {
        return if rows.is_empty() {
            Vec::new()
        } else {
            vec![vec![styled(
                &truncate_middle(&format!("{frame} Working"), width as usize),
                theme.tool_call,
            )]]
        };
    }

    let header = if tool_rows.len() == 1 {
        "╭─ 1 call".to_string()
    } else {
        format!("╭─ {} calls", tool_rows.len())
    };
    let mut rendered = vec![vec![styled(
        &truncate_plain(&header, width as usize),
        theme.muted,
    )]];
    let inner = width.saturating_sub(RAIL_WIDTH).max(1);
    for row in tool_rows {
        let (marker, marker_color) = match row.status {
            None => (frame, theme.tool_call),
            Some(ToolStatus::Ok) => ("✓", theme.tool_result),
            Some(ToolStatus::Err) => ("✗", theme.error),
            Some(ToolStatus::Cancelled) => ("⊘", theme.muted),
        };
        // Same target styling and verb family the settled block cements, so
        // finishing a call only flips its marker (and `Searching` → `Searched`).
        let view = tool_view(&row.name, &row.args, "", transcript.children());
        let headline = tool_headline_spans(
            &view,
            &row.name,
            marker,
            marker_color,
            theme,
            row.status.is_none(),
        );
        for wrapped in wrap_styled(&headline, inner) {
            let mut line = vec![styled("│ ", theme.muted)];
            line.extend(wrapped);
            rendered.push(truncate_middle_spans(&line, width as usize));
        }
    }
    rendered.push(vec![styled(
        &truncate_plain("╰─", width as usize),
        theme.muted,
    )]);
    rendered
}

/// Render a cemented item inside its turn rail, or plainly when it has none.
///
/// The rail is applied here rather than inside each block renderer so that
/// every kind of block gets the same gutter and the same reduced content width,
/// and so the block renderers stay unaware that turns exist.
pub(crate) fn render_cemented_block(
    item: &CementedItem,
    width: u16,
    tick: usize,
    theme: &Theme,
    layout: UiLayout,
    truncated_ordinal: Option<usize>,
) -> Vec<Row> {
    let Some(rail) = item.rail else {
        return render_cemented_item(item, width, tick, theme, layout, truncated_ordinal);
    };
    let inner = width.saturating_sub(RAIL_WIDTH).max(1);
    let rows = render_cemented_item(item, inner, tick, theme, layout, truncated_ordinal);
    if rows.is_empty() {
        return rows;
    }
    let mut railed = Vec::new();
    if let Rail::Opening { calls } = rail {
        railed.extend(self::rows(themed_wrapped(
            &format!("╭─ {calls} calls"),
            width,
            theme.muted,
        )));
    }
    for (index, row) in rows.into_iter().enumerate() {
        // The closing glyph belongs to the block's first row; what follows it
        // is that block's own body, already past the end of the rail.
        let gutter = match (rail, index) {
            (Rail::Closing, 0) => "╰ ",
            (Rail::Closing, _) => "  ",
            _ => "│ ",
        };
        let mut prefixed = vec![styled(gutter, theme.muted)];
        prefixed.extend(row);
        railed.push(prefixed);
    }
    railed
}

pub(crate) fn render_cemented_item(
    item: &CementedItem,
    width: u16,
    tick: usize,
    theme: &Theme,
    layout: UiLayout,
    truncated_ordinal: Option<usize>,
) -> Vec<Row> {
    match &item.content {
        LiveContent::SessionHeader(meta) => render_session_header(meta, width, theme),
        LiveContent::SessionUpdate(message) => render_session_update(message, width, theme),
        LiveContent::ToolComplete { output, .. } => {
            render_tool(item, output, width, theme, layout, truncated_ordinal)
        }
        LiveContent::ToolExpanded { name, args, output } => {
            render_expanded_tool(name, args, output, width, theme, &item.children)
        }
        LiveContent::ToolGroup { name, members } => {
            render_group(name, members, width, theme, truncated_ordinal)
        }
        LiveContent::ToolGroupExpanded { name, members } => {
            render_expanded_group(name, members, width, theme)
        }
        LiveContent::ChildAttachment { .. } => Vec::new(),
        LiveContent::ChildOutcome {
            ordinal,
            title,
            follow_up,
            status,
            ..
        } => render_child_outcome(*ordinal, title, *follow_up, *status, width, theme),
        LiveContent::ActivityReceipt(activity) => {
            render_activity_receipt(activity, width, theme, &item.children)
        }
        LiveContent::ActivityExpanded(activity) => {
            render_activity_expanded(activity, width, theme, &item.children)
        }
        // Cemented reasoning is settled text: the marker stops animating, and
        // a clipped window earns its `ctrl+o` hint (offered only once thinking
        // is done — the hint would be a moving target mid-stream).
        LiveContent::Reasoning(reasoning) if layout.shows_reasoning() => {
            render_reasoning(reasoning.text(), width, theme, true)
        }
        // The zen headline is volatile status. Settled reasoning stays hidden
        // unless the user explicitly expands it.
        LiveContent::Reasoning(_) => Vec::new(),
        // Every remaining kind renders identically live and cemented, and the
        // live renderer is the exhaustive match — including the terminal
        // blocks, which are cemented on arrival but must still see the
        // experiment policy.
        _ => render_item_with_policy(
            &item.content,
            width,
            tick,
            LiveRenderLiveness::new(TurnState::elapsed_for_tick(tick), None),
            theme,
            layout,
            &item.children,
        ),
    }
}

/// Render a completed tool call as plain text (summary + output body) that
/// scrolls into the terminal transcript, like Claude/Codex. Bodies longer than
/// their budget are truncated at render time with an expand hint; the rest is
/// reachable via `/expand` / `ctrl+o`, which cements a NEW `ToolExpanded` item
/// (the truncated original is never mutated).
///
/// The summary and body come from `toolview`, so a `write_file`/`edit_file`
/// result renders as `path +added -removed` over a colored diff instead of the
/// raw JSON report the tool actually returned.
///
/// Only the status marker carries the status color. A headline in one
/// full-width color run makes every successful call shout as loudly as the one
/// failure among them and leaves nothing to distinguish the file that was read
/// from the fact that it was read. Instead the verb takes the tool accent, the
/// directory recedes, and the basename is lit — with a compact gap that keeps
/// short labels from pushing their targets toward the right edge.
///
/// `truncated_ordinal` is the 1-based ordinal of this tool among all truncated
/// tools in the frame, computed in `TranscriptView` where the whole cemented
/// list is visible (never per-item here — that would be unstable). `None` when
/// this tool is not truncated.
pub(crate) fn render_tool(
    item: &CementedItem,
    output: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
    truncated_ordinal: Option<usize>,
) -> Vec<Row> {
    let (name, args, status) = match &item.content {
        LiveContent::ToolComplete {
            name, args, status, ..
        } => (name.as_str(), args.as_str(), *status),
        _ => ("?", "", ToolStatus::Ok),
    };
    if status == ToolStatus::Ok
        && toolview::subagent::is_successful_subagent_receipt(name, args, output, &item.children)
    {
        return Vec::new();
    }
    let (color, marker) = match status {
        ToolStatus::Ok => (theme.tool_result, "✓"),
        ToolStatus::Err => (theme.error, "✗"),
        ToolStatus::Cancelled => (theme.muted, "⊘"),
    };
    let view = tool_view(name, args, output, &item.children);
    let truncated = view.is_truncated();

    let mut headline = tool_headline_spans(&view, name, marker, color, theme, false);
    if truncated && let Some(ordinal) = truncated_ordinal {
        push_ordinal(&mut headline, ordinal, width, theme);
    }
    let mut body: Vec<Row> = Vec::new();
    let mut rows: Vec<Row> = wrap_styled(&headline, width);
    if layout.shows_tool_output() {
        body.extend(view.collapsed_rows(body_width(width), theme));
    }
    if truncated {
        // The hint renders in BOTH layouts: zen hides the body but still needs
        // to signal that output exists and how to reach it. One muted line.
        //
        // Two wordings, because there are two things `ctrl+o` can be holding.
        // A body within its budget whose headline was elided hides no lines at
        // all — `+0 lines` would be a hint that denies there is anything to
        // expand, and the subtraction that produced it would underflow.
        let hidden = view.hidden_lines();
        let hint = if hidden == 0 {
            "  … call truncated · ctrl+o to expand".to_owned()
        } else {
            format!("  … +{hidden} lines · ctrl+o to expand")
        };
        body.extend(self::rows(themed_wrapped(&hint, width, theme.muted)));
    } else {
        body = trim_trailing_blank_rows(body);
    }
    rows.extend(body);
    rows
}

/// Separate a headline from its target by a small, consistent gap.
fn pad(text: &str) -> String {
    format!("{text}{}", " ".repeat(TARGET_GAP))
}

/// A tool block's headline as spans: the marker in the outcome color, the verb
/// subdued, the target lit, then a mutation's line counts and any detail.
///
/// Several surfaces render this same headline — the cemented row, the promoted
/// mutation block, an expanded group's members — and all but the first used to
/// hand the whole thing to `styled` as one string, in the marker's color. That
/// is how a promoted edit arrived as a solid green line: the ink that means
/// "this succeeded" was applied to the sentence it introduces, so the target
/// the reader is looking for had no ink of its own.
fn tool_headline_spans(
    view: &toolview::ToolView,
    name: &str,
    marker: &str,
    color: Color,
    theme: &Theme,
    running: bool,
) -> Vec<Span> {
    // Elided, not whole: a headline is scanned, and an unbounded `bash` command
    // wraps over the result it introduces. The full command stays in the
    // `ToolExpanded` companion.
    let target = view.elided_target();
    // The gap separates a verb from its target, so a call with no target to
    // name does not pay for it — otherwise the row ends in trailing whitespace
    // that no later trim can tell from content.
    let gap = |label: &str| {
        if target.is_empty() {
            label.to_owned()
        } else {
            pad(label)
        }
    };
    let mut spans = vec![styled(&format!("{marker} "), color)];
    // A verb where one exists, otherwise the tool's own name.
    //
    // `theme.status`, the same ink the activity rail gives its verbs. These are
    // not separate surfaces to the reader: a promoted mutation block renders
    // directly beneath the rail rows of the receipt it belongs to, so a verb in
    // the accent here put `Edited` in violet one line under an aqua `Read` and
    // `Ran`. One thing, named the same way, gets one ink.
    let verb = if running {
        toolview::running_call_verb(name)
    } else {
        toolview::call_verb(name)
    };
    match verb {
        Some(verb) => spans.push(styled_bold(&gap(verb), theme.status)),
        None => spans.push(styled(&gap(name), theme.muted)),
    }
    spans.push(styled(&target.directory, theme.muted));
    spans.push(styled_bold(&target.name, theme.assistant));
    spans.push(styled(&target.scope, theme.muted));
    // A mutation's line counts, inked like the diff rows they count.
    spans.extend(view.stat_spans(theme));
    // What the call amounted to, beside what it was called on: `Listed tests —
    // 3 entries`. Muted, because it qualifies the target rather than naming it.
    if let Some(detail) = &view.detail {
        spans.push(styled(&format!(" — {detail}"), theme.muted));
    }
    spans
}

/// Render a group headline (`Read 4 files`) as spans: the verb in the same ink
/// every other tool verb takes, the count in `muted`, and the same compact gap
/// before its targets.
fn group_headline_spans(headline: &str, theme: &Theme) -> Vec<Span> {
    let Some((verb, rest)) = headline.split_once(' ') else {
        return vec![styled(&pad(headline), theme.muted)];
    };
    let rest = format!(" {rest}");
    vec![
        styled_bold(verb, theme.status),
        styled(&rest, theme.muted),
        styled(&" ".repeat(TARGET_GAP), theme.muted),
    ]
}

/// Right-align `ordinal` at the far edge of a one-row headline.
///
/// The ordinal exists only as the `/expand <n>` handle, so it sits out of the
/// reading path — and it yields entirely when the headline is long enough that
/// placing it would either overlap the text or wrap the row. A handle is worth
/// less than the line it labels.
fn push_ordinal(headline: &mut Vec<Span>, ordinal: usize, width: u16, theme: &Theme) {
    let ordinal = ordinal.to_string();
    let used: usize = headline
        .iter()
        .map(|span| str_width(span.text()) as usize)
        .sum();
    let room = (width as usize).saturating_sub(used + ordinal.len());
    if room < ORDINAL_GAP {
        return;
    }
    headline.push(styled(&" ".repeat(room), theme.muted));
    headline.push(styled(&ordinal, theme.muted));
}

/// Render a `ToolExpanded` cemented item: header `↳ {summary} — full output` in
/// `theme.tool_call`, then the whole body with the usual 2-space indent (and,
/// for a file mutation, the whole diff with its per-line colors). Renders in
/// BOTH layouts — the explicit user request overrides zen's summary-only rule
/// (all width-bound invariants still hold; everything goes through
/// `themed_wrapped` / `ToolView::spans`).
fn render_expanded_tool(
    name: &str,
    args: &str,
    output: &str,
    width: u16,
    theme: &Theme,
    children: &ChildIndex,
) -> Vec<Row> {
    let view = tool_view(name, args, output, children);
    let mut lines = rows(themed_wrapped(
        &format!("↳ {} — full output", view.headline_with_detail()),
        width,
        theme.tool_call,
    ));
    lines.extend(view.rows(view.len(), body_width(width), theme));
    trim_trailing_blank_rows(lines)
}

/// Render a collapsed batch: one row naming what the calls did and what they
/// did it to, then the expand hint.
///
/// ```text
/// ✓ Read 4 files  view.rs, mod.rs, state.rs, +1 more     1
///   … 4 outputs · ctrl+o to expand
/// ```
///
/// The headline uses the same compact gap as an individual call, so a group
/// reads like one call row that happens to name four files.
///
/// Unconditionally `✓`: only successful calls are ever folded into a group, so
/// a failure keeps its own `✗` row and cannot hide behind this one.
///
/// Takes no `UiLayout`, unlike `render_tool`. The target list is summary, not
/// output — it is the collapsed stand-in for the headlines this group replaced,
/// not the bodies — so zen's "summaries only" rule keeps it, and a group reads
/// identically in both layouts.
fn render_group(
    name: &str,
    members: &[ToolGroupMember],
    width: u16,
    theme: &Theme,
    truncated_ordinal: Option<usize>,
) -> Vec<Row> {
    let headline = toolview::group_headline(name, members.len(), false);
    let targets = toolview::group_targets(name, members.iter().map(|m| m.args.as_str()));
    let mut summary = vec![styled("✓ ", theme.tool_result)];
    summary.extend(group_headline_spans(&headline, theme));
    summary.push(styled_bold(&targets, theme.assistant));
    if let Some(ordinal) = truncated_ordinal {
        push_ordinal(&mut summary, ordinal, width, theme);
    }
    let mut lines = wrap_styled(&summary, width);
    let hint = format!("  … {} outputs · ctrl+o to expand", members.len());
    lines.extend(rows(themed_wrapped(&hint, width, theme.muted)));
    lines
}

/// Render a `ToolGroupExpanded`: the group's header, then every member laid out
/// as the individual `✓ name(target)` row plus full body it would have had if
/// the batch had never collapsed. Members go through `tool_view` and
/// `ToolView::spans` like any other result, so wrapping and width invariants
/// hold without restating them here.
fn render_expanded_group(
    name: &str,
    members: &[ToolGroupMember],
    width: u16,
    theme: &Theme,
) -> Vec<Row> {
    let headline = toolview::group_headline(name, members.len(), false);
    let mut lines = rows(themed_wrapped(
        &format!("↳ {headline} — full output"),
        width,
        theme.tool_call,
    ));
    for member in members {
        // No child index: a group only ever folds `CallClass::Explore` calls.
        let view = tool_view(name, &member.args, &member.output, &ChildIndex::default());
        // Indented, but inked like the cemented row it stands in for: only the
        // marker is green.
        let mut headline = vec![Span::plain("  ")];
        headline.extend(tool_headline_spans(
            &view,
            name,
            "✓",
            theme.tool_result,
            theme,
            false,
        ));
        lines.extend(wrap_styled(&headline, width));
        lines.extend(view.rows(view.len(), body_width(width), theme));
    }
    trim_trailing_blank_rows(lines)
}

/// Render the settled reasoning window and expose expansion only when it
/// clipped earlier rows. The body is parsed from the complete thought so
/// inline formatting survives when its opening marker has scrolled away.
fn render_reasoning(text: &str, width: u16, theme: &Theme, hint: bool) -> Vec<Row> {
    let wrapped = reasoning_markdown_rows(text, reasoning_body_width(width), theme);
    let hidden = wrapped.len().saturating_sub(REASONING_WINDOW_ROWS);
    let marker = REASONING_FRAMES[0];
    let mut rendered: Vec<Row> = wrapped[hidden..]
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let gutter = if index == 0 {
                format!("{marker} ")
            } else {
                "  ".to_string()
            };
            let mut spans = vec![styled(&gutter, theme.reasoning)];
            spans.extend_from_slice(row);
            truncate_middle_spans(&spans, width as usize)
        })
        .collect();
    if hint && hidden > 0 {
        rendered.extend(rows(themed_wrapped(
            &format!("  … +{hidden} lines · ctrl+o to expand"),
            width,
            theme.muted,
        )));
    }
    rendered
}

/// Parse the complete thought before any live or settled row window is taken.
/// That preserves inline formatting whose opening marker scrolled out of view.
fn reasoning_markdown_rows(text: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let mut reasoning_theme = theme.clone();
    reasoning_theme.assistant = theme.reasoning;
    markdown::render(text, width, &reasoning_theme)
}

fn render_connecting(
    elapsed: Duration,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
    root_chords: bool,
) -> Vec<Row> {
    let clock = format_elapsed(elapsed);
    let compact = width < LLM_LIVE_COMPACT_WIDTH;
    let headline = format!("◇ Working · {clock}");
    let mut rendered = if matches!(layout, UiLayout::Zen) {
        // Zen keeps a single live row even at very narrow widths.
        vec![vec![styled(
            &truncate_plain(&headline, width as usize),
            theme.assistant,
        )]]
    } else {
        rows(themed_wrapped(&headline, width, theme.assistant))
    };
    // Zen intentionally keeps one quiet row: the extra diagnostic line is
    // useful in the full transcript but breaks its sparse one-line grammar.
    if !compact && !matches!(layout, UiLayout::Zen) {
        let hint = if elapsed >= STILL_WAITING_AFTER {
            "still waiting"
        } else if elapsed >= SLOW_RESPONSE_AFTER {
            "slow response"
        } else {
            "no tokens yet"
        };
        let hint = if root_chords {
            format!("{hint} · esc cancels")
        } else {
            hint.to_string()
        };
        rendered.extend(rows(themed_wrapped(&hint, width, theme.muted)));
    }
    rendered
}

fn render_phased_reasoning(
    reasoning: &ReasoningState,
    width: u16,
    tick: usize,
    liveness: LiveRenderLiveness,
    theme: &Theme,
    root_chords: bool,
) -> Vec<Row> {
    let elapsed = format_elapsed(liveness.phase_elapsed);
    let waiting = model_is_quiet(liveness.model_update_age, liveness.phase_elapsed);
    let marker = if waiting {
        "·"
    } else {
        SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
    };
    let phase = if waiting {
        "Waiting for model"
    } else {
        "Thinking"
    };

    if reasoning.is_folded() && !root_chords {
        return rows(themed_wrapped(
            &format!("{marker} {phase} · {elapsed}"),
            width,
            theme.muted,
        ));
    }
    if reasoning.is_folded() {
        return render_folded_reasoning(phase, marker, &elapsed, width, theme);
    }

    let mut rendered = vec![vec![styled(
        &fit_reasoning_header(phase, marker, &elapsed, waiting, width),
        theme.muted,
    )]];
    let body = reasoning_markdown_rows(reasoning.text(), reasoning_body_width(width), theme);
    let hidden = body.len().saturating_sub(REASONING_WINDOW_ROWS);
    if hidden > 0 {
        rendered.push(railed_reasoning_text(
            "… earlier reasoning",
            width,
            theme.muted,
            theme,
        ));
    }
    rendered.extend(
        body[hidden..]
            .iter()
            .map(|row| railed_reasoning_spans(row, width, theme)),
    );
    if root_chords {
        rendered.extend(render_reasoning_footer(width, theme));
    } else {
        rendered.push(vec![styled(
            &truncate_plain("╰─", width as usize),
            theme.muted,
        )]);
    }
    rendered
}

fn fit_reasoning_header(
    phase: &str,
    marker: &str,
    elapsed: &str,
    waiting: bool,
    width: u16,
) -> String {
    let full = format!("╭─ {marker} {phase} · {elapsed}");
    let shorter = if waiting {
        format!("╭─ · Waiting · {elapsed}")
    } else {
        format!("╭─ {marker} · {elapsed}")
    };
    let shortest = format!("╭─ {marker} {elapsed}");
    [full.as_str(), shorter.as_str(), shortest.as_str(), marker]
        .into_iter()
        .find(|candidate| str_width(candidate) <= width)
        .map(str::to_owned)
        .unwrap_or_else(|| truncate_plain(&full, width as usize))
}

fn render_folded_reasoning(
    phase: &str,
    marker: &str,
    elapsed: &str,
    width: u16,
    theme: &Theme,
) -> Vec<Row> {
    let full = format!("{marker} {phase} · {elapsed} · Ctrl+R show details · Esc stop");
    let compact = format!("{marker} {phase} · {elapsed} · Ctrl+R show · Esc stop");
    let concise = format!("{marker} {elapsed} · Ctrl+R show · Esc stop");
    for candidate in [&full, &compact, &concise] {
        if str_width(candidate) <= width {
            return vec![vec![styled(candidate, theme.muted)]];
        }
    }

    let chord = format!("{marker} {elapsed} · Ctrl+R show");
    let short_chord = format!("{marker} {elapsed} · ^R show");
    let identity = format!("{marker} {elapsed}");
    let primary = if str_width(&chord) <= width {
        chord
    } else if str_width(&short_chord) <= width {
        short_chord
    } else {
        truncate_plain(&identity, width as usize)
    };
    let mut rendered = vec![vec![styled(&primary, theme.muted)]];
    if width >= str_width("  Esc stop") {
        rendered.push(vec![styled("  Esc stop", theme.muted)]);
    }
    rendered
}

fn render_reasoning_footer(width: u16, theme: &Theme) -> Vec<Row> {
    const FULL: &str = "╰─ Ctrl+R hide details · Esc stop";
    const COMPACT: &str = "╰─ Ctrl+R hide · Esc stop";
    const CONCISE: &str = "╰─ ^R hide · Esc stop";
    for candidate in [FULL, COMPACT, CONCISE] {
        if str_width(candidate) <= width {
            return vec![vec![styled(candidate, theme.muted)]];
        }
    }

    let mut rendered = Vec::new();
    let primary = ["Ctrl+R hide", "^R hide"]
        .into_iter()
        .find(|text| str_width(text) + str_width("│ ") <= width);
    if let Some(primary) = primary {
        rendered.push(railed_reasoning_text(primary, width, theme.muted, theme));
    }
    if str_width("Esc stop") + str_width("│ ") <= width {
        rendered.push(railed_reasoning_text("Esc stop", width, theme.muted, theme));
    }
    rendered.push(vec![styled(
        &truncate_plain("╰─", width as usize),
        theme.muted,
    )]);
    rendered
}

fn railed_reasoning_text(text: &str, width: u16, color: Color, theme: &Theme) -> Row {
    railed_reasoning_spans(&[styled(text, color)], width, theme)
}

fn railed_reasoning_spans(spans: &[Span], width: u16, theme: &Theme) -> Row {
    let mut row = vec![styled("│ ", theme.muted)];
    row.extend_from_slice(spans);
    truncate_middle_spans(&row, width as usize)
}

fn render_thought_receipt(elapsed: Duration, width: u16, theme: &Theme) -> Vec<Row> {
    rows(themed_wrapped(
        &format!("▸ thought for {}", format_elapsed(elapsed)),
        width,
        theme.muted,
    ))
}

/// Columns a terminal block indents its body under the headline.
const TERMINAL_BLOCK_INDENT: u16 = 2;

/// Rows below the headline of a terminal block, hanging-indented so the block
/// reads as one unit rather than as a headline followed by loose prose.
fn terminal_block_body(text: &str, width: u16, color: Color) -> Vec<Row> {
    let inner = width.saturating_sub(TERMINAL_BLOCK_INDENT).max(1);
    // The prefix is derived from the same constant the wrap width subtracts.
    // A literal `"  "` beside a constant is two places to change: halving the
    // constant alone left rows two columns wider than they were wrapped for,
    // which is the wrap-pending final column the sweep exists to catch.
    let indent = " ".repeat(TERMINAL_BLOCK_INDENT as usize);
    wrap_text(text, inner)
        .into_iter()
        .map(|line| vec![styled(&format!("{indent}{line}"), color)])
        .collect()
}

/// The headline of a terminal block. Zen keeps its one-line grammar for the
/// cause — it truncates rather than wrapping — but never drops the recovery
/// row beneath it: a terminal event the user must act on is the one place
/// where sparseness would cost them the next step.
fn terminal_block_headline(text: &str, width: u16, color: Color, layout: UiLayout) -> Vec<Row> {
    if matches!(layout, UiLayout::Zen) {
        return vec![vec![styled(&truncate_plain(text, width as usize), color)]];
    }
    rows(themed_wrapped(text, width, color))
}

/// A prompt turn that stopped on a budget, rendered as a block stating the
/// dimension, what was spent, and how to continue.
///
/// Deliberately not [`Theme::error`]: nothing failed. `theme.prompt` is the
/// amber accent in every bundled palette and is the closest thing this palette
/// has to an attention register — a dedicated `warning` slot would be the
/// right fix, but it is a `pluto-tui` public-palette change and every bundled
/// theme asset would have to move with it.
fn render_budget_block(
    kind: BudgetKind,
    limit: u64,
    usage: &BudgetUsage,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<Row> {
    let compact = width < LLM_LIVE_COMPACT_WIDTH;
    let dimension = if compact {
        budget_dimension_compact(kind)
    } else {
        budget_dimension(kind)
    };
    let mut rendered = terminal_block_headline(
        &format!("■ STOPPED · {dimension}"),
        width,
        theme.prompt,
        layout,
    );
    // The numbers are the actionable half, and they are also the first thing a
    // narrow terminal turns into three wrapped rows of digits. Zen drops them
    // for its one-line grammar; a compact width drops them for legibility.
    if !compact && !matches!(layout, UiLayout::Zen) {
        rendered.extend(terminal_block_body(
            &budget_detail(kind, limit, usage),
            width,
            theme.muted,
        ));
    }
    let recovery = if compact {
        "↵ to continue"
    } else {
        "work so far is saved · ↵ send a follow-up to continue"
    };
    rendered.extend(terminal_block_body(recovery, width, theme.muted));
    rendered
}

/// Which budget ran out, in the words a reader recognises from configuration.
///
/// `NoProgress` is the exception and reads as a diagnosis rather than a
/// resource: nothing ran out, so calling it a "budget" would invite the user to
/// raise a limit that was not the problem.
fn budget_dimension(kind: BudgetKind) -> &'static str {
    match kind {
        BudgetKind::ModelRequests => "request budget",
        BudgetKind::ActiveTime => "time budget",
        BudgetKind::TotalTokens => "token budget",
        BudgetKind::NoProgress => "no progress",
    }
}

/// The same dimension where "budget" no longer fits beside it. `■ STOPPED ·
/// requests` is exactly 20 columns, the narrowest width the sweep renders.
fn budget_dimension_compact(kind: BudgetKind) -> &'static str {
    match kind {
        BudgetKind::ModelRequests => "requests",
        BudgetKind::ActiveTime => "time",
        BudgetKind::TotalTokens => "tokens",
        BudgetKind::NoProgress => "no progress",
    }
}

/// What was spent against the limit. For model requests the calls-per-request
/// ratio is the actionable part: a turn that batched well and still ran out
/// needs a larger limit, while one that spent a request per call serialized
/// work that could have been batched, and raising the limit buys more of the
/// same.
fn budget_detail(kind: BudgetKind, limit: u64, usage: &BudgetUsage) -> String {
    match kind {
        BudgetKind::ModelRequests => format!(
            "reached {limit} model requests after {} tool calls ({:.1} per request)",
            usage.tool_calls,
            usage.calls_per_model_request()
        ),
        BudgetKind::ActiveTime => format!(
            "reached {} of active time after {} model requests and {} tool calls",
            format_whole_seconds(limit),
            usage.model_requests,
            usage.tool_calls
        ),
        BudgetKind::TotalTokens => format!(
            "reached {limit} tokens after {} model requests ({} in, {} out)",
            usage.model_requests, usage.reported_input_tokens, usage.reported_output_tokens
        ),
        // Says what the run *did*, not what it exhausted. The limit is a count
        // of repetitions, so naming it without naming the repetition would read
        // as an arbitrary cap to raise.
        BudgetKind::NoProgress => format!(
            "{limit} model requests in a row without a new successful tool call, \
             after {} tool calls",
            usage.tool_calls
        ),
    }
}

/// A faulted turn, rendered as a block that names the recovery affordance.
///
/// The engine's rule is `Faulted + Prompt -> AwaitingLlm` (see the
/// `AgentState::Faulted` doc in `pluto-engine`), so the session is recoverable
/// and the saved history is still there. `✗ {message}` alone stated the cause
/// and left the user unable to tell a recoverable fault from a dead session.
fn render_fault_block(message: &str, width: u16, theme: &Theme, layout: UiLayout) -> Vec<Row> {
    let compact = width < LLM_LIVE_COMPACT_WIDTH;
    let mut rendered = if compact {
        let mut headline = rows(themed_wrapped("✗ FAULTED", width, theme.error));
        headline.extend(terminal_block_body(message, width, theme.muted));
        headline
    } else {
        terminal_block_headline(
            &format!("✗ FAULTED · {message}"),
            width,
            theme.error,
            layout,
        )
    };
    if !compact && !matches!(layout, UiLayout::Zen) {
        rendered.extend(terminal_block_body(
            "partial output above is saved",
            width,
            theme.muted,
        ));
    }
    let recovery = if compact {
        "↵ send to resume"
    } else {
        "↵ send a follow-up to resume from saved history"
    };
    rendered.extend(terminal_block_body(recovery, width, theme.muted));
    rendered
}

/// Render a reasoning block the user asked to see in full: the whole thought
/// from its beginning, under a header that ties it back to the window above.
fn render_expanded_reasoning(text: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let mut rendered = rows(themed_wrapped("↳ thinking — full text", width, theme.muted));
    rendered.extend(
        reasoning_markdown_rows(text, reasoning_body_width(width), theme)
            .iter()
            .map(|row| {
                let mut spans = vec![styled("  ", theme.reasoning)];
                spans.extend_from_slice(row);
                truncate_middle_spans(&spans, width as usize)
            }),
    );
    rendered
}

/// Lift single-span lines into rows. Most transcript content is one styled run
/// per line; only markdown mixes styles within a row.
fn rows(spans: Vec<Span>) -> Vec<Row> {
    spans.into_iter().map(|span| vec![span]).collect()
}

/// Columns available to a tool body, which is indented two columns.
fn body_width(width: u16) -> u16 {
    width.saturating_sub(2).max(1)
}

/// Renders live or simple (non-collapsible) content with no experiment
/// enabled. Production renders through `render_item_with_policy`; this wrapper
/// keeps the compact unit-test API.
#[cfg(test)]
pub(crate) fn render_item(
    item: &LiveContent,
    width: u16,
    tick: usize,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<Row> {
    render_item_with_policy(
        item,
        width,
        tick,
        LiveRenderLiveness::new(
            crate::ui::screen::turn::TurnState::elapsed_for_tick(tick),
            Some(Duration::ZERO),
        ),
        theme,
        layout,
        &ChildIndex::default(),
    )
}

/// Render a live block with the resolved render policy and deterministic live
/// elapsed time supplied by `Screen`. Keeping the old `render_item` wrapper
/// preserves the compact unit-test API while production views pass the actual
/// experiment gate and phase-relative clock.
pub(crate) fn render_item_with_policy(
    item: &LiveContent,
    width: u16,
    tick: usize,
    liveness: LiveRenderLiveness,
    theme: &Theme,
    layout: UiLayout,
    children: &ChildIndex,
) -> Vec<Row> {
    render_item_with_policy_mode(
        item,
        width,
        tick,
        theme,
        LiveRenderOptions::new(liveness, layout, true, children),
    )
}

/// Render a child's live block. The root's chords act on the root, so the
/// child's rows MUST NOT advertise them.
pub(crate) fn render_child_live_item(
    item: &LiveContent,
    width: u16,
    tick: usize,
    liveness: LiveRenderLiveness,
    theme: &Theme,
    layout: UiLayout,
    children: &ChildIndex,
) -> Vec<Row> {
    render_item_with_policy_mode(
        item,
        width,
        tick,
        theme,
        LiveRenderOptions {
            root_chords: false,
            ..LiveRenderOptions::new(liveness, layout, true, children)
        },
    )
}

/// Render live detail for the activity rail while the state band owns the
/// model/provider wait. Tool rows and receipts remain unchanged; only the
/// rail's fallback "waiting for model" row is suppressed so the same provider
/// wait is not announced twice.
pub(crate) fn render_item_with_policy_for_activity_rail(
    item: &LiveContent,
    width: u16,
    tick: usize,
    liveness: LiveRenderLiveness,
    theme: &Theme,
    layout: UiLayout,
    children: &ChildIndex,
) -> Vec<Row> {
    render_item_with_policy_mode(
        item,
        width,
        tick,
        theme,
        LiveRenderOptions::new(liveness, layout, false, children),
    )
}

#[derive(Debug, Clone, Copy)]
struct LiveRenderOptions<'a> {
    liveness: LiveRenderLiveness,
    layout: UiLayout,
    show_model_wait: bool,
    /// Whether hints may name the root's `Esc` and `Ctrl+R` chords.
    root_chords: bool,
    /// The child facts this block's rows need. A borrow, so these options stay
    /// `Copy`: a live block reads the session's current index, and a cemented
    /// one reads the subset frozen onto it.
    children: &'a ChildIndex,
}

impl<'a> LiveRenderOptions<'a> {
    fn new(
        liveness: LiveRenderLiveness,
        layout: UiLayout,
        show_model_wait: bool,
        children: &'a ChildIndex,
    ) -> Self {
        Self {
            liveness,
            layout,
            show_model_wait,
            root_chords: true,
            children,
        }
    }
}

fn render_item_with_policy_mode(
    item: &LiveContent,
    width: u16,
    tick: usize,
    theme: &Theme,
    options: LiveRenderOptions<'_>,
) -> Vec<Row> {
    let LiveRenderOptions {
        liveness,
        layout,
        show_model_wait,
        root_chords,
        children,
    } = options;
    match item {
        // Session records are cement-only. Keeping them out of the live
        // renderer makes that invariant explicit.
        LiveContent::SessionHeader { .. }
        | LiveContent::SessionUpdate { .. }
        | LiveContent::ChildAttachment { .. }
        | LiveContent::ChildOutcome { .. } => Vec::new(),
        LiveContent::Empty => Vec::new(),
        // This is a distinct lifecycle signal, not a model spinner; render it
        // directly so a quiet request cannot replace it with model-wait copy.
        LiveContent::WaitingChildren => render_waiting_children(width, theme),
        LiveContent::Spinner { label, .. }
            if show_model_wait
                && label != "Cancelling"
                && model_is_quiet(liveness.model_update_age, liveness.phase_elapsed) =>
        {
            rows(themed_wrapped(
                &format!(
                    "· Waiting for model · {}",
                    model_wait_label(
                        model_wait_age(liveness.model_update_age, liveness.phase_elapsed),
                        root_chords
                    )
                ),
                width,
                theme.muted,
            ))
        }
        LiveContent::Spinner {
            label: _,
            detail: Some(_),
        } => render_connecting(liveness.phase_elapsed, width, theme, layout, root_chords),
        LiveContent::Spinner { label, .. } => {
            // Zen deliberately keeps the wait label still. A tick redraw of a
            // single line is conspicuous in its sparse layout, especially on
            // terminals that do not honor synchronized updates.
            let marker = if matches!(layout, UiLayout::Zen) {
                "·"
            } else {
                SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
            };
            rows(themed_wrapped(
                &format!("{marker} {label}…"),
                width,
                theme.assistant,
            ))
        }
        LiveContent::ToolCallPreparation(preparing) => {
            render_tool_call_preparation(preparing, width, tick, theme, options)
        }
        // Markdown arrives as semantic rows of styled spans, themed and wrapped
        // in one pass (`ui::markdown`) — not as opaque pre-styled ANSI.
        LiveContent::Markdown(source) => markdown::render(source, width, theme),
        LiveContent::Reasoning(reasoning) if matches!(layout, UiLayout::Zen) => reasoning
            .headline()
            .map(|headline| {
                let line = truncate_plain(&format!("∴ {headline}"), width as usize);
                vec![vec![styled(&line, theme.reasoning)]]
            })
            .unwrap_or_else(|| rows(themed_wrapped("· Thinking…", width, theme.assistant))),
        LiveContent::Reasoning(reasoning) => {
            render_phased_reasoning(reasoning, width, tick, liveness, theme, root_chords)
        }
        LiveContent::ThoughtReceipt { .. } if matches!(layout, UiLayout::Zen) => Vec::new(),
        LiveContent::ThoughtReceipt { elapsed, .. } => {
            render_thought_receipt(*elapsed, width, theme)
        }
        LiveContent::Activity(activity) => {
            render_activity_live(activity, width, tick, theme, options)
        }
        LiveContent::ActivityReceipt(activity) => {
            render_activity_receipt(activity, width, theme, children)
        }
        LiveContent::ActivityExpanded(activity) => {
            render_activity_expanded(activity, width, theme, children)
        }
        // Expanded on request, so it renders in both layouts — same override
        // `ToolExpanded` makes.
        LiveContent::ReasoningExpanded(text) => render_expanded_reasoning(text, width, theme),
        LiveContent::ToolComplete { .. } => unreachable!("tools render via render_tool"),
        LiveContent::ToolExpanded { .. } => {
            unreachable!("expanded tools render via render_expanded_tool")
        }
        // A group is assembled at cement time from a batch that has fully
        // settled, so it is never live.
        LiveContent::ToolGroup { .. } => unreachable!("groups render via render_group"),
        LiveContent::ToolGroupExpanded { .. } => {
            unreachable!("expanded groups render via render_expanded_group")
        }
        LiveContent::Error(message) => render_fault_block(message, width, theme, layout),
        LiveContent::BudgetExhausted { kind, limit, usage } => {
            render_budget_block(*kind, *limit, usage, width, theme, layout)
        }
        LiveContent::ApprovalRejected { name, args } => {
            let command = serde_json::from_str::<serde_json::Value>(args)
                .ok()
                .and_then(|value| {
                    value
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| {
                    if args.is_empty() {
                        name.clone()
                    } else {
                        args.clone()
                    }
                });
            rows(themed_wrapped(
                &format!("Rejected: Running: {command}"),
                width,
                theme.assistant,
            ))
        }
        // A muted remark, so it reads as the system noting the turn said
        // nothing rather than as assistant content that faded out.
        LiveContent::Notice(message) => rows(themed_wrapped(message, width, theme.muted)),
        LiveContent::Echo(text) => render_echo(text, width, theme),
    }
}

fn render_waiting_children(width: u16, theme: &Theme) -> Vec<Row> {
    let width = width.max(1);
    let line = ["· Waiting for subagents", "· Waiting", "·"]
        .into_iter()
        .find(|line| str_width(line) <= width)
        .unwrap_or("·");
    rows(themed_wrapped(line, width, theme.status))
}

fn render_child_outcome(
    ordinal: u16,
    title: &str,
    follow_up: bool,
    status: pluto_engine::history::SubagentTerminalStatus,
    width: u16,
    theme: &Theme,
) -> Vec<Row> {
    use pluto_engine::history::SubagentTerminalStatus;
    let (marker, label, color) = match status {
        SubagentTerminalStatus::Completed => ("✓", "completed", theme.tool_result),
        SubagentTerminalStatus::Cancelled => ("⊘", "cancelled", theme.muted),
        SubagentTerminalStatus::Killed => ("✗", "stopped", theme.error),
        SubagentTerminalStatus::Failed => ("✗", "failed", theme.error),
        SubagentTerminalStatus::BudgetExhausted => ("■", "budget exhausted", theme.prompt),
    };
    let title = if title.trim().is_empty() {
        "Subagent"
    } else {
        title.trim()
    };
    let label = if follow_up {
        format!("follow-up {label}")
    } else {
        label.to_string()
    };
    rows(themed_wrapped(
        &format!("{marker} #{ordinal} {title} · {label}"),
        width,
        color,
    ))
}

/// Columns the echo marker and its hanging indent occupy.
const ECHO_INDENT: u16 = 2;

/// A cemented prompt: `❯ ` on the first row, every continuation row aligned
/// under it.
///
/// The marker is a row prefix rather than part of the wrapped *text*: inside
/// the text it survives only on row one, and a prompt that wraps would put
/// naked, flush-left rows directly above the reply, in the same ink,
/// indistinguishable from it. The prefix is what lets the block read as one
/// utterance rather than as a marked line followed by prose.
fn render_echo(text: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let body_width = width.saturating_sub(ECHO_INDENT).max(1);
    wrap_text(text, body_width)
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                // Weight on the mark alone, matching the composer: a bolded
                // separator is invisible, but the two surfaces should not
                // disagree about where the run ends.
                vec![
                    styled_bold(crate::ui::PROMPT_MARKER, theme.prompt),
                    styled(&format!(" {line}"), theme.prompt),
                ]
            } else {
                vec![styled(&format!("  {line}"), theme.prompt)]
            }
        })
        .collect()
}

fn activity_call_label(call: &ActivityCall, children: &ChildIndex) -> String {
    toolview::call_label(&call.name, &call.args, children)
}

fn is_subagent_result(name: &str) -> bool {
    toolview::KnownTool::parse(name) == Some(toolview::KnownTool::SubagentResult)
}

/// A rail row's label, split at the ink boundary rather than pre-joined.
///
/// The two halves answer different questions and are colored differently: the
/// lead says what happened and stays subdued, the target says to what and is the
/// part the reader scans for. Joining them into one `String` would make a whole
/// row take the outcome color; they are kept split so each half carries its own
/// ink.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityLabel {
    /// The verb alone — `Read`, `Ran`, `Explored` — which every surface renders
    /// bold, so weight marks the action and nothing else.
    verb: String,
    /// What qualifies the verb before the target: a group's count, and the
    /// separator. `" 3 calls · "`, `" $ "`, or a single space.
    qualifier: String,
    /// Empty when the call has no target to name.
    target: String,
}

impl ActivityLabel {
    /// The label with no target: a verb and its qualifier carry no separator.
    fn bare(lead: impl Into<String>) -> Self {
        Self::joined(lead, "", String::new())
    }

    /// Split `lead` at its verb, then join `target` with `separator`.
    ///
    /// The verb is the leading word, matching how `group_headline_spans` splits
    /// a cemented group headline — `Explored 3 calls` is one label but two
    /// weights, because the count is not part of what happened.
    fn joined(lead: impl Into<String>, separator: &str, target: String) -> Self {
        let lead = lead.into();
        let (verb, rest) = lead
            .split_once(' ')
            .map_or((lead.as_str(), ""), |(verb, rest)| (verb, rest));
        let mut qualifier = if rest.is_empty() {
            String::new()
        } else {
            format!(" {rest}")
        };
        if !target.is_empty() {
            qualifier.push_str(separator);
        }
        Self {
            verb: verb.to_owned(),
            qualifier,
            target,
        }
    }
}

/// The separator between a call's verb and its target. A shell command is
/// introduced by a prompt; everything else by a space.
fn activity_separator(class: &toolview::CallClass) -> &'static str {
    match class {
        toolview::CallClass::Shell { .. } => " $ ",
        toolview::CallClass::Explore { .. }
        | toolview::CallClass::Mutate { .. }
        | toolview::CallClass::TaskList { .. }
        | toolview::CallClass::Subagent { .. }
        | toolview::CallClass::Opaque { .. } => " ",
    }
}

fn activity_single_label(call: &ActivityCall, children: &ChildIndex) -> ActivityLabel {
    let target = activity_target(call, children);
    let class = toolview::call_class(&call.name);
    let lead = match class {
        toolview::CallClass::Opaque { .. } => call.name.clone(),
        _ => class.past().to_string(),
    };
    ActivityLabel::joined(lead, activity_separator(&class), target)
}

fn activity_phase_label(
    call: &ActivityCall,
    settled: bool,
    children: &ChildIndex,
) -> ActivityLabel {
    let target = activity_target(call, children);
    let class = toolview::call_class(&call.name);
    let verb = if settled {
        class.past()
    } else {
        class.present()
    };
    ActivityLabel::joined(verb, activity_separator(&class), target)
}

fn activity_progress_heading(activity: &ActivityState, waiting_for_model: bool) -> String {
    if waiting_for_model {
        "Waiting for model".to_string()
    } else {
        activity
            .heading
            .clone()
            .unwrap_or_else(|| "Working".to_string())
    }
}

fn render_activity_live(
    activity: &ActivityState,
    width: u16,
    tick: usize,
    theme: &Theme,
    options: LiveRenderOptions<'_>,
) -> Vec<Row> {
    let age = options
        .liveness
        .model_update_age
        .unwrap_or(options.liveness.phase_elapsed);
    render_activity_rail(
        activity,
        width,
        tick,
        theme,
        false,
        options.show_model_wait.then_some(ModelWait {
            age,
            root_chords: options.root_chords,
        }),
        options.children,
    )
}

/// How long the model has been quiet beside a live rail.
#[derive(Debug, Clone, Copy)]
struct ModelWait {
    age: Duration,
    root_chords: bool,
}

struct FoldedActivityRow<'a> {
    calls: &'a [ActivityCall],
}

fn fold_activity_calls<'a>(
    calls: &'a [ActivityCall],
    children: &ChildIndex,
    settled: bool,
) -> Vec<FoldedActivityRow<'a>> {
    let mut folded = Vec::new();
    let mut start = 0;
    while start < calls.len() {
        // A hidden call is not a row, so it can neither start a run nor be
        // absorbed into one. Skipping it here is what keeps the runs on either
        // side separate: this loop walks a contiguous window, and folding
        // across a hidden call would merge two runs that were never adjacent.
        if !activity_call_is_visible(&calls[start], children, settled) {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < calls.len()
            && activity_call_is_visible(&calls[end], children, settled)
            && can_join_activity_calls(&calls[start], &calls[end])
        {
            end += 1;
        }
        folded.push(FoldedActivityRow {
            calls: &calls[start..end],
        });
        start = end;
    }
    folded
}

fn activity_call_is_visible(call: &ActivityCall, children: &ChildIndex, settled: bool) -> bool {
    // Keep live progress cheap and complete; compact receipt suppression only
    // applies after a terminal child row has become the durable summary.
    if settled {
        call.is_compact_visible(children)
    } else {
        call.is_rail_visible() && !is_pending_subagent_result(call)
    }
}

fn is_pending_subagent_result(call: &ActivityCall) -> bool {
    call.status.is_none() && is_subagent_result(&call.name)
}

fn can_join_activity_calls(first: &ActivityCall, next: &ActivityCall) -> bool {
    if first.status != Some(ToolStatus::Ok) || next.status != Some(ToolStatus::Ok) {
        return false;
    }
    match toolview::call_class(&first.name) {
        toolview::CallClass::Explore { .. } => {
            matches!(
                toolview::call_class(&next.name),
                toolview::CallClass::Explore { .. }
            )
        }
        // Unknown and MCP tools have no semantic equivalence we can establish
        // from their names, so keep every call visible rather than presenting
        // a consequential operation as a successful aggregate.
        toolview::CallClass::Opaque { .. } => false,
        // A plan update never folds into a neighbour: the row exists so the
        // reader can see the list it left behind, and a fold shows a count.
        // A subagent call does not fold for the same reason — the ordinal it
        // names is the user's handle on that child, and a count hides it.
        toolview::CallClass::Mutate { .. }
        | toolview::CallClass::Shell { .. }
        | toolview::CallClass::TaskList { .. }
        | toolview::CallClass::Subagent { .. } => false,
    }
}

/// A folded row is complete by construction — `can_join_activity_calls` only
/// joins calls that already returned `Ok` — so its label is past tense on the
/// live rail too. Present tense there paired a `✓` marker with a claim that the
/// work was still happening.
fn activity_group_label(row: &FoldedActivityRow<'_>, children: &ChildIndex) -> ActivityLabel {
    let first = &row.calls[0];
    let count = row.calls.len();
    let label = match toolview::call_class(&first.name) {
        toolview::CallClass::Explore { .. } => {
            let homogeneous = row.calls.iter().all(|call| call.name == first.name);
            if homogeneous {
                toolview::group_headline(&first.name, count, false)
            } else {
                format!("Explored {count} calls")
            }
        }
        toolview::CallClass::Opaque { past, .. } => format!("{past} {} × {count}", first.name),
        toolview::CallClass::Mutate { past, .. }
        | toolview::CallClass::Shell { past, .. }
        | toolview::CallClass::TaskList { past, .. }
        | toolview::CallClass::Subagent { past, .. } => {
            format!("{past} {count} calls")
        }
    };
    let targets = row
        .calls
        .iter()
        .map(|call| activity_target(call, children))
        .filter(|target| !target.is_empty())
        .take(3)
        .collect::<Vec<_>>();
    if targets.is_empty() {
        ActivityLabel::bare(label)
    } else {
        let hidden = count.saturating_sub(targets.len());
        let target_list = if hidden == 0 {
            targets.join(", ")
        } else {
            format!("{}, +{hidden}", targets.join(", "))
        };
        ActivityLabel::joined(label, " · ", target_list)
    }
}

fn activity_target(call: &ActivityCall, children: &ChildIndex) -> String {
    toolview::compact_call_target_with_output(&call.name, &call.args, &call.output, children)
        .activity_text_in(call.workspace_root.as_deref())
}

/// The span run for one rail row: marker, then verb, then target.
///
/// Three inks, and each one answers a different question. The marker carries the
/// outcome color alone — green tick, red cross, muted circle, violet spinner —
/// so scanning the rail for the failed row works on glyph and color together.
/// The verb stays subdued; the target is the part the eye is actually looking
/// for, so it is the lit one. This is the shape the successful shell row had
/// first, and every other row read as a solid block of outcome color until it
/// was generalized.
///
/// Syntax highlighting the target is deliberately confined to a successful
/// shell call: a cancelled or failed row is muted or red precisely so it reads
/// differently, and a fully-lit command would undo that.
fn activity_row_spans(
    row: &FoldedActivityRow<'_>,
    settled: bool,
    tick: usize,
    theme: &Theme,
    children: &ChildIndex,
) -> Vec<Span> {
    let (marker, color, label) = activity_row(row, settled, tick, theme, children);
    let mut spans = vec![
        styled(&format!("{marker} "), color),
        styled_bold(&label.verb, theme.status),
    ];
    if !label.qualifier.is_empty() {
        // Muted, like the count in a cemented group headline: a qualifier
        // narrows the verb, it does not name what the call touched.
        spans.push(styled(&label.qualifier, theme.muted));
    }
    if !label.target.is_empty() {
        if is_highlightable_shell(row) {
            spans.extend(highlighted_command(&label.target, theme));
        } else {
            // Bold, like a cemented headline's basename: the target is what the
            // eye is looking for on either surface.
            spans.push(styled_bold(&label.target, theme.assistant));
        }
    }
    spans
}

/// Whether this row's target is a shell command worth handing to the
/// highlighter: one call, and one that succeeded.
fn is_highlightable_shell(row: &FoldedActivityRow<'_>) -> bool {
    let [call] = row.calls else { return false };
    call.status == Some(ToolStatus::Ok)
        && matches!(
            toolview::call_class(&call.name),
            toolview::CallClass::Shell { .. }
        )
}

/// Distinct commands memoized before the cache is dropped wholesale. The live
/// rail shows at most [`MAX_LIVE_ACTIVITY_ROWS`], so this holds many turns'
/// worth; the bound exists to stop a long session growing it without limit.
const HIGHLIGHT_CACHE_LIMIT: usize = 64;

/// Highlighted command spans and the theme they were inked for.
#[derive(Debug)]
struct CommandHighlights {
    theme: Option<Theme>,
    spans: HashMap<String, Vec<Row>>,
}

thread_local! {
    /// Memo for [`highlighted_command`], keyed by command and scoped to one
    /// theme. `markdown::highlight_code` re-parses six scope selectors and
    /// rebuilds a `Highlighter` on every call — measured at ~10x the cost of
    /// the entire compact-activity render when run per row per frame — and the
    /// rail re-renders the same handful of commands on every tick.
    ///
    /// Keyed render-side rather than stored on `ActivityCall` because the spans
    /// are theme-dependent: caching them in the model would survive a theme
    /// switch and leave cemented rows inked for the previous theme.
    static COMMAND_HIGHLIGHTS: RefCell<CommandHighlights> = RefCell::new(CommandHighlights {
        theme: None,
        spans: HashMap::new(),
    });
}

/// Ink a shell command with the same highlighter fenced code blocks use, so a
/// command reads identically in the rail and in the expansion — one row per
/// source line, memoized because both surfaces re-render every frame.
fn highlighted_command_rows(command: &str, theme: &Theme) -> Vec<Row> {
    COMMAND_HIGHLIGHTS.with(|cache| {
        let cache = &mut *cache.borrow_mut();
        if cache.theme.as_ref() != Some(theme) {
            cache.spans.clear();
            cache.theme = Some(theme.clone());
        }
        if let Some(cached) = cache.spans.get(command) {
            return cached.clone();
        }
        let highlighted = markdown::highlight_code(command, Some("bash"), theme);
        if cache.spans.len() >= HIGHLIGHT_CACHE_LIMIT {
            cache.spans.clear();
        }
        cache.spans.insert(command.to_owned(), highlighted.clone());
        highlighted
    })
}

/// The rail's single-row form. The command is flattened first: `shell_summary`
/// can retain a short quoted body containing a newline, and a rail row is one
/// row.
fn highlighted_command(command: &str, theme: &Theme) -> Vec<Span> {
    let single_line = command.replace(['\n', '\r'], " ");
    let mut highlighted = highlighted_command_rows(&single_line, theme);
    if highlighted.len() == 1 {
        return highlighted.remove(0);
    }
    // A multi-row highlight would break the one-row invariant; fall back to the
    // row's own ink rather than silently dropping the rest of the command.
    vec![styled(&single_line, theme.tool_call)]
}

fn activity_row(
    row: &FoldedActivityRow<'_>,
    settled: bool,
    tick: usize,
    theme: &Theme,
    children: &ChildIndex,
) -> (&'static str, Color, ActivityLabel) {
    if row.calls.len() > 1 {
        return ("✓", theme.tool_result, activity_group_label(row, children));
    }
    let call = &row.calls[0];
    match call.status {
        Some(ToolStatus::Ok) => (
            "✓",
            theme.tool_result,
            activity_single_label(call, children),
        ),
        Some(ToolStatus::Err) => ("✗", theme.error, activity_single_label(call, children)),
        Some(ToolStatus::Cancelled) => ("⊘", theme.muted, activity_single_label(call, children)),
        None if settled => ("•", theme.muted, activity_single_label(call, children)),
        None => (
            SPINNER_FRAMES[tick % SPINNER_FRAMES.len()],
            theme.tool_call,
            activity_phase_label(call, false, children),
        ),
    }
}

/// The volatile row shown while no tool is in flight.
///
/// `ActivityState` keeps two headlines and they answer different questions:
/// `heading` is the *first* complete sentence, pinned for the whole segment,
/// while `reasoning.headline()` is overwritten by each new sentence and so is
/// the *latest*. The header takes the pin and this row takes the latest, which
/// is the stable-header/volatile-now split the rail was designed around.
///
/// It also makes a *fresh* row informative rather than merely animated. The
/// caller switches to a static, elapsed wait once the provider has been quiet;
/// before that threshold, a spinner is acceptable because another event may be
/// imminent. When there is no sentence to show, the label states the one thing
/// that is true in every fresh branch — that the turn is waiting on the model
/// — rather than asserting "thinking", which cannot be established here.
fn activity_now_label(activity: &ActivityState) -> String {
    match activity.reasoning.headline() {
        Some(latest) if Some(latest) != activity.heading.as_deref() => latest.to_owned(),
        _ => "Waiting for the model…".to_owned(),
    }
}

fn model_wait_label(wait_age: Duration, root_chords: bool) -> String {
    let label = format!("no model update for {}", format_elapsed(wait_age));
    if root_chords {
        format!("{label} · esc cancels")
    } else {
        label
    }
}

/// The only time source a transcript renderer may use to characterize model
/// liveness. A missing provider update means the request has not produced a
/// text or reasoning chunk yet, so the phase elapsed time is the honest
/// fallback; terminal repaint ticks and completed tools never reset it.
fn model_wait_age(model_update_age: Option<Duration>, elapsed: Duration) -> Duration {
    model_update_age.unwrap_or(elapsed)
}

fn model_is_quiet(model_update_age: Option<Duration>, elapsed: Duration) -> bool {
    model_wait_age(model_update_age, elapsed) >= MODEL_UPDATE_QUIET_AFTER
}

/// Render a file-mutation request while the provider is still streaming its
/// hidden arguments. This is deliberately distinct from a running tool row:
/// no file has been written and no approval or execution has happened yet.
fn render_tool_call_preparation(
    preparing: &PreparingCall,
    width: u16,
    tick: usize,
    theme: &Theme,
    options: LiveRenderOptions<'_>,
) -> Vec<Row> {
    let LiveRenderOptions {
        liveness,
        layout,
        show_model_wait,
        root_chords,
        children: _,
    } = options;
    let quiet =
        show_model_wait && model_is_quiet(liveness.model_update_age, liveness.phase_elapsed);
    let (marker, text) = if quiet {
        let age = model_wait_age(liveness.model_update_age, liveness.phase_elapsed);
        (
            "·",
            format!(
                "{} · {}",
                tool_call_preparation_label(preparing),
                model_wait_label(age, root_chords)
            ),
        )
    } else {
        let marker = if matches!(layout, UiLayout::Zen) {
            "·"
        } else {
            SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
        };
        (marker, tool_call_preparation_progress(preparing, tick))
    };
    rows(themed_wrapped(
        &format!("{marker} {text}"),
        width,
        theme.muted,
    ))
}

/// `Preparing edit` — the resting description, with no volatile numbers.
///
/// The quiet-wait row uses this alone: once the provider has gone silent, a
/// byte count that has stopped moving and an elapsed time that has not is a
/// confusing pair, and the wait label is the useful fact.
fn tool_call_preparation_label(preparing: &PreparingCall) -> &'static str {
    match preparing.class {
        ToolCallPreparation::FileMutation => toolview::preparation_label(&preparing.tool),
    }
}

/// `Preparing edit · 1.7 KB · 10s` — the live form.
///
/// The size segment is dropped when nothing has arrived rather than rendered
/// as `0 B`: a provider that streams the name before any argument fragment
/// would otherwise show a meter that reads as stalled from its first frame.
fn tool_call_preparation_progress(preparing: &PreparingCall, tick: usize) -> String {
    let mut text = tool_call_preparation_label(preparing).to_string();
    if preparing.args_bytes > 0 {
        text.push_str(" · ");
        text.push_str(&format_arg_size(preparing.args_bytes));
    }
    text.push_str(" · ");
    text.push_str(&format_elapsed(preparing.elapsed(tick)));
    text
}

/// Size of a streaming tool argument, at one decimal place.
///
/// Decimal units, not binary: the label says `KB`, so 1000 is the divisor that
/// makes it true. This is a progress meter for a payload nobody measures to the
/// byte, and a wrong-by-2.4% `KiB` mislabelled `KB` is worse than either.
fn format_arg_size(bytes: usize) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    let bytes = bytes as f64;
    if bytes < KB {
        format!("{bytes:.0} B")
    } else if bytes < MB {
        format!("{:.1} KB", bytes / KB)
    } else {
        format!("{:.1} MB", bytes / MB)
    }
}

fn render_activity_rail(
    activity: &ActivityState,
    width: u16,
    tick: usize,
    theme: &Theme,
    settled: bool,
    model_wait: Option<ModelWait>,
    children: &ChildIndex,
) -> Vec<Row> {
    let visible_call_count = activity
        .calls
        .iter()
        .filter(|call| activity_call_is_visible(call, children, settled))
        .count();
    // A tool may run for a long time without a provider update, which is
    // expected: its own animated row is the liveness signal. The quiet model
    // state applies only once every known tool call has settled and the next
    // observable thing must be a model event.
    let quiet_wait_label = (!settled && activity.calls.iter().all(|call| call.status.is_some()))
        .then(|| {
            model_wait
                .filter(|wait| wait.age >= MODEL_UPDATE_QUIET_AFTER)
                .map(|wait| model_wait_label(wait.age, wait.root_chords))
        })
        .flatten();
    let waiting_for_model = quiet_wait_label.is_some();

    if activity.calls.is_empty() {
        // A named file tool may be sending a large, hidden content argument.
        // Keep this phase in the rail beside any preceding reasoning without
        // calling it "Writing" before the real `ToolStarted` event.
        if let Some(preparing) = activity.preparing.as_ref() {
            let (marker, text) = if let Some(wait_label) = quiet_wait_label.as_deref() {
                (
                    "·",
                    format!("{} · {wait_label}", tool_call_preparation_label(preparing)),
                )
            } else {
                (
                    SPINNER_FRAMES[tick % SPINNER_FRAMES.len()],
                    tool_call_preparation_progress(preparing, tick),
                )
            };
            return vec![vec![styled(
                &truncate_middle(&format!("{marker} {text}"), width as usize),
                theme.muted,
            )]];
        }
        // The heading is pinned and no call row exists yet, so this row is the
        // only thing on screen between the first complete reasoning sentence
        // and the first dispatched tool — a window that spans the rest of the
        // thought plus the provider's tail. A static marker there renders an
        // identical frame every tick and reads as a hung UI, so the marker is
        // the liveness signal. Settled receipts keep the resting shape.
        if let Some(wait_label) = quiet_wait_label.as_deref() {
            return vec![vec![styled(
                &truncate_middle(
                    &format!("· Waiting for model · {wait_label}"),
                    width as usize,
                ),
                theme.muted,
            )]];
        }
        let marker = match (settled, activity.heading.is_some()) {
            (true, true) => REASONING_FRAMES[0],
            (true, false) => "·",
            (false, true) => {
                REASONING_FRAMES[(tick / REASONING_FRAME_TICKS) % REASONING_FRAMES.len()]
            }
            (false, false) => SPINNER_FRAMES[tick % SPINNER_FRAMES.len()],
        };
        let color = if activity.heading.is_some() {
            theme.reasoning
        } else {
            theme.assistant
        };
        return vec![vec![styled(
            &truncate_middle(
                &format!("{marker} {}", activity_progress_heading(activity, false)),
                width as usize,
            ),
            color,
        )]];
    }

    let report_lookup_only_live_work = !settled
        && activity.calls.iter().any(is_pending_subagent_result)
        && activity.calls.iter().all(|call| {
            call.status.is_some() || !activity_call_is_visible(call, children, settled)
        });
    if visible_call_count == 0 && report_lookup_only_live_work {
        return vec![vec![styled(
            &truncate_middle(
                &format!("{} Working", SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]),
                width as usize,
            ),
            theme.tool_call,
        )]];
    }

    // Every call in this segment is hidden, so there are no rows to frame. A
    // `╭─ ╰─` around nothing is not an acceptable rendering; the reasoning
    // heading, if there is one, still stands on its own.
    if visible_call_count == 0 {
        return activity.heading.as_ref().map_or_else(Vec::new, |heading| {
            vec![vec![styled(
                &truncate_middle(&format!("∴ {heading}"), width as usize),
                theme.reasoning,
            )]]
        });
    }

    let folded = fold_activity_calls(&activity.calls, children, settled);
    // While live, every call gets a row: the rail is the only feedback there
    // is, and hiding an edit or a failure until the segment settles would leave
    // a long turn silent about exactly the events that matter most. Once
    // settled they render below in full, so a row here would repeat them.
    //
    // The fold runs over the *whole* chronology first and promoted rows are
    // dropped afterwards, so a promoted call still separates the runs on either
    // side of it. Filtering before folding would let two reads either side of a
    // failed read collapse into one row and claim an adjacency that never held.
    let rows: Vec<&FoldedActivityRow<'_>> = folded
        .iter()
        .filter(|row| !(settled && row.calls.iter().all(is_promoted_call)))
        .collect();
    if rows.is_empty() {
        // The count and heading still frame the promoted rows that follow, but
        // a box drawn around no rows reads as a rendering fault.
        return vec![vec![styled(
            &truncate_middle(
                &format!(
                    "∴ {} · {}",
                    activity_progress_heading(activity, false),
                    tool_count_label(visible_call_count)
                ),
                width as usize,
            ),
            theme.muted,
        )]];
    }
    let hidden_rows = rows.len().saturating_sub(MAX_LIVE_ACTIVITY_ROWS);
    let hidden_calls = rows
        .iter()
        .take(hidden_rows)
        .map(|row| row.calls.len())
        .sum::<usize>();
    let heading = format!(
        "╭─ {} · {}",
        activity_progress_heading(activity, waiting_for_model),
        tool_count_label(visible_call_count)
    );
    let mut rendered = vec![vec![styled(
        &truncate_middle(&heading, width as usize),
        theme.muted,
    )]];
    if hidden_calls > 0 {
        rendered.push(railed_activity_row(
            &format!("… +{hidden_calls} earlier calls"),
            width,
            theme.muted,
        ));
    }
    for row in rows.iter().skip(hidden_rows) {
        rendered.push(railed_activity_spans(
            activity_row_spans(row, settled, tick, theme, children),
            width,
            theme,
        ));
    }
    if report_lookup_only_live_work {
        rendered.push(railed_activity_row(
            &format!("{} Working", SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]),
            width,
            theme.tool_call,
        ));
    }
    if model_wait.is_some() && !settled && activity.calls.iter().all(|call| call.status.is_some()) {
        let (marker, label, color) = if let Some(wait_label) = quiet_wait_label.as_deref() {
            ("·", wait_label.to_owned(), theme.muted)
        } else {
            (
                SPINNER_FRAMES[tick % SPINNER_FRAMES.len()],
                activity_now_label(activity),
                theme.assistant,
            )
        };
        rendered.push(railed_activity_row(
            &format!("{marker} {label}"),
            width,
            color,
        ));
    }
    rendered.push(vec![styled(
        &truncate_middle("╰─", width as usize),
        theme.muted,
    )]);
    rendered
}

/// Rail a multi-ink row. The gutter is measured inside the width budget, so an
/// elided command still ends at the same column as every other row.
fn railed_activity_spans(spans: Vec<Span>, width: u16, theme: &Theme) -> Row {
    let mut row = vec![styled("│ ", theme.muted)];
    row.extend(spans);
    truncate_middle_spans(&row, width as usize)
}

fn railed_activity_row(text: &str, width: u16, color: Color) -> Row {
    vec![styled(
        &truncate_middle(&format!("│ {text}"), width as usize),
        color,
    )]
}

fn tool_count_label(count: usize) -> String {
    format!("{count} {}", if count == 1 { "tool" } else { "tools" })
}

fn render_activity_receipt(
    activity: &ActivityState,
    width: u16,
    theme: &Theme,
    children: &ChildIndex,
) -> Vec<Row> {
    let promoted: Vec<&ActivityCall> = activity
        .calls
        .iter()
        .filter(|call| activity_call_is_visible(call, children, true) && is_promoted_call(call))
        .collect();
    let visible_call_count = activity
        .calls
        .iter()
        .filter(|call| activity_call_is_visible(call, children, true))
        .count();
    let lone_call = visible_call_count == 1 && activity.heading.is_none();
    // A heading is part of the receipt once reasoning has established it, even
    // when the turn made only one call. Legacy/no-heading one-call receipts
    // retain their bare row so native scrollback and reflow stay unchanged.
    if lone_call && promoted.is_empty() {
        let folded = fold_activity_calls(&activity.calls, children, true);
        if let [row] = folded.as_slice() {
            let spans = activity_row_spans(row, true, 0, theme, children);
            return vec![truncate_middle_spans(&spans, width as usize)];
        }
    }
    // A turn that did one thing and promoted it is fully described by that
    // block; a receipt above it would only restate a count of one.
    let mut rendered = if lone_call && promoted.len() == 1 {
        Vec::new()
    } else {
        render_activity_rail(activity, width, 0, theme, true, None, children)
    };
    // In segment order, below the receipt they belong to.
    for call in promoted {
        rendered.extend(render_promoted_call(call, width, theme, children));
    }
    rendered
}

/// One promoted call, rendered in full beneath the receipt it belongs to.
fn render_promoted_call(
    call: &ActivityCall,
    width: u16,
    theme: &Theme,
    children: &ChildIndex,
) -> Vec<Row> {
    match call.status {
        Some(ToolStatus::Ok) => {
            render_activity_edit(&call.name, &call.args, &call.output, width, theme)
        }
        Some(status) => render_activity_failure(call, status, width, theme, children),
        None => Vec::new(),
    }
}

fn render_activity_expanded(
    activity: &ActivityState,
    width: u16,
    theme: &Theme,
    children: &ChildIndex,
) -> Vec<Row> {
    let mut rendered = Vec::new();
    if !activity.reasoning.text().trim().is_empty() {
        rendered.extend(rows(themed_wrapped(
            "↳ reasoning — full text",
            width,
            theme.reasoning,
        )));
        rendered.extend(
            reasoning_markdown_rows(
                activity.reasoning.text(),
                reasoning_body_width(width),
                theme,
            )
            .into_iter()
            .map(|row| {
                let mut spans = vec![styled("  ", theme.reasoning)];
                spans.extend_from_slice(&row);
                truncate_middle_spans(&spans, width as usize)
            }),
        );
    }
    for call in &activity.calls {
        if !activity_call_is_visible(call, children, true) {
            continue;
        }
        // The expansion is where argv lives in full, so a shell call is inked
        // by the same highlighter the rail uses rather than shown as a raw
        // `bash({…})` payload. Nothing competes for colour here — the outcome
        // marker sits on the result line below — and the block renders once
        // per expansion rather than per row per frame.
        match toolview::shell_command(&call.name, &call.args) {
            Some(command) => {
                for (index, line) in highlighted_command_rows(&command, theme)
                    .into_iter()
                    .enumerate()
                {
                    let mut spans = vec![styled(
                        if index == 0 { "→ $ " } else { "    " },
                        theme.tool_call,
                    )];
                    spans.extend(line);
                    rendered.extend(wrap_styled(&spans, width));
                }
            }
            None => rendered.extend(rows(themed_wrapped(
                &format!("→ {}", activity_call_label(call, children)),
                width,
                theme.tool_call,
            ))),
        }
        let marker = match call.status {
            Some(ToolStatus::Ok) => "✓",
            Some(ToolStatus::Err) => "✗",
            Some(ToolStatus::Cancelled) => "⊘",
            None => "•",
        };
        rendered.extend(rows(themed_wrapped(
            &format!("  {marker} {}", call.output),
            width,
            theme.muted,
        )));
    }
    rendered
}

fn render_activity_edit(
    name: &str,
    args: &str,
    output: &str,
    width: u16,
    theme: &Theme,
) -> Vec<Row> {
    // No child index: only a mutation is promoted on success, and a subagent
    // call is not one.
    let view = tool_view(name, args, output, &ChildIndex::default());
    let headline = tool_headline_spans(&view, name, "✓", theme.tool_result, theme, false);
    let mut rendered = vec![truncate_middle_spans(&headline, width as usize)];
    // Show the diff when it fits the budget `tool_view` already sizes for a
    // mutation; fall back to the diffstat alone when it does not. `+66 -0` is
    // the whole story for a new file, but for a surgical `+2 -1` it says
    // nothing actionable, and those are the edits worth reading. The threshold
    // is the budget the verbose transcript already uses, so this reuses a
    // decision rather than inventing a second one.
    if view.is_truncated() {
        let hidden = view.hidden_lines();
        let hint = if hidden == 0 {
            "  … diff truncated · ctrl+o to expand".to_owned()
        } else {
            format!("  … +{hidden} lines · ctrl+o to expand")
        };
        rendered.extend(rows(themed_wrapped(&hint, width, theme.muted)));
    } else {
        rendered.extend(trim_trailing_blank_rows(view.rows(
            view.len(),
            body_width(width),
            theme,
        )));
    }
    rendered
}

/// `status` is passed rather than read from `call.status`, which is an
/// `Option` the caller has already matched to get here.
///
/// The headline is the same bounded one the rail uses, not the raw
/// `name(args)` payload: a denied `git commit` carries its whole message in
/// argv, and cementing that put ~30 lines of commit body into scrollback — the
/// exact shape compact activity exists to remove. Full argv stays in the
/// expansion; what belongs here is which call failed, and why.
fn render_activity_failure(
    call: &ActivityCall,
    status: ToolStatus,
    width: u16,
    theme: &Theme,
    children: &ChildIndex,
) -> Vec<Row> {
    let output = call.output.as_str();
    let (marker, color) = match status {
        ToolStatus::Err => ("✗", theme.error),
        ToolStatus::Cancelled => ("⊘", theme.muted),
        ToolStatus::Ok => ("✓", theme.tool_result),
    };
    // Inked like a rail row (see `activity_row_spans`): the marker carries the
    // outcome, the verb stays subdued, the target is the lit part.
    let label = activity_single_label(call, children);
    let mut headline = vec![
        styled(&format!("{marker} "), color),
        styled_bold(&label.verb, theme.status),
    ];
    if !label.qualifier.is_empty() {
        headline.push(styled(&label.qualifier, theme.muted));
    }
    if !label.target.is_empty() {
        headline.push(styled_bold(&label.target, theme.assistant));
    }
    let mut rendered = vec![truncate_middle_spans(&headline, width as usize)];
    // An empty output would otherwise contribute a blank row to scrollback.
    if !output.trim().is_empty() {
        rendered.extend(trim_trailing_blank_rows(rows(themed_wrapped(
            output,
            width,
            theme.muted,
        ))));
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::{
        ChildIndex, LiveRenderLiveness, format_elapsed, group_headline_spans, pad,
        render_cemented_item, render_item,
    };
    use crate::ui::screen::statusline::UiLayout;
    use crate::ui::toolview::subagent::ChildFacts;
    use crate::ui::transcript::{
        ActivityCall, ActivityState, CementedItem, LiveContent, ReasoningState, SpinnerDetail,
    };
    use crossterm::style::Color;
    use pluto_engine::agent::ToolStatus;
    use pluto_tui::geometry::str_width;
    use pluto_tui::markdown::Row;
    use pluto_tui::render::Span;
    use pluto_tui::text::row_text;
    use pluto_tui::theme::Theme;
    use std::time::Duration;

    // Unjoined forms, for the tests below that render calls naming no child.
    // Each forwards to the original with an empty index, which is also the
    // fallback a production row takes when a child's records are unavailable.
    fn render_activity_receipt(activity: &ActivityState, width: u16, theme: &Theme) -> Vec<Row> {
        super::render_activity_receipt(activity, width, theme, &ChildIndex::default())
    }

    fn render_item_with_policy(
        item: &LiveContent,
        width: u16,
        tick: usize,
        liveness: LiveRenderLiveness,
        theme: &Theme,
        layout: UiLayout,
    ) -> Vec<Row> {
        super::render_item_with_policy(
            item,
            width,
            tick,
            liveness,
            theme,
            layout,
            &ChildIndex::default(),
        )
    }

    /// The verb gets its own accent while the count and target keep the same
    /// compact spacing as an individual tool headline.
    #[test]
    fn group_headline_splits_verb_from_count_and_preserves_target_gap() {
        let theme = Theme::dark();

        // The split only re-inks the parts; it never changes the text or gap.
        let spans = group_headline_spans("Read 4 files", &theme);
        let concat: String = spans.iter().map(|s| s.text()).collect();
        assert_eq!(concat, pad("Read 4 files"));
        assert_eq!(concat, "Read 4 files  ");
        // Verb is accent, count and pad recede.
        assert_eq!(spans[0].text(), "Read");

        let spans = group_headline_spans("Read 1 file", &theme);
        let concat: String = spans.iter().map(|s| s.text()).collect();
        assert_eq!(concat, pad("Read 1 file"));
        assert_eq!(concat, "Read 1 file  ");
    }

    #[test]
    fn zen_keeps_the_thinking_label_static_across_ticks() {
        let spinner = LiveContent::Spinner {
            label: "Thinking".to_string(),
            detail: None,
        };
        let theme = Theme::dark();
        let zen_initial = render_item(&spinner, 80, 0, &theme, UiLayout::Zen);
        let zen_next = render_item(&spinner, 80, 1, &theme, UiLayout::Zen);
        assert_eq!(zen_initial, zen_next);

        let transcript_initial = render_item(&spinner, 80, 0, &theme, UiLayout::Transcript);
        let transcript_next = render_item(&spinner, 80, 1, &theme, UiLayout::Transcript);
        assert_ne!(transcript_initial, transcript_next);
    }

    #[test]
    fn a_spinner_without_provider_detail_renders_the_plain_row() {
        let spinner = LiveContent::Spinner {
            label: "Thinking".into(),
            detail: None,
        };
        let rendered = render_item_with_policy(
            &spinner,
            80,
            0,
            LiveRenderLiveness::new(Duration::from_secs(8), Some(Duration::ZERO)),
            &Theme::dark(),
            UiLayout::Transcript,
        );
        assert_eq!(row_text(&rendered[0]), "⠋ Thinking…");
    }

    #[test]
    fn a_quiet_initial_model_wait_is_static_and_actionable() {
        let spinner = LiveContent::Spinner {
            label: "Thinking".into(),
            detail: None,
        };
        let render = |tick| {
            render_item_with_policy(
                &spinner,
                120,
                tick,
                LiveRenderLiveness::new(Duration::from_secs(18), None),
                &Theme::dark(),
                UiLayout::Transcript,
            )
        };
        let first = render(0);
        let later = render(7);
        assert_eq!(first, later, "a quiet initial wait must not animate");
        assert_eq!(
            row_text(&first[0]),
            "· Waiting for model · no model update for 18s · esc cancels"
        );
    }

    #[test]
    fn connecting_hints_switch_at_the_documented_boundaries() {
        let detail = SpinnerDetail {
            provider: "anthropic".into(),
            model: "claude-opus-5".into(),
        };
        let render_hint = |elapsed| {
            let rows = render_item_with_policy(
                &LiveContent::Spinner {
                    label: "Thinking".into(),
                    detail: Some(detail.clone()),
                },
                80,
                0,
                LiveRenderLiveness::new(elapsed, Some(Duration::ZERO)),
                &Theme::dark(),
                UiLayout::Transcript,
            );
            row_text(&rows[1])
        };

        assert_eq!(
            render_hint(Duration::from_millis(4_999)),
            "no tokens yet · esc cancels"
        );
        assert_eq!(
            render_hint(Duration::from_secs(5)),
            "slow response · esc cancels"
        );
        assert_eq!(
            render_hint(Duration::from_millis(19_999)),
            "slow response · esc cancels"
        );
        assert_eq!(
            render_hint(Duration::from_secs(20)),
            "still waiting · esc cancels"
        );
    }

    #[test]
    fn elapsed_display_uses_whole_seconds() {
        assert_eq!(format_elapsed(Duration::from_millis(4_999)), "4s");
        assert_eq!(format_elapsed(Duration::from_secs(5)), "5s");
        assert_eq!(format_elapsed(Duration::from_millis(59_960)), "59s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1:00");
    }

    #[test]
    fn compact_connecting_keeps_only_the_clock_and_no_hint() {
        let rows = render_item_with_policy(
            &LiveContent::Spinner {
                label: "Thinking".into(),
                detail: Some(SpinnerDetail {
                    provider: "anthropic".into(),
                    model: "claude-opus-5".into(),
                }),
            },
            20,
            0,
            LiveRenderLiveness::new(Duration::from_millis(1_800), Some(Duration::ZERO)),
            &Theme::dark(),
            UiLayout::Transcript,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(row_text(&rows[0]), "◇ Working · 1s");
    }

    #[test]
    fn zen_phased_connecting_stays_on_one_row() {
        let rows = render_item_with_policy(
            &LiveContent::Spinner {
                label: "Thinking".into(),
                detail: Some(SpinnerDetail {
                    provider: "anthropic".into(),
                    model: "claude-opus-5".into(),
                }),
            },
            40,
            0,
            LiveRenderLiveness::new(Duration::from_millis(1_800), Some(Duration::ZERO)),
            &Theme::dark(),
            UiLayout::Zen,
        );
        assert_eq!(rows.len(), 1);
        let text = row_text(&rows[0]);
        assert!(str_width(text.as_str()) <= 40);
        assert!(text.ends_with("· 1s"), "clock was lost: {text}");
    }

    #[test]
    fn zen_does_not_render_a_thought_receipt_it_never_showed() {
        let rows = render_item_with_policy(
            &LiveContent::ThoughtReceipt {
                elapsed: Duration::from_secs(14),
                thought: "a thought the receipt stands in for".into(),
            },
            80,
            0,
            LiveRenderLiveness::new(Duration::ZERO, Some(Duration::ZERO)),
            &Theme::dark(),
            UiLayout::Zen,
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn phased_reasoning_renders_a_clipped_markdown_preview_inside_a_rail() {
        let reasoning = ReasoningState::new(
            "Earlier line.\nSecond line.\nNow **the big one** uses `inline code`.\n`const GEAR_RATIO_MAX=CAR.RATIO.length-1;`".into(),
        );
        let rows = render_item_with_policy(
            &LiveContent::Reasoning(reasoning),
            80,
            2,
            LiveRenderLiveness::new(Duration::from_millis(7_850), Some(Duration::ZERO)),
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text: Vec<String> = rows.iter().map(|row| row_text(row)).collect();
        assert_eq!(
            text,
            vec![
                "╭─ ⠹ Thinking · 7s",
                "│ … earlier reasoning",
                "│ Second line.",
                "│ Now the big one uses inline code.",
                "│ const GEAR_RATIO_MAX=CAR.RATIO.length-1;",
                "╰─ Ctrl+R hide details · Esc stop",
            ]
        );
        let theme = Theme::dark();
        assert!(rows.iter().flatten().any(|span| matches!(span,
            Span::Styled { text, style } if text.contains("the big one") && style.attributes.bold
        )));
        assert!(rows.iter().flatten().any(|span| matches!(span,
            Span::Styled { text, style } if text.contains("inline code") && style.foreground == Some(theme.tool_call)
        )));
        assert!(
            rows.iter()
                .all(|row| { row.iter().map(Span::display_width).sum::<u16>() <= 80 })
        );
    }

    #[test]
    fn phased_reasoning_preview_is_bounded_and_only_marks_hidden_text() {
        let theme = Theme::dark();
        let render = |text: &str| {
            render_item_with_policy(
                &LiveContent::Reasoning(ReasoningState::new(text.into())),
                40,
                0,
                LiveRenderLiveness::new(Duration::from_secs(8), Some(Duration::ZERO)),
                &theme,
                UiLayout::Transcript,
            )
        };

        let complete = render("one\ntwo\nthree");
        assert_eq!(complete.len(), 5);
        assert!(
            !complete
                .iter()
                .any(|row| row_text(row).contains("earlier reasoning"))
        );

        let clipped = render("one\ntwo\nthree\nfour");
        let text = clipped.iter().map(|row| row_text(row)).collect::<Vec<_>>();
        assert_eq!(text.len(), 6);
        assert_eq!(text[1], "│ … earlier reasoning");
        assert_eq!(&text[2..5], ["│ two", "│ three", "│ four"]);
    }

    #[test]
    fn markdown_formatting_survives_reasoning_window_clipping_and_expansion() {
        let theme = Theme::dark();
        let text = "**hidden opening\nhidden second\nhidden third\nvisible text stays bold** with `inline code`";
        let live = render_item_with_policy(
            &LiveContent::Reasoning(ReasoningState::new(text.into())),
            80,
            0,
            LiveRenderLiveness::new(Duration::from_secs(8), Some(Duration::ZERO)),
            &theme,
            UiLayout::Transcript,
        );
        let settled = render_cemented_item(
            &CementedItem::new(1, LiveContent::Reasoning(ReasoningState::new(text.into()))),
            80,
            0,
            &theme,
            UiLayout::Transcript,
            None,
        );
        let expanded = render_item_with_policy(
            &LiveContent::ReasoningExpanded(text.into()),
            80,
            0,
            LiveRenderLiveness::new(Duration::ZERO, None),
            &theme,
            UiLayout::Transcript,
        );

        for (surface, rows) in [
            ("live", &live),
            ("settled", &settled),
            ("expanded", &expanded),
        ] {
            assert!(rows.iter().flatten().any(|span| matches!(span,
                Span::Styled { text, style } if text.contains("visible") && style.attributes.bold
            )), "{surface} lost bold styling after the opening marker was clipped: {rows:?}");
            assert!(rows.iter().flatten().any(|span| matches!(span,
                Span::Styled { text, style } if text.contains("inline code") && style.foreground == Some(theme.tool_call)
            )), "{surface} lost inline-code styling: {rows:?}");
        }
        assert!(
            !live
                .iter()
                .flatten()
                .any(|span| span.text().contains("hidden opening"))
        );
    }

    #[test]
    fn phased_reasoning_waits_statically_and_recovers_on_a_fresh_update() {
        let reasoning =
            LiveContent::Reasoning(ReasoningState::new("Inspecting the workspace.".into()));
        let theme = Theme::dark();
        let render = |tick, age| {
            render_item_with_policy(
                &reasoning,
                80,
                tick,
                LiveRenderLiveness::new(Duration::from_millis(23_999), Some(age)),
                &theme,
                UiLayout::Transcript,
            )
        };

        let quiet = render(0, crate::ui::screen::MODEL_UPDATE_QUIET_AFTER);
        let quiet_later = render(7, crate::ui::screen::MODEL_UPDATE_QUIET_AFTER);
        assert_eq!(quiet, quiet_later);
        assert_eq!(row_text(&quiet[0]), "╭─ · Waiting for model · 23s");

        let fresh_first = render(0, Duration::ZERO);
        let fresh_later = render(1, Duration::ZERO);
        assert!(row_text(&fresh_first[0]).contains("Thinking · 23s"));
        assert_ne!(fresh_first, fresh_later);
    }

    #[test]
    fn folded_reasoning_stays_one_row_and_all_reasoning_rows_fit_narrow_widths() {
        let theme = Theme::dark();
        let mut reasoning = ReasoningState::new("an entire thought".into());
        reasoning.toggle_visibility();
        let folded = render_item_with_policy(
            &LiveContent::Reasoning(reasoning.clone()),
            80,
            2,
            LiveRenderLiveness::new(Duration::from_millis(7_850), Some(Duration::ZERO)),
            &theme,
            UiLayout::Transcript,
        );
        assert_eq!(folded.len(), 1);
        assert_eq!(
            row_text(&folded[0]),
            "⠹ Thinking · 7s · Ctrl+R show details · Esc stop"
        );

        let assert_complete_hints = |rendered: &[Vec<Span>]| {
            for row in rendered {
                let text = row_text(row);
                if text.contains("Ctrl+R") {
                    assert!(
                        text.contains("Ctrl+R show") || text.contains("Ctrl+R hide"),
                        "partial Ctrl+R hint: {text:?}"
                    );
                }
                if text.contains("^R") {
                    assert!(
                        text.contains("^R show") || text.contains("^R hide"),
                        "partial ^R hint: {text:?}"
                    );
                }
                if text.contains("Esc") {
                    assert!(text.contains("Esc stop"), "partial Esc hint: {text:?}");
                }
            }
        };

        for width in 0..=48 {
            let rows = render_item_with_policy(
                &LiveContent::Reasoning(reasoning.clone()),
                width,
                2,
                LiveRenderLiveness::new(Duration::from_secs(8), Some(Duration::ZERO)),
                &theme,
                UiLayout::Transcript,
            );
            assert!(
                rows.iter()
                    .all(|row| { row.iter().map(Span::display_width).sum::<u16>() <= width }),
                "folded rows overflow at width {width}: {rows:?}"
            );
            assert_complete_hints(&rows);
        }

        for width in 0..=48 {
            let rows = render_item_with_policy(
                &LiveContent::Reasoning(ReasoningState::new("first\nsecond\nthird\nfourth".into())),
                width,
                2,
                LiveRenderLiveness::new(Duration::from_secs(8), Some(Duration::ZERO)),
                &theme,
                UiLayout::Transcript,
            );
            assert!(
                rows.iter()
                    .all(|row| { row.iter().map(Span::display_width).sum::<u16>() <= width }),
                "expanded rows overflow at width {width}: {rows:?}"
            );
            assert_complete_hints(&rows);
        }
    }

    #[test]
    fn a_single_activity_call_uses_the_existing_verb_and_target() {
        let call = ActivityCall {
            id: "call-1".into(),
            name: "list_directory".into(),
            args: r#"{"absolute_path":"pluto-tui"}"#.into(),
            output: "src\nCargo.toml".into(),
            status: Some(ToolStatus::Ok),
            workspace_root: None,
        };
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![call],
            preparing: None,
            heading: None,
        };
        let rows = render_item(
            &LiveContent::ActivityReceipt(activity),
            80,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text: String = rows[0].iter().map(|span| span.text()).collect();
        assert_eq!(text, "✓ Listed pluto-tui");
    }

    #[test]
    fn a_settled_single_activity_call_keeps_its_pinned_heading() {
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "call-1".into(),
                name: "list_directory".into(),
                args: r#"{"absolute_path":"pluto-tui"}"#.into(),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: Some("Inspecting the directory.".into()),
        };
        let lines = render_activity_receipt(&activity, 80, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();

        assert_eq!(
            lines,
            vec![
                "╭─ Inspecting the directory. · 1 tool",
                "│ ✓ Listed pluto-tui",
                "╰─",
            ]
        );
    }

    #[test]
    fn compact_activity_rail_uses_the_active_tool_heading() {
        let activity = ActivityState {
            reasoning: ReasoningState::new("I’ll inspect the layout. Then run the test".into()),
            calls: vec![
                ActivityCall {
                    id: "read".into(),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"src/ui/view.rs"}"#.into(),
                    output: "contents".into(),
                    status: Some(ToolStatus::Ok),
                    workspace_root: None,
                },
                ActivityCall {
                    id: "shell".into(),
                    name: "bash".into(),
                    args: r#"{"command":"cargo test -p pluto-cli"}"#.into(),
                    output: String::new(),
                    status: None,
                    workspace_root: None,
                },
            ],
            preparing: None,
            heading: Some("I’ll inspect the layout.".into()),
        };
        let rendered = render_item(
            &LiveContent::Activity(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text = rendered
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text,
            "╭─ I’ll inspect the layout. · 2 tools\n│ ✓ Read src/ui/view.rs\n│ ⠋ Running $ cargo test -p pluto-cli\n╰─"
        );
        assert!(!text.contains("Reviewing results"));
    }

    #[test]
    fn compact_reasoning_only_activity_shows_its_headline() {
        let activity = ActivityState {
            reasoning: ReasoningState::new("Inspecting the workspace. ".into()),
            calls: Vec::new(),
            preparing: None,
            heading: Some("Inspecting the workspace.".into()),
        };
        let rendered = render_item(
            &LiveContent::Activity(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text: String = rendered[0].iter().map(|span| span.text()).collect();
        assert_eq!(text, "∴ Inspecting the workspace.");
    }

    /// Pinning the heading removed the only changing text from this state, so
    /// the marker has to carry the motion. Without it the pre-first-tool window
    /// renders an identical frame every tick and reads as a hung UI.
    #[test]
    fn compact_activity_before_any_tool_animates_across_ticks() {
        let row_text = |activity: &ActivityState, tick: usize| -> String {
            render_item(
                &LiveContent::Activity(activity.clone()),
                120,
                tick,
                &Theme::dark(),
                UiLayout::Transcript,
            )[0]
            .iter()
            .map(|span| span.text())
            .collect()
        };

        let with_heading = ActivityState {
            reasoning: ReasoningState::new("Inspecting the workspace. ".into()),
            calls: Vec::new(),
            preparing: None,
            heading: Some("Inspecting the workspace.".into()),
        };
        let resting = row_text(&with_heading, 0);
        let later = row_text(&with_heading, super::REASONING_FRAME_TICKS);
        assert_ne!(resting, later);
        // The pin still holds: only the marker moves.
        assert!(resting.ends_with(" Inspecting the workspace."));
        assert!(later.ends_with(" Inspecting the workspace."));

        let without_heading = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: Vec::new(),
            preparing: None,
            heading: None,
        };
        assert_ne!(row_text(&without_heading, 0), row_text(&without_heading, 1));
    }

    /// A cemented receipt is settled text: the marker stops moving, so replayed
    /// scrollback does not depend on the tick it happened to be rendered at.
    #[test]
    fn compact_reasoning_only_receipt_rests_regardless_of_tick() {
        let activity = ActivityState {
            reasoning: ReasoningState::new("Inspecting the workspace. ".into()),
            calls: Vec::new(),
            preparing: None,
            heading: Some("Inspecting the workspace.".into()),
        };
        let rendered = render_activity_receipt(&activity, 120, &Theme::dark());
        let text: String = rendered[0].iter().map(|span| span.text()).collect();
        assert_eq!(text, "∴ Inspecting the workspace.");
    }

    #[test]
    fn compact_activity_group_heading_updates_at_reasoning_boundaries() {
        let mut activity = ActivityState {
            reasoning: ReasoningState::new("Inspecting the workspace. Next".into()),
            calls: Vec::new(),
            preparing: None,
            heading: Some("Inspecting the workspace.".into()),
        };
        let initial = render_item(
            &LiveContent::Activity(activity.clone()),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let initial_text: String = initial[0].iter().map(|span| span.text()).collect();
        assert_eq!(initial_text, "∴ Inspecting the workspace.");

        activity.reasoning.push_str(" step. ");
        let updated = render_item(
            &LiveContent::Activity(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let updated_text: String = updated[0].iter().map(|span| span.text()).collect();
        assert_eq!(updated_text, "∴ Inspecting the workspace.");
    }

    #[test]
    fn compact_activity_group_falls_back_to_the_running_tool_phase() {
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![
                ActivityCall {
                    id: "read".into(),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"src/ui/view.rs"}"#.into(),
                    output: "contents".into(),
                    status: Some(ToolStatus::Ok),
                    workspace_root: None,
                },
                ActivityCall {
                    id: "shell".into(),
                    name: "bash".into(),
                    args: r#"{"command":"cargo test -p pluto-cli"}"#.into(),
                    output: String::new(),
                    status: None,
                    workspace_root: None,
                },
            ],
            preparing: None,
            heading: None,
        };
        let rendered = render_item(
            &LiveContent::Activity(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text = rendered
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text,
            "╭─ Working · 2 tools\n│ ✓ Read src/ui/view.rs\n│ ⠋ Running $ cargo test -p pluto-cli\n╰─"
        );
    }

    #[test]
    fn compact_activity_rail_shows_progress_between_tool_calls() {
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "read".into(),
                name: "read_file".into(),
                args: r#"{"absolute_path":"src/ui/view.rs"}"#.into(),
                output: "contents".into(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        let rendered = render_item(
            &LiveContent::Activity(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text = rendered
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        // No reasoning has arrived, so the row states the one thing that is
        // true here — the turn is waiting on the provider — rather than
        // claiming a thought it cannot observe.
        assert_eq!(
            text,
            "╭─ Working · 1 tool\n│ ✓ Read src/ui/view.rs\n│ ⠋ Waiting for the model…\n╰─"
        );
    }

    /// The model can legitimately pause briefly after tools complete, but an
    /// old provider update must not keep an animated glyph on screen and imply
    /// observable progress. Drive the production policy entry point because
    /// the age comes from `Screen`, not from the activity record itself.
    #[test]
    fn compact_activity_rail_makes_a_quiet_model_wait_static_and_actionable() {
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "read".into(),
                name: "read_file".into(),
                args: r#"{"absolute_path":"src/ui/view.rs"}"#.into(),
                output: "contents".into(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        let render = |tick| {
            render_item_with_policy(
                &LiveContent::Activity(activity.clone()),
                120,
                tick,
                LiveRenderLiveness::new(
                    Duration::from_secs(26 * 60 + 58),
                    Some(Duration::from_secs(18)),
                ),
                &Theme::dark(),
                UiLayout::Transcript,
            )
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
        };

        let first = render(0);
        let later = render(7);
        assert_eq!(first, later, "a quiet model wait must not animate");
        assert_eq!(
            first,
            "╭─ Waiting for model · 1 tool\n│ ✓ Read src/ui/view.rs\n│ · no model update for 18s · esc cancels\n╰─"
        );

        let fresh = render_item_with_policy(
            &LiveContent::Activity(activity),
            120,
            0,
            LiveRenderLiveness::new(
                Duration::from_secs(26 * 60 + 58),
                Some(Duration::from_millis(14_999)),
            ),
            &Theme::dark(),
            UiLayout::Transcript,
        )
        .iter()
        .map(|row| row.iter().map(|span| span.text()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
        assert!(fresh.contains("⠋ Waiting for the model…"));
        assert!(!fresh.contains("no model update"));
    }

    /// While model updates are fresh, the volatile row can carry the latest
    /// reasoning sentence; once quiet, the rail takes the static wait branch
    /// tested above. The pinned heading itself must not move with either.
    #[test]
    fn the_now_row_follows_the_latest_reasoning_sentence() {
        let mut activity = ActivityState {
            reasoning: ReasoningState::new("Fixing the statusline gap. ".into()),
            calls: vec![ActivityCall {
                id: "read".into(),
                name: "read_file".into(),
                args: r#"{"absolute_path":"src/ui/view.rs"}"#.into(),
                output: "contents".into(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: Some("Fixing the statusline gap.".into()),
        };
        let now_row = |activity: &ActivityState| -> String {
            render_item(
                &LiveContent::Activity(activity.clone()),
                120,
                0,
                &Theme::dark(),
                UiLayout::Transcript,
            )
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .find(|line| line.starts_with("│ ⠋"))
            .expect("volatile row")
        };

        // The only sentence so far is the pinned one, so repeating it below the
        // header would say nothing.
        assert!(now_row(&activity).contains("Waiting for the model…"));

        activity.push_reasoning("Checking whether the snapshots need regenerating. ");
        let row = now_row(&activity);
        assert!(row.contains("Checking whether the snapshots need regenerating."));

        activity.push_reasoning("Now running the suite. ");
        assert!(now_row(&activity).contains("Now running the suite."));

        // The header kept the pin through both.
        let header = render_item(
            &LiveContent::Activity(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        )
        .iter()
        .map(|row| row.iter().map(|span| span.text()).collect::<String>())
        .find(|line| line.starts_with("╭─"))
        .expect("header");
        assert!(header.contains("Fixing the statusline gap."));
    }

    fn shell_call(status: ToolStatus) -> ActivityState {
        ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "shell".into(),
                name: "bash".into(),
                args: r#"{"command":"cargo test --workspace"}"#.into(),
                output: "ok".into(),
                status: Some(status),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        }
    }

    fn foregrounds(row: &[Span]) -> Vec<Option<Color>> {
        row.iter()
            .map(|span| match span {
                Span::Styled { style, .. } => style.foreground,
                Span::Plain(_) | Span::RawAnsi(_) => None,
            })
            .collect()
    }

    /// The marker keeps the outcome color so the rail is still scannable for
    /// failures, the verb takes the status ink, and the command is highlighted.
    #[test]
    fn successful_shell_rows_layer_outcome_verb_and_syntax_ink() {
        let theme = Theme::dark();
        let rendered = render_activity_receipt(&shell_call(ToolStatus::Ok), 120, &theme);
        let row = &rendered[0];
        let text: String = row.iter().map(|span| span.text()).collect();
        assert_eq!(text, "✓ Ran $ cargo test --workspace");

        let inks = foregrounds(row);
        assert_eq!(inks[0], Some(theme.tool_result), "marker keeps the outcome");
        assert_eq!(inks[1], Some(theme.status), "verb takes the status ink");
        assert!(
            row.len() > 2,
            "command should be highlighted into its own spans, got {row:?}"
        );
    }

    /// A denied `git commit` carries its whole message in argv. Cementing the
    /// raw payload put ~30 lines of commit body into scrollback — the shape
    /// compact activity exists to remove — so the promoted failure uses the
    /// same bounded headline as the rail and keeps argv for the expansion.
    #[test]
    fn a_promoted_failure_bounds_its_headline_and_keeps_its_error() {
        let theme = Theme::dark();
        let message = "fix(ui): a subject\n\n".to_owned() + &"body line\n".repeat(30);
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "shell".into(),
                name: "bash".into(),
                args: serde_json::json!({
                    "command": format!("git add -A && git commit -m \"{message}\"")
                })
                .to_string(),
                output: "user denied host execution".into(),
                status: Some(ToolStatus::Err),
                workspace_root: None,
            }],
            preparing: None,
            heading: Some("Committing the fix.".into()),
        };
        let rendered = render_activity_receipt(&activity, 100, &theme);
        let lines = rendered
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        assert!(
            lines.iter().all(|line| str_width(line) <= 100),
            "overflowed: {lines:#?}"
        );
        assert!(!lines.iter().any(|line| line.contains("body line")));
        assert!(lines.iter().any(|line| line.starts_with("✗ Ran $ git add")));
        // The error still has to be readable; only argv is bounded.
        assert!(
            lines
                .iter()
                .any(|line| line.contains("user denied host execution"))
        );
        // Receipt, promoted headline, error — and nothing else.
        assert_eq!(lines.len(), 3, "{lines:#?}");
    }

    /// The expansion is where argv lives in full: it must not elide the
    /// command, and it inks it rather than falling back to a raw payload.
    #[test]
    fn the_expansion_shows_full_argv_and_inks_it() {
        let theme = Theme::dark();
        let command = "cd /workspace && git commit -m \"a message long enough that the rail would elide it\" | tail -5";
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "shell".into(),
                name: "bash".into(),
                args: serde_json::json!({ "command": command }).to_string(),
                output: "done".into(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        let rendered = render_item(
            &LiveContent::ActivityExpanded(activity.clone()),
            200,
            0,
            &theme,
            UiLayout::Transcript,
        );
        let text = rendered
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(command), "argv was elided: {text:?}");
        assert!(
            !text.contains("bash({"),
            "fell back to a raw payload: {text:?}"
        );

        // The command line carries more than one ink; the rail's summarized
        // form is not what the expansion shows.
        let command_row = rendered
            .iter()
            .find(|row| row.iter().any(|span| span.text().contains("git commit")))
            .expect("command row");
        assert!(command_row.len() > 2, "not highlighted: {command_row:?}");
        let receipt = render_activity_receipt(&activity, 200, &theme);
        let receipt_text: String = receipt[0].iter().map(|span| span.text()).collect();
        assert!(receipt_text.contains('…'));
    }

    /// A failed row is red precisely so it reads differently; a fully-lit
    /// command would undo that, so highlighting stays off outside `Ok`.
    ///
    /// The marker still carries the outcome alone — that is the point of
    /// splitting it out — so the check is on the *command*: three spans, with
    /// the command in one plain ink rather than the many the highlighter emits.
    #[test]
    fn failed_and_cancelled_shell_rows_are_not_highlighted() {
        let theme = Theme::dark();
        for (status, expected) in [
            (ToolStatus::Err, theme.error),
            (ToolStatus::Cancelled, theme.muted),
        ] {
            let rendered = render_activity_receipt(&shell_call(status), 120, &theme);
            assert_eq!(
                foregrounds(&rendered[0]),
                vec![
                    Some(expected),
                    Some(theme.status),
                    Some(theme.muted),
                    Some(theme.assistant)
                ],
                "{status:?} row should be marker, verb, ` $ `, unhighlighted command"
            );
        }
    }

    /// Every row follows the shell row's shape: the outcome is stated once, by
    /// the marker, and the target is the lit part. Rendered as one span, a
    /// successful row hides its target inside a solid block of green.
    #[test]
    fn a_non_shell_row_splits_marker_verb_and_target() {
        let theme = Theme::dark();
        for (status, marker_ink) in [
            (ToolStatus::Ok, theme.tool_result),
            (ToolStatus::Err, theme.error),
            (ToolStatus::Cancelled, theme.muted),
        ] {
            let activity = ActivityState {
                reasoning: ReasoningState::new(String::new()),
                calls: vec![ActivityCall {
                    id: "read".into(),
                    name: "read_file".into(),
                    args: serde_json::json!({"absolute_path": "/w/src/ui/model.rs"}).to_string(),
                    output: String::new(),
                    status: Some(status),
                    workspace_root: Some(std::path::PathBuf::from("/w").into()),
                }],
                preparing: None,
                heading: None,
            };
            let rendered = render_activity_receipt(&activity, 120, &theme);
            assert_eq!(
                foregrounds(&rendered[0]),
                vec![
                    Some(marker_ink),
                    Some(theme.status),
                    Some(theme.muted),
                    Some(theme.assistant)
                ],
                "{status:?}: {:?}",
                rendered[0]
            );
            let text: String = rendered[0].iter().map(|span| span.text()).collect();
            assert!(text.ends_with("Read src/ui/model.rs"), "{text:?}");
            // Weight marks the verb and the target — what happened, and to
            // what — exactly as a cemented headline does. The separator between
            // them carries neither.
            let weights: Vec<bool> = rendered[0]
                .iter()
                .map(|span| matches!(span, Span::Styled { style, .. } if style.attributes.bold))
                .collect();
            assert_eq!(weights, vec![false, true, false, true], "{:?}", rendered[0]);
        }
    }

    /// Elision runs over the inked spans, so a long command still ends at the
    /// row budget without any fragment losing the ink it arrived with.
    #[test]
    fn highlighted_shell_rows_still_obey_the_row_budget() {
        let theme = Theme::dark();
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "shell".into(),
                name: "bash".into(),
                args: serde_json::json!({
                    "command": "cargo test --workspace --all-features --all-targets -- --nocapture"
                })
                .to_string(),
                output: "ok".into(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        for width in [20u16, 40, 80] {
            let rendered = render_activity_receipt(&activity, width, &theme);
            let text: String = rendered[0].iter().map(|span| span.text()).collect();
            assert!(
                str_width(&text) <= width,
                "width {width} overflowed with {text:?}"
            );
            assert!(rendered[0].iter().all(|span| !span.text().is_empty()));
        }
    }

    #[test]
    fn compact_settled_activity_rail_keeps_call_rows_after_prose_boundary() {
        let activity = ActivityState {
            reasoning: ReasoningState::new(
                "The branch is named feat/ux_tool_call_reasoning_activity.".into(),
            ),
            calls: vec![
                ActivityCall {
                    id: "read".into(),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"src/ui/view.rs"}"#.into(),
                    output: "contents".into(),
                    status: Some(ToolStatus::Ok),
                    workspace_root: None,
                },
                ActivityCall {
                    id: "shell".into(),
                    name: "bash".into(),
                    args: r#"{"command":"cargo test"}"#.into(),
                    output: "passed".into(),
                    status: Some(ToolStatus::Ok),
                    workspace_root: None,
                },
            ],
            preparing: None,
            heading: Some("The branch is named feat/ux_tool_call_reasoning_activity.".into()),
        };
        let rendered = render_item(
            &LiveContent::ActivityReceipt(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text = rendered
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text,
            "╭─ The branch is named feat/ux_tool_call_reasoning_activity. · 2 tools\n│ ✓ Read src/ui/view.rs\n│ ✓ Ran $ cargo test\n╰─"
        );
        assert!(text.contains("feat/ux_tool_call_reasoning_activity"));
    }

    #[test]
    fn compact_bash_receipt_uses_a_shell_command_label() {
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "shell".into(),
                name: "bash".into(),
                args: r#"{"command":"cd pluto-tui && cargo test -p pluto-tui --all-targets"}"#
                    .into(),
                output: "74 passed".into(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        let rendered = render_item(
            &LiveContent::ActivityReceipt(activity),
            120,
            0,
            &Theme::dark(),
            UiLayout::Transcript,
        );
        let text: String = rendered[0].iter().map(|span| span.text()).collect();
        assert_eq!(text, "✓ Ran $ cargo test -p pluto-tui --all-targets");
    }

    #[test]
    fn compact_activity_hides_successful_child_receipts_and_keeps_mixed_work() {
        let id = "sa_0000000000000000000000000000005d";
        let mut children = ChildIndex::default();
        children.note(
            id,
            ChildFacts {
                ordinal: 1,
                agent: "reviewer".into(),
            },
        );
        let delegate = ActivityCall {
            id: "delegate".into(),
            name: "delegate".into(),
            args: r#"{"agent":"reviewer","title":"Review parser ownership"}"#.into(),
            output: serde_json::json!({
                "id": id,
                "ordinal": 1,
                "outcome": serde_json::Value::Null
            })
            .to_string(),
            status: Some(ToolStatus::Ok),
            workspace_root: None,
        };
        let result = ActivityCall {
            id: "result".into(),
            name: "subagent_result".into(),
            args: r#"{"mode":"all"}"#.into(),
            output: serde_json::json!({
                "finished": [[id, {
                    "status": "completed",
                    "summary": "The child report is available in its conversation.",
                    "changed_files": {"tracked": [], "shared": []}
                }]],
                "pending": [],
                "failed": [],
                "timed_out": false
            })
            .to_string(),
            status: Some(ToolStatus::Ok),
            workspace_root: None,
        };
        let hidden_only = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![delegate.clone(), result.clone()],
            preparing: None,
            heading: None,
        };
        assert!(
            super::render_activity_receipt(&hidden_only, 120, &Theme::dark(), &children).is_empty()
        );
        assert!(!LiveContent::ActivityReceipt(hidden_only).is_expandable_tool(&children));

        let mixed = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![
                ActivityCall {
                    id: "first-read".into(),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"src/first.rs"}"#.into(),
                    output: "first contents".into(),
                    status: Some(ToolStatus::Ok),
                    workspace_root: None,
                },
                delegate,
                ActivityCall {
                    id: "second-read".into(),
                    name: "read_file".into(),
                    args: r#"{"absolute_path":"src/second.rs"}"#.into(),
                    output: "second contents".into(),
                    status: Some(ToolStatus::Ok),
                    workspace_root: None,
                },
                result,
            ],
            preparing: None,
            heading: None,
        };
        let rendered = super::render_activity_receipt(&mixed, 120, &Theme::dark(), &children)
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        let text = rendered.join("\n");
        assert!(text.contains("Working · 2 tools"), "{text}");
        assert!(text.contains("src/first.rs"), "{text}");
        assert!(text.contains("src/second.rs"), "{text}");
        assert!(!text.contains("Delegated"), "{text}");
        assert!(!text.contains("Collected"), "{text}");
        assert!(!text.contains(id), "{text}");
        assert!(!text.contains("The child report is available"), "{text}");
        assert!(LiveContent::ActivityReceipt(mixed.clone()).is_expandable_tool(&children));

        let expanded = super::render_activity_expanded(&mixed, 120, &Theme::dark(), &children)
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("src/first.rs"), "{expanded}");
        assert!(expanded.contains("src/second.rs"), "{expanded}");
        assert!(!expanded.contains("Delegated"), "{expanded}");
        assert!(!expanded.contains("Collected"), "{expanded}");
        assert!(!expanded.contains(id), "{expanded}");

        let pending_id = "sa_0000000000000000000000000000005e";
        children.note(
            pending_id,
            ChildFacts {
                ordinal: 2,
                agent: "builder".into(),
            },
        );
        let partial = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "partial-result".into(),
                name: "subagent_result".into(),
                args: r#"{"mode":"all"}"#.into(),
                output: serde_json::json!({
                    "finished": [[id, {
                        "status": "completed",
                        "summary": "The parser review is complete.",
                        "changed_files": {"tracked": [], "shared": []}
                    }]],
                    "pending": [pending_id],
                    "failed": [],
                    "timed_out": false
                })
                .to_string(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        let partial_text = super::render_activity_receipt(&partial, 120, &Theme::dark(), &children)
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            partial_text.contains("Collected 1 of 2 outcomes"),
            "{partial_text}"
        );
        assert!(LiveContent::ActivityReceipt(partial.clone()).is_expandable_tool(&children));
        let expanded_partial =
            super::render_activity_expanded(&partial, 120, &Theme::dark(), &children)
                .iter()
                .map(|row| row.iter().map(|span| span.text()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
        assert!(expanded_partial.contains("pending"), "{expanded_partial}");
    }

    #[test]
    fn compact_activity_coalesces_successful_exploration() {
        let calls = (0..6)
            .map(|index| ActivityCall {
                id: format!("read-{index}"),
                name: "read_file".into(),
                args: format!(
                    r#"{{"absolute_path":"pluto-cli/src/ui/components/file_{index}.rs"}}"#
                ),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            })
            .collect();
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls,
            preparing: None,
            heading: Some("Fixing the statusline gap.".into()),
        };
        let lines = render_activity_receipt(&activity, 120, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("Fixing the statusline gap. · 6 tools"));
        assert!(lines[1].contains("Read 6 files"));
        assert!(lines[1].contains("ui/components/file_0.rs"));
        assert!(lines[1].contains("+3"));
        assert_eq!(lines.last().map(String::as_str), Some("╰─"));
    }

    #[test]
    fn failed_exploration_breaks_a_fold_run() {
        let calls = ["one.rs", "two.rs", "three.rs"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| ActivityCall {
                id: format!("read-{index}"),
                name: "read_file".into(),
                args: format!(r#"{{"absolute_path":"src/{path}"}}"#),
                output: String::new(),
                status: Some(if index == 1 {
                    ToolStatus::Err
                } else {
                    ToolStatus::Ok
                }),
                workspace_root: None,
            })
            .collect();
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls,
            preparing: None,
            heading: Some("Inspecting the files.".into()),
        };
        let lines = render_activity_receipt(&activity, 120, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        // The failure is promoted below the receipt with its own marker, and
        // the reads either side of it stay separate rows: a promoted call no
        // longer occupies the rail but still breaks the fold run, so the rail
        // never claims an adjacency the chronology did not have.
        assert!(lines[0].contains("· 3 tools"));
        assert_eq!(lines[1], "│ ✓ Read src/one.rs");
        assert_eq!(lines[2], "│ ✓ Read src/three.rs");
        assert_eq!(lines[3], "╰─");
        assert!(lines[4].starts_with("✗ "));
        assert!(lines[4].contains("two.rs"));
        assert!(!lines.iter().any(|line| line.starts_with("│ ✗")));
    }

    #[test]
    fn opaque_calls_remain_individual_even_when_names_match() {
        let calls = [
            "mcp__github__search",
            "mcp__github__search",
            "mcp__github__issue",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, name)| ActivityCall {
            id: format!("opaque-{index}"),
            name: name.into(),
            args: format!(r#"{{"query":"issue {index}"}}"#),
            output: String::new(),
            status: Some(ToolStatus::Ok),
            workspace_root: None,
        })
        .collect();
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls,
            preparing: None,
            heading: Some("Reviewing the remote changes.".into()),
        };
        let lines = render_activity_receipt(&activity, 120, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        assert!(!lines.iter().any(|line| line.contains("× 2")));
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("│ ")).count(),
            3
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("mcp__github__search"))
                .count(),
            2
        );
        assert!(lines.iter().any(|line| line.contains("mcp__github__issue")));
    }

    fn plan_call(id: &str, status: Option<ToolStatus>) -> ActivityCall {
        ActivityCall {
            id: id.into(),
            name: "update_plan".into(),
            args: "{}".into(),
            output: String::new(),
            status,
            workspace_root: None,
        }
    }

    fn read_call(id: &str, path: &str) -> ActivityCall {
        ActivityCall {
            id: id.into(),
            name: "read_file".into(),
            args: format!(r#"{{"absolute_path":"{path}"}}"#),
            output: String::new(),
            status: Some(ToolStatus::Ok),
            workspace_root: None,
        }
    }

    fn receipt_lines(calls: Vec<ActivityCall>, heading: Option<&str>) -> Vec<String> {
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls,
            preparing: None,
            heading: heading.map(str::to_owned),
        };
        render_activity_receipt(&activity, 120, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect()
    }

    /// A hidden call must not join the runs on either side of it. The fold
    /// walks a contiguous window, so absorbing a hidden call would merge two
    /// runs that were never adjacent, and the merged row would claim a batch
    /// that never happened.
    ///
    /// The assertion names the rendered verb, `Updated plan`, not the wire name
    /// — the first version of this test looked for `update_plan`, which the
    /// receipt never prints, and passed against both guards removed.
    #[test]
    fn a_hidden_plan_update_does_not_fold_the_runs_around_it() {
        let lines = receipt_lines(
            vec![
                read_call("a", "src/one.rs"),
                plan_call("plan", Some(ToolStatus::Ok)),
                read_call("b", "src/two.rs"),
            ],
            Some("Reading both files."),
        );
        assert!(
            lines.iter().all(|line| !line.contains("Updated plan")),
            "{lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("one.rs") || line.contains("two.rs"))
                .count(),
            2,
            "{lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("Read 2 files")),
            "{lines:?}"
        );
    }

    /// The heading counts what the reader can see. Counting hidden calls made
    /// the receipt claim tools whose rows are not there to find.
    #[test]
    fn the_receipt_heading_counts_only_visible_calls() {
        let lines = receipt_lines(
            vec![
                plan_call("p1", Some(ToolStatus::Ok)),
                read_call("a", "src/one.rs"),
                plan_call("p2", Some(ToolStatus::Ok)),
                read_call("b", "src/two.rs"),
                plan_call("p3", Some(ToolStatus::Ok)),
            ],
            Some("Working through it."),
        );
        assert!(
            lines.iter().any(|line| line.contains("2 tools")),
            "{lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("5 tools")),
            "{lines:?}"
        );
    }

    /// A failed or cancelled plan update is the only report the user gets — the
    /// panel did not change — so it stays visible and is counted.
    ///
    /// It renders below the rail rather than inline, because `is_promoted_call`
    /// promotes every failure regardless of tool; that is pre-existing behavior
    /// this design does not alter. What matters here is that hiding is keyed on
    /// success alone, and that the failure still breaks the exploration run.
    #[test]
    fn a_failed_plan_update_stays_visible_and_is_counted() {
        for status in [ToolStatus::Err, ToolStatus::Cancelled] {
            let lines = receipt_lines(
                vec![
                    read_call("a", "src/one.rs"),
                    plan_call("plan", Some(status)),
                    read_call("b", "src/two.rs"),
                ],
                Some("Working through it."),
            );
            assert!(
                lines.iter().any(|line| line.contains("Updated plan")),
                "{status:?}: {lines:?}"
            );
            assert!(
                lines.iter().any(|line| line.contains("3 tools")),
                "{status:?} was not counted: {lines:?}"
            );
            assert!(
                lines.iter().all(|line| !line.contains("Read 2 files")),
                "{status:?} let the reads fold across it: {lines:?}"
            );
        }
    }

    #[test]
    fn mutation_breaks_exploration_and_keeps_its_own_row() {
        let calls = vec![
            ActivityCall {
                id: "read".into(),
                name: "read_file".into(),
                args: r#"{"absolute_path":"pluto-cli/src/ui/view.rs"}"#.into(),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            },
            ActivityCall {
                id: "edit".into(),
                name: "edit_file".into(),
                args: r#"{"absolute_path":"pluto-cli/src/ui/components/status.rs"}"#.into(),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            },
            ActivityCall {
                id: "read-2".into(),
                name: "read_file".into(),
                args: r#"{"absolute_path":"pluto-cli/src/ui/model.rs"}"#.into(),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            },
        ];
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls,
            preparing: None,
            heading: Some("Fixing the statusline gap.".into()),
        };
        let lines = render_activity_receipt(&activity, 120, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        // The mutation is promoted out of the rail, so the two reads keep
        // their own rows rather than folding across it, and the edit itself
        // renders below with the detail a rail row cannot carry.
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("│ "))
                .collect::<Vec<_>>(),
            vec!["│ ✓ Read src/ui/view.rs", "│ ✓ Read src/ui/model.rs"]
        );
        assert!(lines.iter().any(|line| line.contains("status.rs")));
        assert!(!lines.iter().any(|line| line.starts_with("│ ✓ Edited")));
    }

    fn edit_activity(lines_added: usize) -> ActivityState {
        let diff = (0..lines_added)
            .map(|index| format!("+line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "edit".into(),
                name: "edit_file".into(),
                args: r#"{"absolute_path":"/abs/root/src/status.rs"}"#.into(),
                output: serde_json::json!({
                    "operation": "edit",
                    "path": "src/status.rs",
                    "lines_added": lines_added,
                    "lines_removed": 0,
                    "diff": format!("@@ -0,0 +1 @@\n{diff}"),
                })
                .to_string(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        }
    }

    /// A rail row and a cemented headline name a call with the same inks and
    /// the same weights.
    ///
    /// They read as one group — a promoted block renders directly under the
    /// receipt's rail rows — but three functions build them, so every part has
    /// drifted at least once: the verb's ink, the verb's weight, the target's
    /// weight, the separator's ink. Compare the surfaces to each other rather
    /// than naming a constant in each, which is what let them diverge.
    #[test]
    fn a_rail_row_and_a_cemented_headline_are_styled_alike() {
        let theme = Theme::dark();
        let read_activity = |path: &str| ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "read".into(),
                name: "read_file".into(),
                args: serde_json::json!({ "absolute_path": path }).to_string(),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: None,
        };
        /// Ink and weight per span, which together are what "styled alike"
        /// means — matching one while the other diverges is the bug.
        fn style_of(row: &[Span]) -> Vec<(Option<Color>, bool)> {
            row.iter()
                .map(|span| match span {
                    Span::Styled { style, .. } => (style.foreground, style.attributes.bold),
                    _ => (None, false),
                })
                .collect()
        }

        let rail =
            style_of(&render_activity_receipt(&read_activity("/w/src/model.rs"), 120, &theme)[0]);
        let promoted = style_of(&render_activity_receipt(&edit_activity(2), 120, &theme)[0]);
        let cemented = {
            let view = super::tool_view(
                "read_file",
                r#"{"absolute_path":"/w/src/model.rs"}"#,
                "out",
                &ChildIndex::default(),
            );
            style_of(&super::tool_headline_spans(
                &view,
                "read_file",
                "✓",
                theme.tool_result,
                &theme,
                false,
            ))
        };

        // The first four spans carry the same four concepts on every surface:
        // marker, verb, the muted scaffolding before the target, and the lit
        // target itself. Past that the shapes legitimately differ — a cemented
        // headline splits a path into directory, basename and scope, and a
        // mutation appends its line counts — so compare the shared prefix.
        assert!(rail.len() >= 4, "rail row shape: {rail:?}");
        assert!(cemented.len() >= 4, "cemented row shape: {cemented:?}");
        assert!(promoted.len() >= 4, "promoted row shape: {promoted:?}");
        for (at, part) in ["marker", "verb", "separator", "target"].iter().enumerate() {
            assert_eq!(rail[at], cemented[at], "{part}: rail vs cemented");
            assert_eq!(rail[at], promoted[at], "{part}: rail vs promoted");
        }

        // And the parts are actually distinguished, or the loop above would
        // pass on a row rendered entirely in one ink.
        let (verb_ink, verb_bold) = rail[1];
        let (separator_ink, separator_bold) = rail[2];
        let (target_ink, target_bold) = rail[3];
        assert!(
            verb_bold && target_bold,
            "verb and target carry weight: {rail:?}"
        );
        assert!(!separator_bold, "the separator does not: {rail:?}");
        assert_ne!(verb_ink, target_ink, "verb and target differ in ink");
        assert_ne!(
            separator_ink, target_ink,
            "separator and target differ in ink"
        );
    }

    /// A promoted edit's headline is inked like every other tool headline: the
    /// marker alone is green.
    ///
    /// The neighbouring test covers this function's *text*; that is why the
    /// whole line could stay green unnoticed. Ink needs its own assertion.
    #[test]
    fn a_promoted_edit_headline_inks_only_its_marker_green() {
        let theme = Theme::dark();
        let rendered = render_activity_receipt(&edit_activity(2), 120, &theme);
        let headline = &rendered[0];
        let inks = foregrounds(headline);
        assert_eq!(inks[0], Some(theme.tool_result), "marker: {inks:?}");
        assert_eq!(inks[1], Some(theme.status), "verb: {inks:?}");
        assert!(
            inks.contains(&Some(theme.assistant)),
            "the target needs an ink of its own: {inks:?}"
        );
        // Green appears once, on the marker, and once more on the `+2` it also
        // legitimately owns — never on the verb or the path between them.
        let text: String = headline.iter().map(|span| span.text()).collect();
        assert!(text.starts_with("✓ Edited  src/status.rs"), "{text:?}");
        for (at, ink) in inks.iter().enumerate().skip(1) {
            if *ink == Some(theme.tool_result) {
                assert!(
                    headline[at].text().trim_start().starts_with('+'),
                    "green outside the marker and the added count: {:?}",
                    headline[at].text()
                );
            }
        }
    }

    /// A promoted edit shows its diff, however long it is. The diff *is* the
    /// result of a mutation, so a row budget that collapses it lets a large edit
    /// reach the transcript as a line count and nothing else.
    #[test]
    fn promoted_edits_show_their_whole_diff() {
        let theme = Theme::dark();
        let rendered = |lines: usize| {
            render_activity_receipt(&edit_activity(lines), 120, &theme)
                .iter()
                .map(|row| row.iter().map(|span| span.text()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let small = rendered(2);
        assert!(small.iter().any(|line| line.contains("+line 0")));
        assert!(!small.iter().any(|line| line.contains("ctrl+o")));
        // The report's workspace-relative path, not the absolute argument.
        assert!(small[0].contains("src/status.rs"));
        assert!(!small.iter().any(|line| line.contains("/abs/root")));

        let large = rendered(400);
        assert!(
            !large.iter().any(|line| line.contains("ctrl+o")),
            "collapsed"
        );
        // Every insertion is present, first and last included.
        assert!(large.iter().any(|line| line.ends_with("+line 0")), "head");
        assert!(large.iter().any(|line| line.ends_with("+line 399")), "tail");
        assert!(large.len() >= small.len() + 398, "{} rows", large.len());
    }

    #[test]
    fn compact_activity_shell_rows_are_summarized_and_never_wrapped() {
        let command = "cd /Users/devajitasem/dev/worktrees/pluto-feat-ux_tool_call_reasoning_activity && cd pluto-cli && git commit -m \"fix(ui): render a uniformly consistent activity rail with stable rows\" | grep result | head -20";
        let activity = ActivityState {
            reasoning: ReasoningState::new(String::new()),
            calls: vec![ActivityCall {
                id: "shell".into(),
                name: "bash".into(),
                args: serde_json::json!({ "command": command }).to_string(),
                output: String::new(),
                status: Some(ToolStatus::Ok),
                workspace_root: None,
            }],
            preparing: None,
            heading: Some("Committing the fix.".into()),
        };
        let lines = render_activity_receipt(&activity, 40, &Theme::dark())
            .iter()
            .map(|row| row.iter().map(|span| span.text()).collect::<String>())
            .collect::<Vec<_>>();
        assert!(
            lines
                .iter()
                .all(|line| pluto_tui::geometry::str_width(line) <= 40)
        );
        assert!(lines.iter().any(|line| line.contains("git commit")));
        assert!(!lines.iter().any(|line| line.contains("cd /Users")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Committing the fix."))
        );
        assert_eq!(lines.len(), 3);
    }
}
