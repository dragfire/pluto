use pluto_engine::agent::{AgentEvent, ToolStatus};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveContent {
    Empty,
    Spinner {
        label: String,
    },
    Markdown(String),
    Reasoning(String),
    ToolRunning {
        name: String,
        args: String,
    },
    ToolComplete {
        name: String,
        args: String,
        output: String,
        status: ToolStatus,
    },
    Error(String),
    Echo(String),
}

/// Agent operating mode, surfaced in the status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Plan,
    Build,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Plan => "plan",
            Mode::Build => "build",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "plan" => Some(Mode::Plan),
            "build" => Some(Mode::Build),
            _ => None,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Mode::Plan => Mode::Build,
            Mode::Build => Mode::Plan,
        }
    }
}

/// The terminal layout / presentation grammar, mirroring the design mockup's
/// axes: how the user echo, reasoning blocks, and tool calls are framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLayout {
    /// Full chrome: `>>` echo prefix, reasoning shown, tools as `⚙ name(args)`.
    Classic,
    /// Flat transcript with inline tool status badges.
    Hybrid,
    /// Whitespace-lean, no chrome: bare echo, reasoning hidden, tools subtle.
    Zen,
}

impl UiLayout {
    pub fn label(self) -> &'static str {
        match self {
            UiLayout::Classic => "classic",
            UiLayout::Hybrid => "hybrid",
            UiLayout::Zen => "zen",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "classic" => Some(UiLayout::Classic),
            "hybrid" => Some(UiLayout::Hybrid),
            "zen" => Some(UiLayout::Zen),
            _ => None,
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            UiLayout::Classic => UiLayout::Hybrid,
            UiLayout::Hybrid => UiLayout::Zen,
            UiLayout::Zen => UiLayout::Classic,
        }
    }

    /// Zen suppresses reasoning blocks and hides the echo chrome.
    pub fn shows_reasoning(self) -> bool {
        !matches!(self, UiLayout::Zen)
    }
}

