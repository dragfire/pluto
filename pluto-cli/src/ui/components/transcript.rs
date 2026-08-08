//! Transcript region: the committed scrollback plus the live tail. Stateless
//! view over `Screen::cemented` / `Screen::live`; no behavior.

use crate::theme::Theme;
use crate::ui::components::text::{styled, themed_wrapped, trim_trailing_blank_rows, wrap_text};
use crate::ui::components::{View, ViewContext};
use crate::ui::markdown::{self, Row};
use crate::ui::model::{CementedItem, LiveContent, LiveToolRow, Screen, ToolGroupMember, UiLayout};
use crate::ui::render::Span;
use crate::ui::toolview::{self, tool_view};
use crate::ui::view::Region;
use pluto_engine::agent::ToolStatus;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Terminal rows a reasoning block may occupy. Thinking is context, not the
/// answer: it gets a small fixed window that scrolls rather than an unbounded
/// share of the screen.
const REASONING_ROWS: usize = 3;

/// Gutter marker for the reasoning window, animated while the thought streams.
/// The frames rotate the three dots of `∴` rather than swapping in unrelated
/// glyphs, so the motion reads as one mark turning over — quieter than the tool
/// spinner, which is what a background activity should be. Frame 0 is the
/// resting shape every cemented block renders with.
const REASONING_FRAMES: [&str; 2] = ["∴", "∵"];

/// Ticks each reasoning frame holds. The tick drives the tool spinner at one
/// frame per tick; the marker moves at a quarter of that.
const REASONING_FRAME_TICKS: usize = 4;

/// Narrowest content width a transcript renders at, used only to answer the
/// width-free "can this reasoning ever be clipped?" question.
const MIN_TRANSCRIPT_WIDTH: u16 = 20;

/// Lays out the transcript: every rendered cemented item is a semantic block,
/// separated from the next rendered block (or live content) by one cement-owned
/// blank row.
pub struct TranscriptView;

impl View for TranscriptView {
    fn render(&self, ctx: &mut ViewContext) {
        // 1-based ordinal of each truncated tool in this frame, computed here
        // where the whole cemented list is visible (stable within the frame;
        // also the numbering `/expand <n>` uses — see render_tool).
        let mut truncated_seen = 0usize;
        let mut preceding_block_id = None;
        for item in &ctx.screen.cemented {
            let truncated_ordinal = item.content.is_expandable_tool().then(|| {
                truncated_seen += 1;
                truncated_seen
            });
            let spans = render_cemented_item(
                item,
                ctx.width,
                ctx.screen.tick,
                ctx.theme,
                ctx.screen.layout,
                truncated_ordinal,
            );
            if spans.is_empty() {
                continue;
            }
            if let Some(cement_id) = preceding_block_id {
                ctx.push_plain(Region::Cement, "", Some(cement_id));
            }
            for row in spans {
                ctx.push(Region::Cement, row, Some(item.id));
            }
            preceding_block_id = Some(item.id);
        }

        Self::render_live(ctx, preceding_block_id, true);
    }
}

impl TranscriptView {
    /// Render only volatile transcript content. Resize previews use this path
    /// so their cost and model access are independent of transcript length.
    pub(crate) fn render_live_only(ctx: &mut ViewContext) {
        let preceding = ctx.screen.cemented.last().map(|item| item.id);
        Self::render_live(ctx, preceding, false);
    }

    fn render_live(
        ctx: &mut ViewContext,
        preceding_block_id: Option<u64>,
        emit_history_separator: bool,
    ) {
        let mut live_spans = render_running(ctx.screen, ctx.width, ctx.theme);
        live_spans.extend(render_item(
            &ctx.screen.live,
            ctx.width,
            ctx.screen.tick,
            ctx.theme,
            ctx.screen.layout,
        ));
        if !live_spans.is_empty()
            && let Some(cement_id) = preceding_block_id
        {
            if emit_history_separator {
                ctx.push_plain(Region::Cement, "", Some(cement_id));
            }
            ctx.cement_live_separator = true;
        }
        for row in live_spans {
            ctx.push(Region::Live, row, None);
        }
    }
}

