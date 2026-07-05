use ratatui::style::{Color, Modifier, Style};

use crate::config::ThemeConfig;

pub struct Theme {
    pub user: Style,
    pub assistant: Style,
    pub reasoning: Style,
    pub tool_call: Style,
    pub tool_result: Style,
    pub error: Style,
    pub status_bar: Style,
    pub border: Style,
    pub input: Style,
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            user: Style::new().fg(Color::Cyan),
            assistant: Style::new().fg(Color::White),
            reasoning: Style::new()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            tool_call: Style::new().fg(Color::Yellow),
            tool_result: Style::new().fg(Color::Green),
            error: Style::new().fg(Color::Red),
            status_bar: Style::new()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            border: Style::new().fg(Color::DarkGray),
            input: Style::new().fg(Color::White),
        }
    }

    pub fn light() -> Self {
        Self {
            user: Style::new().fg(Color::Blue),
            assistant: Style::new().fg(Color::Black),
            reasoning: Style::new()
                .fg(Color::Gray)
                .add_modifier(Modifier::ITALIC),
            tool_call: Style::new().fg(Color::Yellow),
            tool_result: Style::new().fg(Color::Green),
            error: Style::new().fg(Color::Red),
            status_bar: Style::new()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            border: Style::new().fg(Color::Gray),
            input: Style::new().fg(Color::Black),
        }
    }
}

impl From<&ThemeConfig> for Theme {
    fn from(config: &ThemeConfig) -> Self {
        match config.name.as_str() {
            "light" => Theme::light(),
            _ => Theme::dark(),
        }
    }
}