/// Default context window (tokens) used when no configured limit is supplied.
pub const DEFAULT_CONTEXT_LIMIT: u32 = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CementedItem {
    pub(crate) id: u64,
    pub(crate) content: LiveContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub live: LiveContent,
    pub(crate) cemented: Vec<CementedItem>,
    pub input: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub mode: Mode,
    pub layout: UiLayout,
    pub context_limit: u32,
    pub tick: usize,
    /// Rows scrolled back from the bottom of the transcript (0 = newest at
    /// the input). The input + status stay pinned below.
    pub scroll: usize,
    /// Cement ids of tool calls whose result body is expanded.
    expanded_tools: HashSet<u64>,
    busy: bool,
    next_cement_id: u64,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

impl Screen {
    pub fn new() -> Self {
        Self {
            live: LiveContent::Empty,
            cemented: Vec::new(),
            input: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            mode: Mode::Build,
            layout: UiLayout::Classic,
            context_limit: DEFAULT_CONTEXT_LIMIT,
            tick: 0,
            scroll: 0,
            expanded_tools: HashSet::new(),
            busy: false,
            next_cement_id: 1,
        }
    }

    pub fn push_char(&mut self, c: char) {
        self.input.push(c);
    }

    pub fn pop_char(&mut self) {
        self.input.pop();
    }

    pub fn submit_input(&mut self) -> Option<String> {
        if self.input.is_empty() {
            return None;
        }

        let input = std::mem::take(&mut self.input);
        self.cement(LiveContent::Echo(input.clone()));
        self.live = LiveContent::Spinner {
            label: "Thinking".to_string(),
        };
        self.busy = true;
        Some(input)
    }

    pub fn cancel(&mut self) {
        self.live = LiveContent::Empty;
        self.busy = false;
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn toggle_mode(&mut self) {
        self.mode = self.mode.toggle();
    }

    pub fn cycle_layout(&mut self) {
        self.layout = self.layout.cycle();
    }

    /// Reset the scroll offset to the bottom (newest content).
    pub fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
    }

    /// Scroll up by one row (toward older transcript), saturating at 0.
    pub fn scroll_up(&mut self) {
        self.scroll = self.scroll.saturating_add(1);
    }

    /// Scroll down by one row (toward newest content), saturating at 0.
    pub fn scroll_down(&mut self) {
        self.scroll = self.scroll.saturating_sub(1);
    }

    /// Whether the tool result for a given cement id is expanded.
    pub fn is_tool_expanded(&self, id: u64) -> bool {
        self.expanded_tools.contains(&id)
    }

    /// Toggle the expansion of a cemented tool result by its cement id.
    pub fn toggle_tool(&mut self, id: u64) {
        if !self.expanded_tools.remove(&id) {
            self.expanded_tools.insert(id);
        }
    }

    pub fn tick(&mut self) {
        if self.busy {
            self.tick = self.tick.wrapping_add(1);
        }
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => self.on_text_chunk(chunk),
            AgentEvent::ReasoningChunk(chunk) => self.on_reasoning_chunk(chunk),
            AgentEvent::ToolStarted { name, args, .. } => self.on_tool_started(name, args),
            AgentEvent::ToolResult {
                output, status, ..
            } => self.on_tool_result(output, status),
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
            } => self.on_usage(input_tokens, output_tokens),
            AgentEvent::TurnComplete => self.on_turn_complete(),
            AgentEvent::Error(message) => self.on_error(message),
        }
    }

    pub fn on_text_chunk(&mut self, chunk: String) {
        match &mut self.live {
            LiveContent::Markdown(text) => text.push_str(&chunk),
            _ => {
                self.cement_live();
                self.live = LiveContent::Markdown(chunk);
            }
        }
        self.busy = true;
    }

    pub fn on_reasoning_chunk(&mut self, chunk: String) {
        match &mut self.live {
            LiveContent::Reasoning(text) => text.push_str(&chunk),
            _ => {
                self.cement_live();
                self.live = LiveContent::Reasoning(chunk);
            }
        }
        self.busy = true;
    }

    pub fn on_tool_started(&mut self, name: String, args: String) {
        self.cement_live();
        self.live = LiveContent::ToolRunning { name, args };
        self.busy = true;
    }

    pub fn on_tool_result(&mut self, output: String, status: ToolStatus) {
        let completed = match std::mem::replace(&mut self.live, LiveContent::Empty) {
            LiveContent::ToolRunning { name, args } => {
                Some(LiveContent::ToolComplete {
                    name,
                    args,
                    output,
                    status,
                })
            }
            other => {
                self.live = other;
                None
            }
        };

        if let Some(content) = completed {
            self.cement(content);
        }
        self.live = LiveContent::Spinner {
            label: "Thinking".to_string(),
        };
        self.busy = true;
    }

    pub fn on_turn_complete(&mut self) {
        self.cement_live();
        self.live = LiveContent::Empty;
        self.busy = false;
    }

    pub fn on_error(&mut self, message: String) {
        self.live = LiveContent::Error(message);
        self.busy = false;
    }

    pub fn on_usage(&mut self, input_tokens: u32, output_tokens: u32) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
    }

    pub fn cement_live(&mut self) {
        let content = std::mem::replace(&mut self.live, LiveContent::Empty);
        if !matches!(content, LiveContent::Empty | LiveContent::Spinner { .. }) {
            self.cement(content);
        }
    }

    fn cement(&mut self, content: LiveContent) {
        self.cemented.push(CementedItem {
            id: self.next_cement_id,
            content,
        });
        self.next_cement_id = self.next_cement_id.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{LiveContent, Mode, Screen, UiLayout};
    use pluto_engine::agent::{AgentEvent, ToolStatus};

    #[test]
    fn layout_cycles_classic_hybrid_zen() {
        let mut screen = Screen::new();
        assert_eq!(screen.layout, UiLayout::Classic);
        screen.cycle_layout();
        assert_eq!(screen.layout, UiLayout::Hybrid);
        screen.cycle_layout();
        assert_eq!(screen.layout, UiLayout::Zen);
        screen.cycle_layout();
        assert_eq!(screen.layout, UiLayout::Classic);
    }

    #[test]
    fn mode_toggles_between_plan_and_build() {
        let mut screen = Screen::new();
        assert_eq!(screen.mode, Mode::Build);
        screen.toggle_mode();
        assert_eq!(screen.mode, Mode::Plan);
        screen.toggle_mode();
        assert_eq!(screen.mode, Mode::Build);
    }

    #[test]
    fn tool_expansion_toggles_by_id() {
        let mut screen = Screen::new();
        assert!(!screen.is_tool_expanded(7));
        screen.toggle_tool(7);
        assert!(screen.is_tool_expanded(7));
        screen.toggle_tool(7);
        assert!(!screen.is_tool_expanded(7));
    }

    #[test]
    fn scroll_offset_saturates_and_resets() {
        let mut screen = Screen::new();
        assert_eq!(screen.scroll, 0);
        screen.scroll_up();
        assert_eq!(screen.scroll, 1);
        screen.scroll_down();
        assert_eq!(screen.scroll, 0);
        screen.scroll_down(); // already at bottom; saturate at 0
        assert_eq!(screen.scroll, 0);
        screen.scroll_up();
        screen.scroll_to_bottom();
        assert_eq!(screen.scroll, 0);
    }

    #[test]
    fn phase_switch_cements_previous_content() {
        let mut screen = Screen::new();
        screen.on_text_chunk("answer".to_string());
        screen.on_reasoning_chunk("reason".to_string());

        assert_eq!(screen.live, LiveContent::Reasoning("reason".to_string()));
        assert_eq!(
            screen.cemented[0].content,
            LiveContent::Markdown("answer".to_string())
        );
    }

    #[test]
    fn submitting_input_cements_echo_and_starts_spinner() {
        let mut screen = Screen::new();
        screen.input = "ls".to_string();

        assert_eq!(screen.submit_input().as_deref(), Some("ls"));
        assert_eq!(
            screen.cemented[0].content,
            LiveContent::Echo("ls".to_string())
        );
        assert_eq!(
            screen.live,
            LiveContent::Spinner {
                label: "Thinking".to_string()
            }
        );
        assert!(screen.is_busy());
    }

    #[test]
    fn tool_result_cements_result_and_returns_to_thinking() {
        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ToolStarted {
            id: "1".to_string(),
            name: "bash".to_string(),
            args: "ls".to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "1".to_string(),
            name: "bash".to_string(),
            output: "file.txt".to_string(),
            status: ToolStatus::Ok,
        });

        assert_eq!(screen.cemented.len(), 1);
        assert!(matches!(
            screen.cemented[0].content,
            LiveContent::ToolComplete { .. }
        ));
        assert_eq!(
            screen.live,
            LiveContent::Spinner {
                label: "Thinking".to_string()
            }
        );
    }
}
