use crate::config::ThemeConfig;
use crossterm::style::Color;

#[derive(Clone)]
pub struct Theme {
    pub user: Color,
    pub assistant: Color,
    pub reasoning: Color,
    pub tool_call: Color,
    pub tool_result: Color,
    pub error: Color,
    pub status: Color,
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            user: Color::Cyan,
            assistant: Color::White,
            reasoning: Color::Grey,
            tool_call: Color::Yellow,
            tool_result: Color::Green,
            error: Color::Red,
            status: Color::DarkGrey,
        }
    }

    pub fn light() -> Self {
        Self {
            user: Color::Blue,
            assistant: Color::Black,
            reasoning: Color::Grey,
            tool_call: Color::DarkYellow,
            tool_result: Color::DarkGreen,
            error: Color::DarkRed,
            status: Color::Grey,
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