/// One `◌` row per in-flight tool call, in dispatch order — except where a
/// batch dispatched three or more calls to the same groupable tool, which
/// collapse to a single `◌ Reading 5 files…` row. `Screen::live_tool_rows`
/// owns that decision, including counting calls that have already settled but
/// not yet cemented, so the row does not tick down as results land.
pub(crate) fn render_running(screen: &Screen, width: u16, theme: &Theme) -> Vec<Row> {
    screen
        .live_tool_rows()
        .iter()
        .flat_map(|row| {
            let text = match row {
                LiveToolRow::Individual { name, args } => toolview::call_label(name, args),
                LiveToolRow::Group { name, count } => toolview::group_headline(name, *count, true),
            };
            rows(themed_wrapped(&format!("◌ {text}"), width, theme.tool_call))
        })
        .collect()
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
        LiveContent::ToolComplete { output, .. } => {
            render_tool(item, output, width, theme, layout, truncated_ordinal)
        }
        LiveContent::ToolExpanded { name, args, output } => {
            render_expanded_tool(name, args, output, width, theme)
        }
        LiveContent::ToolGroup { name, members } => {
            render_group(name, members, width, theme, truncated_ordinal)
        }
        LiveContent::ToolGroupExpanded { name, members } => {
            render_expanded_group(name, members, width, theme)
        }
        // Cemented reasoning is settled text: the marker stops animating, and
        // a clipped window earns its `ctrl+o` hint (offered only once thinking
        // is done — the hint would be a moving target mid-stream).
        LiveContent::Reasoning(text) if layout.shows_reasoning() => {
            render_reasoning(text, width, theme, None, true)
        }
        _ => render_item(&item.content, width, tick, theme, layout),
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
    let (color, marker) = match status {
        ToolStatus::Ok => (theme.tool_result, "✓"),
        ToolStatus::Err => (theme.error, "✗"),
    };
    let view = tool_view(name, args, output);
    let truncated = view.is_truncated();
    let ordinal = if truncated {
        format!(" #{}", truncated_ordinal.unwrap_or(0))
    } else {
        String::new()
    };
    let mut lines = themed_wrapped(
        &format!("{marker}{ordinal} {}", view.headline),
        width,
        color,
    );
    if layout.shows_tool_output() {
        let shown = if truncated {
            view.budget
        } else {
            view.lines.len()
        };
        lines.extend(view.spans(shown, body_width(width), theme));
    }
    if truncated {
        // The hint renders in BOTH layouts: zen hides the body but still needs
        // to signal that output exists and how to reach it. One muted line.
        let hidden = view.lines.len() - view.budget;
        let hint = format!("  … +{hidden} lines · ctrl+o to expand");
        lines.extend(themed_wrapped(&hint, width, theme.muted));
        return rows(lines);
    }
    rows(trim_trailing_blank_rows(lines))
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
) -> Vec<Row> {
    let view = tool_view(name, args, output);
    let mut lines = themed_wrapped(
        &format!("↳ {} — full output", view.headline),
        width,
        theme.tool_call,
    );
    lines.extend(view.spans(view.lines.len(), body_width(width), theme));
    rows(trim_trailing_blank_rows(lines))
}

/// Render a collapsed batch: one status row naming what the calls did, one
/// summary row naming what they did it to, and the expand hint.
///
/// ```text
/// ✓ #1 Read 5 files
///   src/main.rs, src/lib.rs, src/ui/mod.rs, +2 more
///   … 5 outputs · ctrl+o to expand
/// ```
///
/// Unconditionally `✓`: only successful calls are ever folded into a group, so
/// a failure keeps its own `✗` row and cannot hide behind this one.
///
/// Takes no `UiLayout`, unlike `render_tool`. The target row is summary, not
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
    let ordinal = format!(" #{}", truncated_ordinal.unwrap_or(0));
    let headline = toolview::group_headline(name, members.len(), false);
    let mut lines = themed_wrapped(&format!("✓{ordinal} {headline}"), width, theme.tool_result);
    let targets = toolview::group_targets(name, members.iter().map(|m| m.args.as_str()));
    lines.extend(themed_wrapped(&format!("  {targets}"), width, theme.muted));
    let hint = format!("  … {} outputs · ctrl+o to expand", members.len());
    lines.extend(themed_wrapped(&hint, width, theme.muted));
    rows(lines)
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
    let mut lines = themed_wrapped(
        &format!("↳ {headline} — full output"),
        width,
        theme.tool_call,
    );
    for member in members {
        let view = tool_view(name, &member.args, &member.output);
        lines.extend(themed_wrapped(
            &format!("  ✓ {}", view.headline),
            width,
            theme.tool_result,
        ));
        lines.extend(view.spans(view.lines.len(), body_width(width), theme));
    }
    rows(trim_trailing_blank_rows(lines))
}

