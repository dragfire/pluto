//! Pure screen layout. This module converts model values into rows and never
//! performs terminal I/O or cursor movement.

use crossterm::style::{Color, Stylize};
use termimad::MadSkin;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Theme;
use crate::ui::model::{CementedItem, LiveContent, Screen, UiLayout};
use pluto_engine::agent::ToolStatus;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// A line of already-committed (cemented) transcript, tagged with the cement
/// id so the renderer only emits each line once into scrollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CementRow {
    pub id: u64,
    pub text: String,
}

/// The layout of the current screen. In main-buffer mode the `cement` lines are
/// appended into the terminal's natural scrollback, and only the bottom "live
/// region" (`rows` + `input` + `status`) is redrawn each frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub cement: Vec<CementRow>,
    pub rows: Vec<String>,
    pub input: Vec<String>,
    pub status: Vec<String>,
    /// Height of the redrawn live region (rows + input + status).
    pub height: usize,
    pub cement_live: bool,
    /// Where to place the terminal cursor after drawing (the input caret).
    /// `rows_up` counts from the bottom of the written body; `col` is absolute.
    pub caret: Option<Caret>,
}

/// Terminal cursor position for the input caret, expressed as a row index
/// within the live region (0 = top of the live region, i.e. the first row line)
/// and an absolute column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caret {
    pub row: u16,
    pub col: u16,
}

impl Frame {
    pub fn height(&self) -> usize {
        self.height
    }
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

    let mut cement = Vec::new();
    for item in &screen.cemented {
        for text in render_cemented_item(item, width, screen.tick, skin, theme, layout) {
            cement.push(CementRow { id: item.id, text });
        }
    }

    let rows = render_item(&screen.live, width, screen.tick, skin, theme, layout);
    let input = render_input_box(&screen.input, width, theme);
    let status = render_status(screen, width, theme).into_iter().collect::<Vec<_>>();

    // Caret sits on the input box's content line (`│ > … │`), which is one row
    // into the input block. Its row index within the live region is therefore
    // rows.len() + 1 (0 = first row line). Column accounts for the "│ > " prefix
    // beside the typed text.
    let cols = width.max(4) as usize;
    let caret_col = (4 + UnicodeWidthStr::width(screen.input.as_str())).min(cols)
        .min(cols.saturating_sub(1)) as u16;
    let caret = Caret {
        row: (rows.len() + 1) as u16,
        col: caret_col,
    };

    let height = rows.len() + input.len() + status.len();
    let term_height = term_height.max(1) as usize;
    // cement_live: when the uncommitted live region overflows the terminal, the
    // renderer cements the live content so it scrolls instead of growing.
    let cement_live = !rows.is_empty() && height > term_height;

    Frame {
        cement,
        rows,
        input,
        status,
        height,
        cement_live,
        caret: Some(caret),
    }
}

/// Render the prompt input inside a rounded-corner border box (`╭─╮│╰─╯`),
/// matching the CSS "curved border around the input" styling.
fn render_input_box(input: &str, width: u16, theme: &Theme) -> Vec<String> {
    let width = width.max(4) as usize;
    let inner = width.saturating_sub(4); // room for "│ " + " │"
    let prompt = format!("> {input}");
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
    width: u16,
    tick: usize,
    skin: &MadSkin,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<String> {
    if let LiveContent::ToolComplete { output, .. } = &item.content {
        return render_tool(item, output, width, theme, layout);
    }
    render_item(&item.content, width, tick, skin, theme, layout)
}

/// Render a completed tool call as plain text (summary + output body) that
/// scrolls into the terminal transcript, like Claude/Codex. No expand/collapse.
fn render_tool(
    item: &CementedItem,
    output: &str,
    width: u16,
    theme: &Theme,
    layout: UiLayout,
) -> Vec<String> {
    let (name, args, status) = match &item.content {
        LiveContent::ToolComplete {
            name, args, status, ..
        } => (name.as_str(), args.as_str(), *status),
        _ => ("?", "", ToolStatus::Ok),
    };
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
    let summary = format!("{marker} ⚙ {core}");
    let mut lines = themed_wrapped(&summary, width, color);
    if !output.is_empty() {
        lines.extend(themed_wrapped(output, width, color));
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
                UiLayout::Classic => format!("◌ ⚙  {name}({args})"),
                UiLayout::Hybrid => format!("◌ ⚙ {name}: {args}"),
                UiLayout::Zen => format!("{name} {args}"),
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
    use super::{layout, render_item, render_tool, strip_ansi, wrap_text};
    use crate::theme::Theme;
    use crate::ui::model::{CementedItem, LiveContent, Mode, Screen, UiLayout};
    use termimad::MadSkin;
    use unicode_width::UnicodeWidthStr;
    use pluto_engine::agent::ToolStatus;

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
    fn layout_height_matches_live_region() {
        let mut screen = Screen::new();
        screen.on_text_chunk("one two three".to_string());
        screen.input = "x".to_string();
        let frame = layout(&screen, 40, 20, &MadSkin::default(), &Theme::dark());

        assert_eq!(frame.height, frame.rows.len() + frame.input.len() + frame.status.len());
        assert!(!frame.cement_live);
    }

    #[test]
    fn cement_rows_are_tagged_with_ids() {
        let mut screen = Screen::new();
        screen.cemented.push(CementedItem {
            id: 7,
            content: LiveContent::Echo("hi".to_string()),
        });
        let frame = layout(&screen, 40, 20, &MadSkin::default(), &Theme::dark());
        assert!(frame.cement.iter().any(|row| row.id == 7));
    }

    #[test]
    fn status_line_shows_mode_and_layout() {
        let mut screen = Screen::new();
        screen.on_usage(100, 42);
        screen.input = "x".to_string();
        let frame = layout(&screen, 80, 20, &MadSkin::default(), &Theme::dark());
        let status = strip_ansi(&frame.status.last().unwrap());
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
    fn tool_summary_shows_status_marker() {
        let theme = Theme::dark();
        let mk = |item: &CementedItem| {
            let output = match &item.content {
                LiveContent::ToolComplete { output, .. } => output.as_str(),
                _ => "",
            };
            render_tool(item, output, 40, &theme, UiLayout::Classic)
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
}
