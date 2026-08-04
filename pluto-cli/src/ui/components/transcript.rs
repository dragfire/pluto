//! Transcript region: the committed scrollback plus the live tail. Stateless
//! view over `Screen::cemented` / `Screen::live`; no behavior.

use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::components::text::{styled, take_lines, themed_wrapped, wrap_text};
use crate::ui::components::{View, ViewContext};
use crate::ui::model::{CementedItem, LiveContent, MAX_TOOL_BODY_LINES, UiLayout};
use crate::ui::render::Span;
use crate::ui::view::Region;
use pluto_engine::agent::ToolStatus;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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
            let truncated_ordinal = match &item.content {
                LiveContent::ToolComplete { output, .. }
                    if output.lines().count() > MAX_TOOL_BODY_LINES =>
                {
                    truncated_seen += 1;
                    Some(truncated_seen)
                }
                _ => None,
            };
            let spans = render_cemented_item(
                item,
                ctx.width,
                ctx.screen.tick,
                ctx.skin,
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
            for span in spans {
                ctx.push(Region::Cement, vec![span], Some(item.id));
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
        let live_spans = render_item(
            &ctx.screen.live,
            ctx.width,
            ctx.screen.tick,
            ctx.skin,
            ctx.theme,
            ctx.screen.layout,
        );
        if !live_spans.is_empty()
            && let Some(cement_id) = preceding_block_id
        {
            if emit_history_separator {
                ctx.push_plain(Region::Cement, "", Some(cement_id));
            }
            ctx.cement_live_separator = true;
        }
        for span in live_spans {
            ctx.push(Region::Live, vec![span], None);
        }
    }
}

pub(crate) fn render_cemented_item(
    item: &CementedItem,
    width: u16,
    tick: usize,
    skin: &MadSkin,
    theme: &Theme,
    layout: UiLayout,
    truncated_ordinal: Option<usize>,
) -> Vec<Span> {
    match &item.content {
        LiveContent::ToolComplete { output, .. } => {
            render_tool(item, output, width, theme, layout, truncated_ordinal)
        }
        LiveContent::ToolExpanded { name, args, output } => {
            render_expanded_tool(name, args, output, width, theme)
        }
        _ => render_item(&item.content, width, tick, skin, theme, layout),
    }
}

/// Render a completed tool call as plain text (summary + output body) that
/// scrolls into the terminal transcript, like Claude/Codex. Bodies longer than
/// `MAX_TOOL_BODY_LINES` are truncated at render time with an expand hint; the
/// rest is reachable via `/expand` / `ctrl+o`, which cements a NEW `ToolExpanded`
/// item (the truncated original is never mutated).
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
) -> Vec<Span> {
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
    let total_lines = output.lines().count();
    if total_lines > MAX_TOOL_BODY_LINES {
        let ordinal = truncated_ordinal.unwrap_or(0);
        let summary = format!("{marker} #{ordinal} {name}({args})");
        let mut lines = themed_wrapped(&summary, width, color);
        if layout.shows_tool_output() {
            let body_width = width.saturating_sub(2).max(1);
            for line in wrap_text(&take_lines(output, MAX_TOOL_BODY_LINES), body_width) {
                lines.push(styled(&format!("  {line}"), theme.muted));
            }
        }
        // The hint renders in BOTH layouts: zen hides the body but still needs
        // to signal that output exists and how to reach it. One muted line.
        let hidden = total_lines - MAX_TOOL_BODY_LINES;
        let hint = format!("  … +{hidden} lines · ctrl+o to expand");
        lines.extend(themed_wrapped(&hint, width, theme.muted));
        return lines;
    }
    let summary = format!("{marker} {name}({args})");
    let mut lines = themed_wrapped(&summary, width, color);
    if layout.shows_tool_output() && !output.is_empty() {
        let body_width = width.saturating_sub(2).max(1);
        for line in wrap_text(output, body_width) {
            lines.push(styled(&format!("  {line}"), theme.muted));
        }
    }
    lines
}

/// Render a `ToolExpanded` cemented item: header `↳ {name}({args}) — full
/// output` in `theme.tool_call`, then the full output body with the usual
/// 2-space muted indent. Renders in BOTH layouts — the explicit user request
/// overrides zen's summary-only rule (all width-bound invariants still hold;
/// everything goes through `themed_wrapped`/`styled`).
fn render_expanded_tool(
    name: &str,
    args: &str,
    output: &str,
    width: u16,
    theme: &Theme,
) -> Vec<Span> {
    let mut lines = themed_wrapped(
        &format!("↳ {name}({args}) — full output"),
        width,
        theme.tool_call,
    );
    let body_width = width.saturating_sub(2).max(1);
    for line in wrap_text(output, body_width) {
        lines.push(styled(&format!("  {line}"), theme.muted));
    }
    lines
}

/// Renders live or simple (non-collapsible) content.
pub(crate) fn render_item(
    item: &LiveContent,
    width: u16,
    tick: usize,
    skin: &MadSkin,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<Span> {
    match item {
        LiveContent::Empty => Vec::new(),
        LiveContent::Spinner { label } => themed_wrapped(
            &format!("{} {}…", SPINNER_FRAMES[tick % SPINNER_FRAMES.len()], label),
            width,
            theme.assistant,
        ),
        LiveContent::Markdown(markdown) => {
            if markdown.is_empty() {
                return Vec::new();
            }
            // termimad output is an opaque, already-styled ANSI fragment —
            // carry it as verbatim `RawAnsi` lines. Styling is intentionally
            // not decomposed into `Style`/`Span` yet (see `render::Span`).
            let rendered = skin.text(markdown, Some(width as usize)).to_string();
            let mut lines = rendered.split('\n').map(Span::raw_ansi).collect::<Vec<_>>();
            while lines.last().is_some_and(|span| {
                crate::ui::components::text::strip_ansi(span.text())
                    .trim()
                    .is_empty()
            }) {
                lines.pop();
            }
            lines
        }
        LiveContent::Reasoning(text) if !layout.shows_reasoning() => Vec::new(),
        LiveContent::Reasoning(text) => {
            themed_wrapped(&format!("∴ {text}"), width, theme.reasoning)
        }
        LiveContent::ToolRunning { name, args } => {
            themed_wrapped(&format!("◌ {name}({args})"), width, theme.tool_call)
        }
        LiveContent::ToolComplete { .. } => unreachable!("tools render via render_tool"),
        LiveContent::ToolExpanded { .. } => {
            unreachable!("expanded tools render via render_expanded_tool")
        }
        LiveContent::Error(message) => themed_wrapped(&format!("✗ {message}"), width, theme.error),
        LiveContent::Echo(text) => themed_wrapped(&format!("› {text}"), width, theme.user),
    }
}