/// Render reasoning as a fixed-height window over the wrapped text: at most
/// `REASONING_ROWS` rows, holding the *last* ones, so a long thought scrolls
/// past in place instead of pushing the rest of the transcript around. Every
/// row is indented two columns, with the `∴` marker in the gutter of the first
/// shown row — the marker belongs to the window, not to the text, so it stays
/// visible once the opening rows have scrolled off.
///
/// `tick` animates that marker while the thought is still streaming (`None`
/// once cemented — settled rows must render identically every frame, since
/// scrollback is written once). `hint` appends the `ctrl+o` affordance when the
/// window actually clipped something.
fn render_reasoning(
    text: &str,
    width: u16,
    theme: &Theme,
    tick: Option<usize>,
    hint: bool,
) -> Vec<Row> {
    let wrapped = reasoning_rows(text, body_width(width));
    let hidden = wrapped.len().saturating_sub(REASONING_ROWS);
    let marker = match tick {
        Some(tick) => REASONING_FRAMES[(tick / REASONING_FRAME_TICKS) % REASONING_FRAMES.len()],
        None => REASONING_FRAMES[0],
    };
    let mut spans: Vec<Span> = wrapped[hidden..]
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let gutter = if index == 0 {
                format!("{marker} ")
            } else {
                "  ".to_string()
            };
            styled(&format!("{gutter}{row}"), theme.reasoning)
        })
        .collect();
    if hint && hidden > 0 {
        spans.extend(themed_wrapped(
            &format!("  … +{hidden} lines · ctrl+o to expand"),
            width,
            theme.muted,
        ));
    }
    rows(spans)
}

/// Render a reasoning block the user asked to see in full: the whole thought
/// from its beginning, under a header that ties it back to the window above.
fn render_expanded_reasoning(text: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let mut spans = themed_wrapped("↳ thinking — full text", width, theme.muted);
    spans.extend(
        reasoning_rows(text, body_width(width))
            .iter()
            .map(|row| styled(&format!("  {row}"), theme.reasoning)),
    );
    rows(spans)
}

/// Reasoning text wrapped to `width`, with trailing blank rows dropped —
/// streamed chunks routinely end on a newline, and a window that spent a row on
/// it would show two lines of thought instead of three.
fn reasoning_rows(text: &str, width: u16) -> Vec<String> {
    let mut rows = wrap_text(text, width);
    while matches!(rows.last(), Some(row) if row.trim().is_empty()) {
        rows.pop();
    }
    rows
}

/// Whether the reasoning window can clip `text` — the width-free question
/// `Screen` asks before offering `ctrl+o` (see
/// `LiveContent::is_clippable_reasoning`). Wrapping is monotonic in width, so
/// measuring at the narrowest width a transcript renders at answers "at any
/// width" for the negative case.
pub(crate) fn reasoning_may_clip(text: &str) -> bool {
    reasoning_rows(text, body_width(MIN_TRANSCRIPT_WIDTH)).len() > REASONING_ROWS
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

/// Renders live or simple (non-collapsible) content.
pub(crate) fn render_item(
    item: &LiveContent,
    width: u16,
    tick: usize,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<Row> {
    match item {
        LiveContent::Empty => Vec::new(),
        LiveContent::Spinner { label } => rows(themed_wrapped(
            &format!("{} {}…", SPINNER_FRAMES[tick % SPINNER_FRAMES.len()], label),
            width,
            theme.assistant,
        )),
        // Markdown arrives as semantic rows of styled spans, themed and wrapped
        // in one pass (`ui::markdown`) — not as opaque pre-styled ANSI.
        LiveContent::Markdown(source) => markdown::render(source, width, theme),
        LiveContent::Reasoning(text) if !layout.shows_reasoning() => Vec::new(),
        LiveContent::Reasoning(text) => render_reasoning(text, width, theme, Some(tick), false),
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
        LiveContent::Error(message) => {
            rows(themed_wrapped(&format!("✗ {message}"), width, theme.error))
        }
        LiveContent::Echo(text) => rows(themed_wrapped(&format!("› {text}"), width, theme.user)),
    }
}
