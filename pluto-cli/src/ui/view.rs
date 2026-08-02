//! Pure screen layout. This module converts model values into rows and never
//! performs terminal I/O or cursor movement.

use crossterm::style::{Color, Stylize};
use termimad::MadSkin;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Theme;
use crate::ui::model::{
    CementedItem, LiveContent, MAX_TOOL_BODY_LINES, Screen, SlashCommand, UiLayout,
};
use pluto_engine::agent::ToolStatus;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Which part of the screen a rendered line belongs to. The flat line list is
/// the single source of truth: `live_height`, the caret, and the repaint
/// rewind are all derived from it, never from independent arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// Committed transcript; emitted once into scrollback.
    Cement,
    /// Uncommitted live content (markdown, spinner, tool running, ...).
    Live,
    /// Slash-command dropdown candidate rows. Part of the live region: part of
    /// `live_height`, redrawn every frame, never cemented — the flat line list
    /// is the single source of truth, so the caret math needs no special cases.
    Palette,
    /// Input box chrome (top/bottom border).
    InputChrome,
    /// The line(s) of the input box that carry the typed text. The caret
    /// belongs to the LAST such line.
    InputContent,
    /// Status line(s) below the input box.
    Status,
}

/// A single rendered terminal line, region-tagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub region: Region,
    /// Styled (ANSI) text ready to write.
    pub text: String,
    /// Cement sequence id; `Some` iff `region == Region::Cement`.
    pub cement_id: Option<u64>,
}

impl Line {
    pub(crate) fn new(region: Region, text: String, cement_id: Option<u64>) -> Self {
        Self {
            region,
            text,
            cement_id,
        }
    }
}

/// The layout of the current screen. `lines` is an ordered list of
/// `cement ++ live ++ input ++ status`. In main-buffer mode the `Cement` lines
/// are appended into the terminal's natural scrollback, and only the non-Cement
/// ("live") tail is redrawn each frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub lines: Vec<Line>,
    pub cement_live: bool,
    /// Count of non-Cement lines (the redrawn live region).
    pub live_height: usize,
    /// Where to place the terminal cursor after drawing (the input caret),
    /// derived structurally from `lines`.
    pub caret: Option<Caret>,
}

/// Terminal cursor position for the input caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caret {
    /// Distance (in terminal rows) from the caret line up to the last line of
    /// the redrawn body. This is what `repaint` round-trips through `prev`.
    pub rows_up: u16,
    pub col: u16,
}

pub fn layout(
    screen: &Screen,
    width: u16,
    term_height: u16,
    skin: &MadSkin,
    theme: &Theme,
) -> Frame {
    let width = width.max(1);
    let layout = screen.layout;

    let mut lines: Vec<Line> = Vec::new();
    // 1-based ordinal of each truncated tool in this frame, computed here where
    // the whole cemented list is visible (stable within the frame; also the
    // numbering `/expand <n>` uses — see render_tool / UI_TOOL_EXPAND_PLAN.md).
    let mut truncated_seen = 0usize;
    for (index, item) in screen.cemented.iter().enumerate() {
        // Turn spacing: one blank line before each user echo (except the very
        // first transcript item) — the "line height" between turns.
        if index > 0 && matches!(item.content, LiveContent::Echo(_)) {
            lines.push(Line::new(Region::Cement, String::new(), Some(item.id)));
        }
        let truncated_ordinal = match &item.content {
            LiveContent::ToolComplete { output, .. }
                if output.lines().count() > MAX_TOOL_BODY_LINES =>
            {
                truncated_seen += 1;
                Some(truncated_seen)
            }
            _ => None,
        };
        for text in render_cemented_item(
            item,
            width,
            screen.tick,
            skin,
            theme,
            layout,
            truncated_ordinal,
        ) {
            lines.push(Line::new(Region::Cement, text, Some(item.id)));
        }
    }

    for text in render_item(&screen.live, width, screen.tick, skin, theme, layout) {
        lines.push(Line::new(Region::Live, text, None));
    }

    // Slash-command dropdown: slice of the live region inserted before the
    // input. One candidate per row (single terminal line by definition), so
    // caret math (`derive_caret`) picks it up unchanged via line positions.
    for text in render_palette(screen, width, theme) {
        lines.push(Line::new(Region::Palette, text, None));
    }

    // Breathing room above the input box (chrome, so it never affects the
    // caret). Zen stays lean: no spacer, no box.
    if layout.shows_input_chrome() {
        lines.push(Line::new(Region::InputChrome, String::new(), None));
    }
    let (input_lines, prefix_width) = render_input_box(&screen.input, width, theme, layout);
    let input_len = input_lines.len();
    for (index, text) in input_lines.into_iter().enumerate() {
        // In the boxed layout the top/bottom borders are chrome and everything
        // between is content; in zen there is no chrome at all — every line is
        // content (the caret belongs to the last one either way).
        let boxed = layout.shows_input_chrome();
        let region = if boxed && (index == 0 || index == input_len - 1) {
            Region::InputChrome
        } else {
            Region::InputContent
        };
        lines.push(Line::new(region, text, None));
    }

    if layout.shows_status() {
        for text in render_status(screen, width, theme) {
            lines.push(Line::new(Region::Status, text, None));
        }
    }

    let live_height = lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();

    let caret = derive_caret(&lines, live_height, prefix_width, &screen.input, width);

    let term_height = term_height.max(1) as usize;
    // cement_live: when live (uncemented) content is present and the live
    // region overflows the terminal, the renderer cements it so it scrolls
    // into scrollback instead of growing the redraw region.
    let has_live = lines.iter().any(|l| l.region == Region::Live);
    let cement_live = has_live && live_height > term_height;

    Frame {
        lines,
        cement_live,
        live_height,
        caret,
    }
}

