//! Transcript region: the committed scrollback plus the live tail. Stateless
//! view over `Screen::cemented` / `Screen::live`; no behavior.

use crate::theme::Theme;
use crate::ui::components::header::{render_session_header, render_session_update};
use crate::ui::components::text::{
    styled, styled_bold, themed_wrapped, trim_trailing_blank_rows, truncate_plain, wrap_styled,
    wrap_text,
};
use crate::ui::components::{View, ViewContext};
use crate::ui::geometry::str_width;
use crate::ui::markdown::{self, Row};
use crate::ui::model::{
    CementedItem, LiveContent, LiveToolRow, Rail, Screen, ToolGroupMember, UiLayout,
};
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

/// Columns the turn rail's gutter occupies (`│ `). Taken off the content width,
/// so a railed block wraps inside its rail instead of under it.
const RAIL_WIDTH: u16 = 2;

/// Column a call's target starts at, measured from after the status marker, so
/// a turn's rows line up instead of stepping in and out with the length of each
/// verb. `Searched` is the longest verb; the rest is [`TARGET_GAP`].
const VERB_COLUMN: usize = 10;

/// Least whitespace between a headline and the target it introduces.
const TARGET_GAP: usize = 2;

/// Blank columns kept between a headline and the right-margin ordinal. Below
/// this the two read as one string, so the ordinal is dropped instead — it is
/// an `/expand` handle, not content, and it may never push the headline around.
const ORDINAL_GAP: usize = 2;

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
            let spans = render_cemented_block(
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
            // A rail is one visual unit: the usual block separator would cut
            // its gutter in half.
            if let Some(cement_id) = preceding_block_id.filter(|_| !item.continues_rail()) {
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
        let mut live_spans = render_running(ctx.screen, ctx.width, ctx.screen.tick, ctx.theme);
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

/// One spinner row per in-flight tool call, in dispatch order — except where a
/// batch dispatched three or more calls to the same groupable tool, which
/// collapse to a single `⠹ Reading 5 files…` row. `Screen::live_tool_rows`
/// owns that decision, including counting calls that have already settled but
/// not yet cemented, so the row does not tick down as results land.
///
/// The marker animates on [`SPINNER_FRAMES`], the same cycle the `Thinking`
/// label turns on, because these rows *replace* that label: `on_tool_started`
/// empties the live region, so a static marker here would stop the only moving
/// thing on screen at the exact moment the work started. A long call — a
/// `write_file` of a large file, a `bash` that builds — would then be
/// indistinguishable from a hung UI.
pub(crate) fn render_running(screen: &Screen, width: u16, tick: usize, theme: &Theme) -> Vec<Row> {
    let frame = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
    screen
        .live_tool_rows()
        .iter()
        .flat_map(|row| {
            let text = match row {
                LiveToolRow::Individual { name, args } => toolview::call_label(name, args),
                LiveToolRow::Group { name, count } => toolview::group_headline(name, *count, true),
            };
            rows(themed_wrapped(
                &format!("{frame} {text}"),
                width,
                theme.tool_call,
            ))
        })
        .collect()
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
        LiveContent::SessionHeader {
            session_id,
            model,
            tip,
        } => render_session_header(session_id, model, tip, width, theme),
        LiveContent::SessionUpdate(message) => render_session_update(message, width, theme),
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
        LiveContent::Reasoning(reasoning) if layout.shows_reasoning() => {
            render_reasoning(reasoning.text(), width, theme, None, true)
        }
        // The zen headline is volatile status. Settled reasoning stays hidden
        // unless the user explicitly expands it.
        LiveContent::Reasoning(_) => Vec::new(),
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
/// Only the status marker carries the status color. The headline used to be one
/// full-width green run, which made every successful call shout as loudly as the
/// one failure among them and left nothing to distinguish the file that was read
/// from the fact that it was read. Now the verb takes the tool accent in its own
/// column, the directory recedes, and the basename is lit — so a column of calls
/// reads its actions down the left edge and its targets down the basename.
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

    let mut headline = vec![styled(&format!("{marker} "), color)];
    // What sits in the left column. A verb where one exists, otherwise the
    // tool's own name — `bash` has no verb, since its command is the thing
    // worth reading, but the name still belongs in the column or the targets
    // of a mixed turn stop lining up under one another. A mutation is the one
    // exemption: its headline is a unit (see `toolview::is_mutation`).
    let verb = toolview::call_verb(name);
    let label = verb.or_else(|| (!toolview::is_mutation(name)).then_some(name));
    match label {
        Some(label) => {
            // Elided, not whole: a cemented row is a headline, and an unbounded
            // `bash` command wraps over the result it introduces. The full
            // command stays in the `ToolExpanded` companion.
            let target = toolview::call_target(name, args).elided();
            // A real verb (`Read`, `Listed`) pops in the tool accent; a bare
            // name (`bash`) stays muted, its command being the thing worth
            // reading in that row.
            if verb.is_some() {
                headline.push(styled_bold(&pad(label, VERB_COLUMN), theme.tool_call));
            } else {
                headline.push(styled(&pad(label, VERB_COLUMN), theme.muted));
            }
            headline.push(styled(&target.directory, theme.muted));
            headline.push(styled_bold(&target.name, theme.assistant));
            headline.push(styled(&target.scope, theme.muted));
        }
        None => headline.push(styled(&view.headline, theme.assistant)),
    }
    // What the call amounted to, beside what it was called on: `Listed tests —
    // 3 entries`. Muted, because it qualifies the target rather than naming it.
    if let Some(detail) = &view.detail {
        headline.push(styled(&format!(" — {detail}"), theme.muted));
    }
    if truncated && let Some(ordinal) = truncated_ordinal {
        push_ordinal(&mut headline, ordinal, width, theme);
    }
    let mut body: Vec<Row> = Vec::new();
    let mut rows: Vec<Row> = wrap_styled(&headline, width);
    if layout.shows_tool_output() {
        let shown = if truncated { view.budget() } else { view.len() };
        body.extend(view.rows(shown, body_width(width), theme));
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

/// Pad `text` out to `columns`, never leaving less than [`TARGET_GAP`] after it
/// — a headline wider than the column (`Read 4 files`) gives up the alignment
/// rather than colliding with the target it introduces.
fn pad(text: &str, columns: usize) -> String {
    let width = str_width(text) as usize;
    format!(
        "{text}{}",
        " ".repeat(columns.saturating_sub(width).max(TARGET_GAP))
    )
}

/// Render a group headline (`Read 4 files`) as spans: the verb in the tool
/// accent, the count in `muted`, padded collectively to `columns` so the
/// targets line up under an individual call's verb. Padding is applied to the
/// unit as a whole with `pad`'s invariant (a headline wider than the column
/// still leaves [`TARGET_GAP`]), never between the parts, so the split never
/// shifts the targets.
fn group_headline_spans(headline: &str, columns: usize, theme: &Theme) -> Vec<Span> {
    let Some((verb, rest)) = headline.split_once(' ') else {
        return vec![styled(&pad(headline, columns), theme.muted)];
    };
    let rest = format!(" {rest}");
    let width = (str_width(verb) + str_width(&rest)) as usize;
    vec![
        styled_bold(verb, theme.tool_call),
        styled(&rest, theme.muted),
        styled(
            &" ".repeat(columns.saturating_sub(width).max(TARGET_GAP)),
            theme.muted,
        ),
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
) -> Vec<Row> {
    let view = tool_view(name, args, output);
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
/// The headline sits in the same verb column an individual call's does, so a
/// group inside a turn lines up with the rows around it — a group is one call
/// row that happens to name four files, not a differently shaped block.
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
    summary.extend(group_headline_spans(&headline, VERB_COLUMN, theme));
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
        let view = tool_view(name, &member.args, &member.output);
        lines.extend(rows(themed_wrapped(
            &format!("  ✓ {}", view.headline_with_detail()),
            width,
            theme.tool_result,
        )));
        lines.extend(view.rows(view.len(), body_width(width), theme));
    }
    trim_trailing_blank_rows(lines)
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
        // Session records are cement-only. Keeping them out of the live
        // renderer makes that invariant explicit.
        LiveContent::SessionHeader { .. } | LiveContent::SessionUpdate { .. } => Vec::new(),
        LiveContent::Empty => Vec::new(),
        LiveContent::Spinner { label } => {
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
            render_reasoning(reasoning.text(), width, theme, Some(tick), false)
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
        LiveContent::Error(message) => {
            rows(themed_wrapped(&format!("✗ {message}"), width, theme.error))
        }
        // A muted remark, so it reads as the system noting the turn said
        // nothing rather than as assistant content that faded out.
        LiveContent::Notice(message) => rows(themed_wrapped(message, width, theme.muted)),
        LiveContent::Echo(text) => rows(themed_wrapped(&format!("› {text}"), width, theme.user)),
    }
}

#[cfg(test)]
mod tests {
    use super::{group_headline_spans, pad, render_item};
    use crate::theme::Theme;
    use crate::ui::model::{LiveContent, UiLayout};

    /// The verb gets its own accent but keeps the count and the trailing pad on
    /// the same width budget `pad` reserves, so a split never shifts the targets
    /// the column introduces.
    #[test]
    fn group_headline_splits_verb_from_count_and_preserves_padding() {
        let theme = Theme::dark();

        // The concatenated text is byte-identical to `pad` of the whole
        // headline — the split only re-inks the parts, it never re-pads them.
        let spans = group_headline_spans("Read 4 files", 10, &theme);
        let concat: String = spans.iter().map(|s| s.text()).collect();
        assert_eq!(concat, pad("Read 4 files", 10));
        assert_eq!(concat, "Read 4 files  ");
        // Verb is accent, count and pad recede.
        assert_eq!(spans[0].text(), "Read");

        // A headline whose count/reste keeps it under the column pads up to it.
        let spans = group_headline_spans("Read 1 file", 10, &theme);
        let concat: String = spans.iter().map(|s| s.text()).collect();
        assert_eq!(concat, pad("Read 1 file", 10));
        assert_eq!(concat, "Read 1 file  ");
    }

    #[test]
    fn zen_keeps_the_thinking_label_static_across_ticks() {
        let spinner = LiveContent::Spinner {
            label: "Thinking".to_string(),
        };
        let theme = Theme::dark();
        let zen_initial = render_item(&spinner, 80, 0, &theme, UiLayout::Zen);
        let zen_next = render_item(&spinner, 80, 1, &theme, UiLayout::Zen);
        assert_eq!(zen_initial, zen_next);

        let transcript_initial = render_item(&spinner, 80, 0, &theme, UiLayout::Transcript);
        let transcript_next = render_item(&spinner, 80, 1, &theme, UiLayout::Transcript);
        assert_ne!(transcript_initial, transcript_next);
    }
}
