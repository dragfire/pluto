//! Pure screen layout. This module converts model values into rows and never
//! performs terminal I/O or cursor movement.

use crossterm::style::{Color, Stylize};
use termimad::MadSkin;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Theme;
use crate::ui::model::{CementedItem, LiveContent, Screen, UiLayout};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub cement: Vec<CementRow>,
    pub rows: Vec<String>,
    pub input: Vec<String>,
    pub status: Vec<String>,
    pub height: u16,
    pub cement_live: bool,
}

impl Frame {
    pub fn height(&self) -> u16 {
        self.height
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CementRow {
    pub id: u64,
    pub text: String,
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
    let cement = screen
        .cemented
        .iter()
        .flat_map(|item| render_cemented_item(item, width, screen.tick, skin, theme, layout))
        .collect::<Vec<_>>();

    let mut rows = render_item(&screen.live, width, screen.tick, skin, theme, layout);
    if let LiveContent::ToolRunning { name, .. } = &screen.live {
        rows.push(spinner_row(name, screen.tick, theme.tool_call));
    }

    let prompt = format!(">> {}", screen.input);
    let input = wrap_text(&prompt, width)
        .into_iter()
        .map(|line| styled(&line, theme.user))
        .collect::<Vec<_>>();
    let status = render_status(screen, width, theme);
    let height = (rows.len() + input.len() + status.len()) as u16;
    let cement_live = !rows.is_empty() && height > term_height;

    Frame {
        cement,
        rows,
        input,
        status,
        height,
        cement_live,
    }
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
) -> Vec<CementRow> {
    render_item(&item.content, width, tick, skin, theme, layout)
        .into_iter()
        .map(|text| CementRow { id: item.id, text })
        .collect()
}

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
                UiLayout::Classic => format!("⚙  {name}({args})"),
                UiLayout::Hybrid => format!("⚙ {name}: {args}"),
                UiLayout::Zen => format!("{name} {args}"),
            };
            themed_wrapped(&label, width, theme.tool_call)
        }
        LiveContent::ToolComplete { name, args, output } => {
            let (label, body) = match layout {
                UiLayout::Classic => (format!("⚙  {name}({args}) -> {output}"), None),
                UiLayout::Hybrid => {
                    (format!("⚙ {name}: {args}"), Some(output.clone()))
                }
                UiLayout::Zen => (format!("{name} {args}"), None),
            };
            let mut rows = themed_wrapped(&label, width, theme.tool_result);
            if let Some(body) = body {
                rows.extend(themed_wrapped(&body, width, theme.tool_result));
            }
            rows
        }
        LiveContent::Error(message) => themed_wrapped(&format!("❌ {message}"), width, theme.error),
        LiveContent::Echo(text) => {
            let label = match layout {
                UiLayout::Classic => format!(">> {text}"),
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
    use super::{layout, render_item, strip_ansi, wrap_text};
    use crate::theme::Theme;
    use crate::ui::model::{LiveContent, Screen, UiLayout};
    use termimad::MadSkin;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn wraps_wide_characters_by_display_width() {
        let lines = wrap_text("界界a", 4);
        assert_eq!(lines, vec!["界界", "a"]);
        assert_eq!(UnicodeWidthStr::width(lines[0].as_str()), 4);
    }

    #[test]
    fn layout_height_matches_rows_and_input() {
        let mut screen = Screen::new();
        screen.on_text_chunk("one two three".to_string());
        screen.input = "x".to_string();
        let frame = layout(&screen, 5, 20, &MadSkin::default(), &Theme::dark());

        assert_eq!(
            frame.height,
            (frame.rows.len() + frame.input.len() + frame.status.len()) as u16
        );
        assert!(!frame.cement_live);
    }

    #[test]
    fn status_line_shows_mode_and_token_usage() {
        let mut screen = Screen::new();
        screen.on_usage(100, 42);
        screen.input = "x".to_string();
        let frame = layout(&screen, 80, 20, &MadSkin::default(), &Theme::dark());
        let status = strip_ansi(&frame.status[0]);
        assert!(status.contains("[build]"), "status: {status}");
        assert!(status.contains("classic"), "status: {status}");
        assert!(status.contains("ctx 100/200000"), "status: {status}");
        assert!(status.contains("in 100"), "status: {status}");
        assert!(status.contains("out 42"), "status: {status}");
    }

    #[test]
    fn tall_live_content_requests_cementing() {
        let mut screen = Screen::new();
        screen.live = LiveContent::Reasoning("one two three four".to_string());
        let frame = layout(&screen, 5, 2, &MadSkin::default(), &Theme::dark());

        assert!(frame.cement_live);
    }

    #[test]
    fn ansi_stripping_removes_sgr() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[39m"), "red");
    }

    #[test]
    fn echo_chrome_varies_by_layout() {
        let skin = MadSkin::default();
        let theme = Theme::dark();
        for (layout, expected) in [
            (UiLayout::Classic, ">> ping"),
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
    fn hybrid_keeps_tool_result_separate() {
        let skin = MadSkin::default();
        let theme = Theme::dark();
        let rows = render_item(
            &LiveContent::ToolComplete {
                name: "bash".to_string(),
                args: "ls".to_string(),
                output: "a\nb".to_string(),
            },
            40,
            0,
            &skin,
            &theme,
            UiLayout::Hybrid,
        );
        assert_eq!(rows.len(), 3, "label + 2 output lines: {rows:?}");
        assert!(strip_ansi(&rows[0]).starts_with("⚙ bash: ls"));
        assert!(strip_ansi(&rows[1]).contains("a"));
        assert!(strip_ansi(&rows[2]).contains("b"));
    }
}