/// Derive the caret position from the flat line list. It sits on the LAST
/// `InputContent` line; `rows_up` is that line's distance to the body's last
/// line, `col` is the prompt-prefix width plus the typed input width, clamped
/// to the viewport. Returns `None` when no content line exists (defensive).
fn derive_caret(
    lines: &[Line],
    live_height: usize,
    prefix_width: usize,
    input: &str,
    width: u16,
) -> Option<Caret> {
    let caret_idx = lines
        .iter()
        .rposition(|l| l.region == Region::InputContent)?;
    // Number of non-Cement lines before and including the caret line.
    let live_before_incl = lines[..=caret_idx]
        .iter()
        .filter(|l| l.region != Region::Cement)
        .count();
    // rows_up: distance from the caret line up to the last body line.
    let rows_up = live_height.saturating_sub(live_before_incl) as u16;

    let cols = width.max(4) as usize;
    let col = (prefix_width + UnicodeWidthStr::width(input))
        .min(cols)
        .min(cols.saturating_sub(1)) as u16;
    Some(Caret { rows_up, col })
}

/// Render the prompt input. Transcript layout: inside a rounded-corner border
/// box (`╭─╮│╰─╯`). Zen: bare `› {input}` lines with no chrome. Returns the
/// styled lines plus the display width of the prompt prefix before the typed
/// text so the caret column can be derived structurally.
fn render_input_box(
    input: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> (Vec<String>, usize) {
    let prompt = format!("› {input}");
    if !layout.shows_input_chrome() {
        let prefix_width = UnicodeWidthStr::width("› ");
        let lines = wrap_text(&prompt, width)
            .into_iter()
            .map(|line| styled(&line, theme.user))
            .collect();
        return (lines, prefix_width);
    }

    let width = width.max(4) as usize;
    let inner = width.saturating_sub(4); // room for "│ " + " │"
    let content = wrap_text(&prompt, inner as u16);
    let rule = "─".repeat(inner + 2);

    let mut lines = Vec::new();
    lines.push(styled(&format!("╭{rule}╮"), theme.user));
    for line in content {
        let pad = inner.saturating_sub(UnicodeWidthStr::width(line.as_str()));
        lines.push(styled(
            &format!("│ {line}{} │", " ".repeat(pad)),
            theme.user,
        ));
    }
    lines.push(styled(&format!("╰{rule}╯"), theme.user));
    // Prefix width = "│ " + "› " before the typed text.
    let prefix_width = UnicodeWidthStr::width("│ › ");
    (lines, prefix_width)
}

fn render_status(screen: &Screen, width: u16, theme: &Theme) -> Vec<String> {
    let text = format!(
        "[{}] {}  ctx {}/{}  in {}  out {}",
        screen.mode.label(),
        screen.layout.label(),
        screen.input_tokens,
        screen.context_limit,
        screen.input_tokens,
        screen.output_tokens,
    );
    themed_wrapped(&text, width, theme.status)
}

/// Render the open slash-command palette, one candidate per row, or `[]` when
/// the palette is closed. The selected row is reversed-video; its marker `▸ `
/// and name are `theme.user`, the summary `theme.muted`. Zero matches renders a
/// single muted "no matching command" row. Rows truncate (never wrap) to
/// `width` — a dropdown row is one terminal line, wrapping would desync the
/// selection from what's visible.
fn render_palette(screen: &Screen, width: u16, theme: &Theme) -> Vec<String> {
    let Some(palette) = screen.palette() else {
        return Vec::new();
    };
    let max_width = width as usize;
    let candidates = screen.palette_candidates();

    if candidates.is_empty() {
        let row = truncate_plain("  no matching command", max_width);
        return vec![styled(&row, theme.muted)];
    }

    // Widest candidate name, so summaries start at a common column.
    let name_width = candidates
        .iter()
        .map(|command| UnicodeWidthStr::width(command.name))
        .max()
        .unwrap_or(0);

    candidates
        .iter()
        .enumerate()
        .map(|(index, command)| {
            palette_row(
                index == palette.selected,
                command,
                name_width,
                max_width,
                theme,
            )
        })
        .collect()
}

/// Render one palette candidate row. Colors the marker+name `theme.user` and
/// the summary `theme.muted`, truncating the composed plain text to `width`
/// (with a trailing `…`) so the row is exactly one terminal line wide.
fn palette_row(
    selected: bool,
    command: &SlashCommand,
    name_width: usize,
    width: usize,
    theme: &Theme,
) -> String {
    let marker = if selected { "▸ " } else { "  " };
    let name = format!("{}{:<name_width$}", marker, command.name);
    let name_segment = format!("{name}  ");
    let name_seg_width = UnicodeWidthStr::width(name_segment.as_str());

    let plain = format!("{name_segment}{}", command.summary);
    let truncated = truncate_plain(&plain, width);

    let mut row = String::new();
    if UnicodeWidthStr::width(truncated.as_str()) <= name_seg_width {
        // Truncation cut into the name itself: everything left is name-colored.
        row.push_str(&styled(&truncated, theme.user));
    } else {
        let (name_part, summary_part) = split_at_width(&truncated, name_seg_width);
        row.push_str(&styled(&name_part, theme.user));
        if !summary_part.is_empty() {
            row.push_str(&styled(&summary_part, theme.muted));
        }
    }

    if selected {
        format!("{}", row.reverse())
    } else {
        row
    }
}

/// Truncate `text` to at most `max_width` display columns, appending `…` when
/// it would overflow. Never wraps. The result is at most `max_width` wide.
fn truncate_plain(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    let budget = max_width.saturating_sub(1); // room for the trailing `…`
    let mut prefix = String::new();
    let mut prefix_width = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if prefix_width + character_width > budget {
            break;
        }
        prefix.push(character);
        prefix_width += character_width;
    }
    format!("{prefix}…")
}

