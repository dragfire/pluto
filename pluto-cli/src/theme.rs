use crate::config::ThemeConfig;
use crossterm::style::Color;

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub user: Color,
    pub assistant: Color,
    pub reasoning: Color,
    pub tool_call: Color,
    pub tool_result: Color,
    pub error: Color,
    pub status: Color,
    /// Dimmed secondary text: tool output bodies, separators.
    pub muted: Color,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

impl Theme {
    /// Resolve a theme by name. `by_name` is the only place that parses theme
    /// names; unknown names fall back to dark and the fallback is logged, not
    /// silent.
    pub fn by_name(name: &str) -> Theme {
        match name {
            "dark" => Theme::dark(),
            "light" => Theme::light(),
            other => {
                tracing::warn!(name = other, "unknown theme name, falling back to dark");
                Theme::dark()
            }
        }
    }

    /// Kanagawa wave (default dark theme).
    pub fn dark() -> Self {
        Self {
            user: rgb(0x7E9CD8),        // crystal blue
            assistant: rgb(0xDCD7BA),   // fuji white
            reasoning: rgb(0x957FB8),   // spring violet
            tool_call: rgb(0xE6C384),   // ronin yellow
            tool_result: rgb(0x98BB6C), // spring green
            error: rgb(0xE82424),       // samurai red
            status: rgb(0x727169),      // fuji gray
            muted: rgb(0x727169),
        }
    }

    /// Kanagawa lotus (light theme).
    pub fn light() -> Self {
        Self {
            user: rgb(0x4D699B),        // lotus blue
            assistant: rgb(0x545464),   // lotus ink
            reasoning: rgb(0x624C83),   // lotus violet
            tool_call: rgb(0xCC6D00),   // lotus orange
            tool_result: rgb(0x6F894E), // lotus green
            error: rgb(0xC84053),       // lotus red
            status: rgb(0x8A8980),      // lotus gray
            muted: rgb(0x8A8980),
        }
    }
}

impl From<&ThemeConfig> for Theme {
    fn from(config: &ThemeConfig) -> Self {
        Theme::by_name(&config.name)
    }
}
