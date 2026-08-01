//! Pure screen layout. This module converts model values into rows and never
//! performs terminal I/O or cursor movement.

use std::collections::HashMap;

use crossterm::style::{Color, Stylize};
use termimad::MadSkin;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Theme;
use crate::ui::model::{CementedItem, LiveContent, Screen, UiLayout};
use pluto_engine::agent::ToolStatus;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// A single rendered terminal line, optionally tagged with the cement id of a
/// tool call so the UI can hit-test mouse clicks back to a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenLine {
    pub text: String,
    pub tool: Option<u64>,
}

impl ScreenLine {
    pub(crate) fn plain(text: String) -> Self {
        Self { text, tool: None }
    }

    pub(crate) fn tool(text: String, id: u64) -> Self {
        Self {
            text,
            tool: Some(id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    /// The ordered lines to draw, clipped to the viewport (bottom-anchored so
    /// the input + status stay visible).
    pub lines: Vec<ScreenLine>,
    pub cement_live: bool,
}

impl Frame {
    pub fn height(&self) -> usize {
        self.lines.len()
    }
}

/// Hit-test map: terminal row -> tool cement id, from the last viewport clip.
pub type HitMap = HashMap<u16, u64>;

pub fn layout(
    screen: &Screen,
    width: u16,
    term_height: u16,
    skin: &MadSkin,
    theme: &Theme,
) -> Frame {
    let width = width.max(1);
    let layout = screen.layout;

    // Transcript = cemented + live content (scrollable region).
    let mut body: Vec<ScreenLine> = Vec::new();
    for item in &screen.cemented {
        body.extend(render_cemented_item(
            item,
            screen.is_tool_expanded(item.id),
            width,
            screen.tick,
            skin,
            theme,
            layout,
        ));
    }
    for line in render_item(
        &screen.live,
        width,
        screen.tick,
        skin,
        theme,
        layout,
    ) {
        body.push(ScreenLine::plain(line));
    }

    // Footer = input box + status, always pinned at the bottom.
    let mut footer: Vec<ScreenLine> = render_input_box(&screen.input, width, theme);
    footer.extend(render_status(screen, width, theme).into_iter().map(ScreenLine::plain));

    let term_height = term_height.max(1) as usize;
    let footer_len = footer.len();
    // Height available for the transcript before the pinned footer.
    let body_window = term_height.saturating_sub(footer_len).max(1);
    // Max scroll such that we never show a blank window before older content.
    let max_scroll = body.len().saturating_sub(body_window);
    let scroll = screen.scroll.min(max_scroll);

    // Bottom-anchored window shifted up by `scroll`; footer stays pinned below.
    let body_start = body.len().saturating_sub(body_window + scroll);
    let body_end = body.len().saturating_sub(scroll);
    let mut lines = body[body_start..body_end].to_vec();
    lines.extend(footer);

    // cement_live: true when the live (uncemented) transcript overflows the
    // body window, prompting the renderer to cement it.
    let live_region = render_item(&screen.live, width, screen.tick, skin, theme, layout).len()
        + render_input_box(&screen.input, width, theme).len();
    let cement_live = live_region > body_window;

    Frame { lines, cement_live }
}

/// Render the prompt input inside a rounded-corner border box (`╭─╮│╰─╯`),
/// matching the CSS "curved border around the input" styling.
fn render_input_box(input: &str, width: u16, theme: &Theme) -> Vec<ScreenLine> {
    let width = width.max(4) as usize;
    let inner = width.saturating_sub(4); // room for "│ " + " │"
    let prompt = format!("> {input}");
    let content = wrap_text(&prompt, inner as u16);
    let rule = "─".repeat(inner + 2);

    let mut lines = Vec::new();
    lines.push(ScreenLine::plain(styled(&format!("╭{rule}╮"), theme.user)));
    for line in content {
        let pad = inner.saturating_sub(UnicodeWidthStr::width(line.as_str()));
        lines.push(ScreenLine::plain(styled(
            &format!("│ {line}{} │", " ".repeat(pad)),
            theme.user,
        )));
    }
    lines.push(ScreenLine::plain(styled(&format!("╰{rule}╯"), theme.user)));
    lines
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

fn render_cemented_item(
    item: &CementedItem,
    expanded: bool,
    width: u16,
    tick: usize,
    skin: &MadSkin,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<ScreenLine> {
    if let LiveContent::ToolComplete { output, .. } = &item.content {
        return render_tool(item, output, expanded, width, theme, layout);
    }
    render_item(&item.content, width, tick, skin, theme, layout)
        .into_iter()
        .map(ScreenLine::plain)
        .collect()
}

fn render_tool(
    item: &CementedItem,
    output: &str,
    expanded: bool,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<ScreenLine> {
    let (name, args, status) = match &item.content {
        LiveContent::ToolComplete {
            name, args, status, ..
        } => (name.as_str(), args.as_str(), *status),
        _ => ("?", "", ToolStatus::Ok),
    };
    let chevron = if expanded { "▾" } else { "▸" };
    let core = match layout {
        UiLayout::Classic => format!("{name}({args})"),
        UiLayout::Hybrid => format!("{name}: {args}"),
        UiLayout::Zen => format!("{name} {args}"),
    };
    // Color and glyph mirror the HTML: ok → green ✓, err → red ✗.
    let (color, marker) = match status {
        ToolStatus::Ok => (theme.tool_result, "✓"),
        ToolStatus::Err => (theme.error, "✗"),
    };
    // Chevron trails on the right, mirroring the CSS collapsible caret.
    let summary = format!("{marker} ⚙ {core} {chevron}");
    let mut lines = vec![ScreenLine::tool(
        themed_wrapped(&summary, width, color).join("\r\n"),
        item.id,
    )];
    if expanded && !output.is_empty() {
        let body = themed_wrapped(output, width, color);
        for line in body {
            lines.push(ScreenLine::tool(line, item.id));
        }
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
        LiveContent::Spinner { label } => vec![spinner_row(label, tick, theme.assistant)],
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
        LiveContent::Reasoning(text) => themed_wrapped(text, width, theme.reasoning),
        LiveContent::ToolRunning { name, args } => {
            let label = match layout {
                UiLayout::Classic => format!("◌ ⚙  {name}({args}) ▸"),
                UiLayout::Hybrid => format!("◌ ⚙ {name}: {args} ▸"),
                UiLayout::Zen => format!("{name} {args} ▸"),
            };
            themed_wrapped(&label, width, theme.tool_call)
        }
        LiveContent::ToolComplete { .. } => unreachable!("tools render via render_tool"),
        LiveContent::Error(message) => themed_wrapped(&format!("❌ {message}"), width, theme.error),
        LiveContent::Echo(text) => {
            let label = match layout {
                UiLayout::Classic => format!("> {text}"),
                UiLayout::Hybrid => format!("> {text}"),
                UiLayout::Zen => text.clone(),
            };
            themed_wrapped(&label, width, theme.user)
        }
    }
}

fn themed_wrapped(text: &str, width: u16, color: Color) -> Vec<String> {
    wrap_text(text, width)
        .into_iter()
        .map(|line| styled(&line, color))
        .collect()
}

fn spinner_row(label: &str, tick: usize, color: Color) -> String {
    format!(
        "{} {}...",
        SPINNER_FRAMES[tick % SPINNER_FRAMES.len()].with(color),
        label
    )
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
    use super::{layout, render_item, strip_ansi, wrap_text, ScreenLine};
    use crate::theme::Theme;
    use crate::ui::model::{LiveContent, Mode, Screen, UiLayout};
    use termimad::MadSkin;
    use unicode_width::UnicodeWidthStr;
    use pluto_engine::agent::ToolStatus;

    #[test]
    fn wraps_wide_characters_by_display_width() {
        let lines = wrap_text("界界a", 4);
        assert_eq!(lines, vec!["界界", "a"]);
        assert_eq!(UnicodeWidthStr::width(lines[0].as_str()), 4);
    }

    #[test]
    fn layout_bottom_anchors_lines_to_term_height() {
        let mut screen = Screen::new();
        screen.input = "x".to_string();
        let frame = layout(&screen, 40, 8, &MadSkin::default(), &Theme::dark());
        // Footer (input box + status) stays pinned; total lines never exceed
        // the terminal height.
        assert!(frame.lines.len() <= 8);
        assert!(frame.lines.last().is_some());
        assert!(!frame.cement_live);
    }

    #[test]
    fn scroll_reveals_older_transcript_while_footer_stays_pinned() {
        let mut screen = Screen::new();
        // One transaction: an echo (cemented) + an answer fragment.
        screen.cemented.push(crate::ui::model::CementedItem {
            id: 1,
            content: LiveContent::Echo("q1".to_string()),
        });
        // A moderately long answer that wraps to a couple lines, so the body
        // slightly overflows the small scroll window and scrolling back
        // reveals the older echo.
        screen.cemented.push(crate::ui::model::CementedItem {
            id: 2,
            content: LiveContent::Reasoning(
                "one two three four five six".to_string(),
            ),
        });
        screen.input = "x".to_string();
        let at_bottom = layout(&screen, 60, 5, &MadSkin::default(), &Theme::dark());
        let bottom_text: String = at_bottom.lines.iter().map(|l| strip_ansi(&l.text)).collect();
        assert!(bottom_text.contains("[build]"), "footer: {bottom_text}");

        // Scroll all the way back; the older echo must appear while the footer
        // (input box + status) stays pinned to the bottom window.
        screen.scroll_up();
        screen.scroll_up();
        screen.scroll_up();
        let scrolled = layout(&screen, 60, 5, &MadSkin::default(), &Theme::dark());
        let last_scrolled: String = scrolled
            .lines
            .iter()
            .map(|l| strip_ansi(&l.text))
            .collect();
        assert!(
            last_scrolled.contains("[build]"),
            "footer must stay pinned, got: {last_scrolled}"
        );
        assert!(last_scrolled.contains("q1"), "older transcript not revealed: {last_scrolled}");
    }

    #[test]
    fn status_line_shows_mode_and_layout() {
        let mut screen = Screen::new();
        screen.on_usage(100, 42);
        screen.input = "x".to_string();
        let frame = layout(&screen, 80, 20, &MadSkin::default(), &Theme::dark());
        let status = strip_ansi(&frame.lines.last().unwrap().text);
        assert!(status.contains("[build]"), "status: {status}");
        assert!(status.contains("classic"), "status: {status}");
        assert!(status.contains("ctx 100/200000"), "status: {status}");
        assert!(status.contains("out 42"), "status: {status}");
    }

    #[test]
    fn echo_chrome_varies_by_layout() {
        let skin = MadSkin::default();
        let theme = Theme::dark();
        for (layout, expected) in [
            (UiLayout::Classic, "> ping"),
            (UiLayout::Hybrid, "> ping"),
            (UiLayout::Zen, "ping"),
        ] {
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
            UiLayout::Classic,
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
    fn screenline_default_has_no_tool_tag() {
        assert_eq!(ScreenLine::plain("x".into()).tool, None);
    }

    #[test]
    fn tool_summary_shows_status_marker() {
        use crate::ui::model::CementedItem;
        let skin = MadSkin::default();
        let theme = Theme::dark();
        let make = |status: ToolStatus| {
            let item = CementedItem {
                id: 1,
                content: LiveContent::ToolComplete {
                    name: "bash".to_string(),
                    args: "ls".to_string(),
                    output: "out".to_string(),
                    status,
                },
            };
            super::render_cemented_item(
                &item, false, 40, 0, &skin, &theme, UiLayout::Classic,
            )
        };

        let ok_row = &make(ToolStatus::Ok)[0];
        assert!(strip_ansi(&ok_row.text).contains("✓"), "{ok_row:?}");
        let err_row = &make(ToolStatus::Err)[0];
        assert!(strip_ansi(&err_row.text).contains("✗"), "{err_row:?}");
        // Collapsed: only the summary line, no body.
        assert_eq!(make(ToolStatus::Ok).len(), 1);
    }
}