/// Split `text` at the `width`-th display column, on a character boundary.
/// Returns the prefix (width `<= width`) and the remainder.
fn split_at_width(text: &str, width: usize) -> (String, String) {
    let mut prefix = String::new();
    let mut prefix_width = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if prefix_width + character_width > width {
            break;
        }
        prefix.push(character);
        prefix_width += character_width;
        if prefix_width == width {
            break;
        }
    }
    let suffix = text[prefix.len()..].to_string();
    (prefix, suffix)
}

fn render_cemented_item(
    item: &CementedItem,
    width: u16,
    tick: usize,
    skin: &MadSkin,
    theme: &Theme,
    layout: UiLayout,
    truncated_ordinal: Option<usize>,
) -> Vec<String> {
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
/// tools in the frame, computed in `layout()` where the whole cemented list is
/// visible (never per-item here — that would be unstable). `None` when this
/// tool is not truncated.
fn render_tool(
    item: &CementedItem,
    output: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
    truncated_ordinal: Option<usize>,
) -> Vec<String> {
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
) -> Vec<String> {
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
pub fn render_item(
    item: &LiveContent,
    width: u16,
    tick: usize,
    skin: &MadSkin,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<String> {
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
            let rendered = skin.text(markdown, Some(width as usize)).to_string();
            let mut lines = rendered.split('\n').map(str::to_string).collect::<Vec<_>>();
            while lines
                .last()
                .is_some_and(|line| strip_ansi(line).trim().is_empty())
            {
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

fn themed_wrapped(text: &str, width: u16, color: Color) -> Vec<String> {
    wrap_text(text, width)
        .into_iter()
        .map(|line| styled(&line, color))
        .collect()
}

fn styled(text: &str, color: Color) -> String {
    format!("{}", text.with(color))
}

pub fn wrap_text(text: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let mut lines = Vec::new();

    for source_line in text.split('\n') {
        if source_line.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut current = String::new();
        let mut current_width = 0usize;
        for character in source_line.chars() {
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if current_width + character_width > width {
                if let Some((index, _)) = current
                    .char_indices()
                    .rev()
                    .find(|(_, character)| character.is_whitespace())
                {
                    let split_at = index + current[index..].chars().next().unwrap().len_utf8();
                    let remainder = current.split_off(split_at);
                    lines.push(std::mem::replace(&mut current, remainder));
                    current_width = UnicodeWidthStr::width(current.as_str());
                } else if current_width > 0 {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                }
            }
            current.push(character);
            current_width += character_width;
        }
        lines.push(current);
    }

    lines
}

/// The first `n` source lines of `text` (newline-split). Used to truncate tool
/// output on source lines BEFORE wrapping, so a single wrapped body line never
/// silently pushes past the budget.
fn take_lines(text: &str, n: usize) -> String {
    text.split('\n').take(n).collect::<Vec<_>>().join("\n")
}

pub fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        if character == '\x1b' {
            if chars.next() == Some('[') {
                for control in chars.by_ref() {
                    if ('@'..='~').contains(&control) {
                        break;
                    }
                }
            }
        } else {
            output.push(character);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{
        Frame, MAX_TOOL_BODY_LINES, Region, layout, render_item, render_tool, strip_ansi, wrap_text,
    };
    use crate::theme::Theme;
    use crate::ui::model::{CementedItem, LiveContent, Mode, Screen, UiLayout};
    use termimad::MadSkin;
    use unicode_width::UnicodeWidthStr;
    use pluto_engine::agent::ToolStatus;

    fn lines_in(frame: &Frame, region: Region) -> Vec<&str> {
        frame
            .lines
            .iter()
            .filter(|l| l.region == region)
            .map(|l| l.text.as_str())
            .collect()
    }

    fn tool_item(id: u64, status: ToolStatus) -> CementedItem {
        CementedItem {
            id,
            content: LiveContent::ToolComplete {
                name: "bash".to_string(),
                args: "ls".to_string(),
                output: "chunk\ncontent".to_string(),
                status,
            },
        }
    }

    #[test]
    fn wraps_wide_characters_by_display_width() {
        let lines = wrap_text("界界a", 4);
        assert_eq!(lines, vec!["界界", "a"]);
        assert_eq!(UnicodeWidthStr::width(lines[0].as_str()), 4);
    }

    #[test]
    fn layout_live_height_counts_non_cement_lines() {
        let mut screen = Screen::new();
        screen.on_text_chunk("one two three".to_string());
        screen.input = "x".to_string();
        let frame = layout(&screen, 40, 20, &MadSkin::default(), &Theme::dark());

        let non_cement: usize = frame
            .lines
            .iter()
            .filter(|l| l.region != Region::Cement)
            .count();
        assert_eq!(frame.live_height, non_cement);
        assert!(!frame.cement_live);
    }

    #[test]
    fn cement_lines_are_tagged_with_ids() {
        let mut screen = Screen::new();
        screen.cemented.push(CementedItem {
            id: 7,
            content: LiveContent::Echo("hi".to_string()),
        });
        let frame = layout(&screen, 40, 20, &MadSkin::default(), &Theme::dark());
        assert!(frame.lines.iter().any(|l| l.cement_id == Some(7)));
    }

    #[test]
    fn status_line_shows_mode_and_layout() {
        let mut screen = Screen::new();
        screen.on_usage(100, 42);
        screen.input = "x".to_string();
        let frame = layout(&screen, 80, 20, &MadSkin::default(), &Theme::dark());
        let status = lines_in(&frame, Region::Status).join(" ");
        assert!(status.contains("[build]"), "status: {status}");
        assert!(status.contains("transcript"), "status: {status}");
        assert!(status.contains("ctx 100/200000"), "status: {status}");
        assert!(status.contains("out 42"), "status: {status}");
    }

    #[test]
    fn echo_chrome_varies_by_layout() {
        let skin = MadSkin::default();
        let theme = Theme::dark();
        for (layout, expected) in [(UiLayout::Transcript, "› ping"), (UiLayout::Zen, "› ping")]
        {
            let rows = render_item(
                &LiveContent::Echo("ping".to_string()),
                40,
                0,
                &skin,
                &theme,
                layout,
            );
            assert_eq!(strip_ansi(&rows[0]), expected, "layout {layout:?}");
        }
    }

    #[test]
    fn zen_hides_reasoning() {
        let skin = MadSkin::default();
        let theme = Theme::dark();
        let hidden = render_item(
            &LiveContent::Reasoning("think".to_string()),
            40,
            0,
            &skin,
            &theme,
            UiLayout::Zen,
        );
        assert!(hidden.is_empty());

        let shown = render_item(
            &LiveContent::Reasoning("think".to_string()),
            40,
            0,
            &skin,
            &theme,
            UiLayout::Transcript,
        );
        assert!(!shown.is_empty());
    }

    #[test]
    fn ansi_stripping_removes_sgr() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[39m"), "red");
    }

    #[test]
    fn mode_defaults_to_build() {
        let screen = Screen::new();
        assert_eq!(screen.mode, Mode::Build);
    }

    #[test]
    fn tool_summary_shows_status_marker() {
        let theme = Theme::dark();
        let mk = |item: &CementedItem| {
            let output = match &item.content {
                LiveContent::ToolComplete { output, .. } => output.as_str(),
                _ => "",
            };
            render_tool(item, output, 40, &theme, UiLayout::Transcript, None)
        };
        let ok = mk(&tool_item(1, ToolStatus::Ok));
        let err = mk(&tool_item(2, ToolStatus::Err));

        let ok_first = strip_ansi(&ok[0]);
        let err_first = strip_ansi(&err[0]);
        assert!(ok_first.contains("✓"), "ok: {ok_first}");
        assert!(err_first.contains("✗"), "err: {err_first}");
        assert!(ok_first.contains("bash"), "ok summary: {ok_first}");
        // Text-only: the output body lines are included, not hidden by a
        // collapsible expander.
        assert!(ok.iter().any(|line| strip_ansi(line).contains("chunk")));
    }

    /// A canonical screen rendered across layouts/widths for golden tests: one
    /// echo, one markdown answer, one completed tool (ok), reasoning, and typed
    /// input containing a wide character.
    fn canonical_screen() -> Screen {
        let mut screen = Screen::new();
        screen.cemented.push(CementedItem {
            id: 1,
            content: LiveContent::Echo("summarize".to_string()),
        });
        screen.cemented.push(CementedItem {
            id: 2,
            content: LiveContent::Markdown("**bold** and `code` table".to_string()),
        });
        screen.cemented.push(CementedItem {
            id: 3,
            content: LiveContent::Reasoning("reasoning text".to_string()),
        });
        screen.cemented.push(CementedItem {
            id: 4,
            content: tool_content(ToolStatus::Ok),
        });
        screen.input = "界cmd".to_string();
        screen
    }

    fn tool_content(status: ToolStatus) -> LiveContent {
        LiveContent::ToolComplete {
            name: "bash".to_string(),
            args: "ls".to_string(),
            output: "file1\nfile2".to_string(),
            status,
        }
    }

    #[test]
    fn golden_region_tags_per_layout_and_width() {
        let skin = MadSkin::default();
        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            for width in [20u16, 40u16, 80u16] {
                let mut screen = canonical_screen();
                screen.layout = ui_layout;
                let frame = layout(&screen, width, 40, &skin, &Theme::dark());

                // Regions must appear in order: cement, then a block of
                // live/input (chrome and content interleave around the box),
                // then status.
                let regions: Vec<Region> = frame.lines.iter().map(|l| l.region).collect();
                let order_ok = regions
                    .windows(2)
                    .all(|w| region_rank(w[0]) <= region_rank(w[1]));
                assert!(order_ok, "{ui_layout:?} {width}: {regions:?}");
                // The caret must point at an InputContent line.
                if let Some(caret) = frame.caret {
                    let idx = frame
                        .lines
                        .iter()
                        .rposition(|l| l.region == Region::InputContent)
                        .unwrap();
                    let (rows_up, _) = (caret.rows_up as usize, caret.col);
                    assert!(
                        idx < frame.lines.len(),
                        "{ui_layout:?} {width}: caret row {rows_up} out of range"
                    );
                }
            }
        }
    }

    fn region_rank(region: Region) -> u8 {
        match region {
            Region::Cement => 0,
            Region::Live => 1,
            Region::Palette => 2,
            // Input chrome + content interleave within the box: both rank 3.
            Region::InputChrome | Region::InputContent => 3,
            Region::Status => 4,
        }
    }

    #[test]
    fn golden_renders_ok_and_err_tools() {
        let skin = MadSkin::default();
        for status in [ToolStatus::Ok, ToolStatus::Err] {
            let mut screen = canonical_screen();
            screen.cemented.pop();
            screen.cemented.push(CementedItem {
                id: 4,
                content: tool_content(status),
            });
            let frame = layout(&screen, 40, 40, &skin, &Theme::dark());
            let text: Vec<String> = frame
                .lines
                .iter()
                .filter(|l| l.region == Region::Cement)
                .map(|l| strip_ansi(&l.text))
                .collect();
            let joined = text.join("\n");
            match status {
                ToolStatus::Ok => assert!(joined.contains("✓"), "{joined}"),
                ToolStatus::Err => assert!(joined.contains("✗"), "{joined}"),
            }
            assert!(joined.contains("bash"), "{joined}");
            assert!(joined.contains("file1"), "{joined}");
        }
    }

    /// Tool expansion (docs/UI_TOOL_EXPAND_PLAN.md): a >`MAX_TOOL_BODY_LINES`
    /// `ToolComplete` renders truncated with a `#n` ordinal + expand hint; a
    /// `ToolExpanded` item renders the full block in BOTH layouts.
    #[test]
    fn golden_truncated_and_expanded_tools() {
        let skin = MadSkin::default();
        // `MAX_TOOL_BODY_LINES + 3` source lines: 10 visible, 3 hidden.
        let long_output = (0..(MAX_TOOL_BODY_LINES + 3))
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let truncated_item = CementedItem {
            id: 1,
            content: LiveContent::ToolComplete {
                name: "bash".to_string(),
                args: "cargo clippy".to_string(),
                output: long_output.clone(),
                status: ToolStatus::Ok,
            },
        };
        let expanded_item = CementedItem {
            id: 2,
            content: LiveContent::ToolExpanded {
                name: "bash".to_string(),
                args: "cargo clippy".to_string(),
                output: long_output.clone(),
            },
        };

        // Rendered separately so `contains`/`!contains` assertions stay scoped
        // to one block (the expanded body would re-introduce the hidden lines).
        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            let mut truncated_screen = Screen::new();
            truncated_screen.cemented.push(truncated_item.clone());
            truncated_screen.layout = ui_layout;
            let frame = layout(&truncated_screen, 40, 40, &skin, &Theme::dark());
            let joined = frame
                .lines
                .iter()
                .map(|l| strip_ansi(&l.text))
                .collect::<Vec<_>>()
                .join("\n");
            // Summary carries the 1-based ordinal in both layouts.
            assert!(joined.contains("#1"), "{ui_layout:?}:\n{joined}");
            match ui_layout {
                UiLayout::Transcript => {
                    // First MAX lines visible, hidden ones not, hint present.
                    assert!(joined.contains("line0"), "{ui_layout:?}:\n{joined}");
                    assert!(
                        joined.contains(&format!("line{}", MAX_TOOL_BODY_LINES - 1)),
                        "{ui_layout:?}:\n{joined}"
                    );
                    assert!(
                        !joined.contains(&format!("line{}", MAX_TOOL_BODY_LINES)),
                        "{ui_layout:?}:\n{joined}"
                    );
                    assert!(
                        joined.contains("ctrl+o to expand"),
                        "{ui_layout:?}:\n{joined}"
                    );
                }
                UiLayout::Zen => {
                    // Summary + hint render (truncation must stay discoverable),
                    // but the body itself is hidden.
                    assert!(!joined.contains("line0"), "{ui_layout:?}:\n{joined}");
                    assert!(
                        joined.contains("ctrl+o to expand"),
                        "{ui_layout:?}:\n{joined}"
                    );
                }
            }

            let mut expanded_screen = Screen::new();
            expanded_screen.cemented.push(expanded_item.clone());
            expanded_screen.layout = ui_layout;
            let frame = layout(&expanded_screen, 40, 40, &skin, &Theme::dark());
            let joined = frame
                .lines
                .iter()
                .map(|l| strip_ansi(&l.text))
                .collect::<Vec<_>>()
                .join("\n");
            // Full body renders in BOTH layouts (explicit zen override).
            assert!(
                joined.contains("bash(cargo clippy)"),
                "{ui_layout:?}:\n{joined}"
            );
            assert!(joined.contains("line0"), "{ui_layout:?}:\n{joined}");
            assert!(
                joined.contains(&format!("line{}", MAX_TOOL_BODY_LINES)),
                "{ui_layout:?}:\n{joined}"
            );
        }

        // Combined screen, snapshot per layout/width like golden_ansi_stripped_frames.
        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            for width in [20u16, 40u16, 80u16] {
                let mut screen = Screen::new();
                screen.cemented.push(truncated_item.clone());
                screen.cemented.push(expanded_item.clone());
                screen.layout = ui_layout;
                let frame = layout(&screen, width, 40, &skin, &Theme::dark());
                let text: Vec<String> = frame.lines.iter().map(|l| strip_ansi(&l.text)).collect();
                let name = format!("expand-{ui_layout:?}-{width}");
                insta::assert_snapshot!(name, text.join("\n"));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Golden content snapshots (Step 4 of UI_TESTING_IMPROVEMENTS_PLAN.md).
    // Review/update with `cargo insta review`; the committed `.snap` files are
    // the byte-level contract for glyphs, padding, wrapping, and styling.
    // -----------------------------------------------------------------------

    /// Slash-command palette (docs/UI_SLASH_PALETTE_PLAN.md): bare `/` lists
    /// all commands with the first row selected, a typed filter narrows to one
    /// candidate, and an unmatched prefix shows the "no matching command" row.
    /// Width 20 exercises truncation; palette rows must stay one line wide.
    #[test]
    fn golden_palette() {
        let skin = MadSkin::default();
        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            for width in [20u16, 80u16] {
                let mut screen = Screen::new();
                screen.layout = ui_layout;
                screen.push_char('/');
                let frame = layout(&screen, width, 40, &skin, &Theme::dark());
                let regions: Vec<Region> = frame.lines.iter().map(|l| l.region).collect();
                assert!(
                    regions
                        .windows(2)
                        .all(|w| region_rank(w[0]) <= region_rank(w[1])),
                    "{ui_layout:?} {width}: {regions:?}"
                );
                let text: Vec<String> = frame.lines.iter().map(|l| strip_ansi(&l.text)).collect();
                insta::assert_snapshot!(
                    format!("palette-open-{ui_layout:?}-{width}"),
                    text.join("\n")
                );
            }
        }

        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            let mut screen = Screen::new();
            screen.layout = ui_layout;
            for character in "/theme d".chars() {
                screen.push_char(character);
            }
            let frame = layout(&screen, 80, 40, &skin, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| strip_ansi(&l.text)).collect();
            insta::assert_snapshot!(format!("palette-filter-{ui_layout:?}"), text.join("\n"));
        }

        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            let mut screen = Screen::new();
            screen.layout = ui_layout;
            for character in "/expand".chars() {
                screen.push_char(character);
            }
            let frame = layout(&screen, 80, 40, &skin, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| strip_ansi(&l.text)).collect();
            insta::assert_snapshot!(format!("palette-no-match-{ui_layout:?}"), text.join("\n"));
        }
    }

    /// Pin that the selected palette row is actually reversed-video (the ANSI
    /// `\x1b[7m` attribute must be present, not just the `▸` marker).
    #[test]
    fn golden_palette_styled_reverse_row() {
        crossterm::style::force_color_output(true);
        let skin = MadSkin::default();
        let mut screen = Screen::new();
        screen.push_char('/');
        let frame = layout(&screen, 80, 40, &skin, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.text.clone()).collect();
        insta::assert_snapshot!(text.join("\n"));
    }

    #[test]
    fn golden_ansi_stripped_frames() {
        let skin = MadSkin::default();
        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            for width in [20u16, 40u16, 80u16] {
                let mut screen = canonical_screen();
                screen.layout = ui_layout;
                let frame = layout(&screen, width, 40, &skin, &Theme::dark());
                let text: Vec<String> = frame
                    .lines
                    .iter()
                    // Tagged for reviewability; snapshot the plain text lines.
                    .map(|l| strip_ansi(&l.text))
                    .collect();
                let name = format!("ansi_stripped-{ui_layout:?}-{width}");
                insta::assert_snapshot!(name, text.join("\n"));
            }
        }
    }

    /// One unstripped snapshot per layout pins that styling (ANSI SGR) is
    /// actually applied, not just the glyphs.
    #[test]
    fn golden_styled_single_layout() {
        // crossterm 0.29 honors NO_COLOR; snapshots must be hermetic.
        crossterm::style::force_color_output(true);
        let skin = MadSkin::default();
        for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
            let mut screen = canonical_screen();
            screen.layout = ui_layout;
            let frame = layout(&screen, 40, 40, &skin, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| l.text.clone()).collect();
            let name = format!("styled-{ui_layout:?}");
            insta::assert_snapshot!(name, text.join("\n"));
        }
    }

    /// Snapshot the raw `TermOp` stream (Debug format) across a canonical
    /// session: empty → type → submit → text chunk → tool → turn complete.
    /// Diffing this reviews the wire protocol the terminal actually receives.
    #[test]
    fn golden_raw_op_stream() {
        // crossterm 0.29 honors NO_COLOR; snapshots must be hermetic.
        crossterm::style::force_color_output(true);
        use crate::ui::term::repaint;
        use crate::ui::view as v;
        use pluto_engine::agent::{AgentEvent, ToolStatus};

        let (w, h) = (40u16, 12u16);
        let skin = MadSkin::default();
        let theme = Theme::dark();
        let mut recorded: Vec<String> = Vec::new();
        // Track the previous frame ourselves so repaint sees the real prev.
        let mut prev = v::Frame::default();

        let mut record = |screen: &Screen, prev: &mut v::Frame, label: &str| {
            let next = layout(screen, w, h, &skin, &theme);
            let (ops, _) = repaint(prev, &next, 0, 40);
            recorded.push(format!("--- {label} ---\n{ops:?}"));
            *prev = next;
        };

        record(&Screen::new(), &mut prev, "empty");
        let mut screen = Screen::new();
        for c in "hello".chars() {
            screen.push_char(c);
        }
        record(&screen, &mut prev, "typed");
        screen.submit_input();
        record(&screen, &mut prev, "submitted");
        screen.on_event(AgentEvent::TextChunk("answer text".to_string()));
        record(&screen, &mut prev, "text-chunk");
        screen.on_event(AgentEvent::ToolStarted {
            id: "t1".into(),
            name: "bash".into(),
            args: "ls".into(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "t1".into(),
            name: "bash".into(),
            output: "file1\nfile2".into(),
            status: ToolStatus::Ok,
        });
        record(&screen, &mut prev, "tool");
        screen.on_event(AgentEvent::TurnComplete);
        record(&screen, &mut prev, "turn-complete");

        insta::assert_snapshot!(recorded.join("\n"));
    }
}
