use pluto_engine::agent::AgentEvent;

use crate::theme::Theme;

#[derive(Debug, Default)]
pub(crate) enum AppStatus {
    #[default]
    Idle,
    Thinking,
    ToolRunning(String),
    Error(String),
}

#[derive(Debug)]
pub(crate) enum OutputLine {
    User(String),
    Assistant(String),
    Reasoning(String),
    ToolCall {
        id: String,
        name: String,
        args: String,
        output: Option<String>,
        is_expanded: bool,
    },
    Error(String),
    System(String),
}

impl OutputLine {
    /// Flat string representation for renderers that haven't switched to full match yet.
    pub fn content(&self) -> &str {
        match self {
            Self::User(s) | Self::Assistant(s) | Self::Reasoning(s) | Self::Error(s) | Self::System(s) => s,
            Self::ToolCall { name, .. } => name,
        }
    }
}

pub(crate) struct App {
    session_id: String,
    output_lines: Vec<OutputLine>,
    input: String,
    status: AppStatus,
    input_tokens: u32,
    output_tokens: u32,
    pub should_quit: bool,
    pub scroll: usize,
    pub agent_task: Option<tokio::task::AbortHandle>,
    pub theme: Theme,
}

impl App {
    pub fn new(session_id: String, theme: Theme) -> Self {
        Self {
            session_id,
            input: String::new(),
            output_lines: Vec::new(),
            scroll: 0,
            should_quit: false,
            status: AppStatus::Idle,
            input_tokens: 0,
            output_tokens: 0,
            agent_task: None,
            theme,
        }
    }

    pub fn cancel_or_quit(&mut self) {
        if matches!(self.status, AppStatus::Thinking | AppStatus::ToolRunning(_)) {
            if let Some(handle) = self.agent_task.take() {
                handle.abort();
            }
            self.status = AppStatus::Idle;
            self.push_line(OutputLine::System("🚫 Cancelled by user".into()));
        } else {
            self.should_quit = true;
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn output_lines(&self) -> &[OutputLine] {
        &self.output_lines
    }

    pub fn scroll_position(&self) -> usize {
        self.scroll
    }

    pub fn scroll_up(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_sub(amount);
    }

    pub fn scroll_down(&mut self, amount: usize) {
        let max = self.output_lines.len().saturating_sub(1);
        self.scroll = std::cmp::min(self.scroll + amount, max);
    }

    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn token_usage(&self) -> (u32, u32) {
        (self.input_tokens, self.output_tokens)
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn status(&self) -> &AppStatus {
        &self.status
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn set_status(&mut self, status: AppStatus) {
        self.status = status;
    }

    pub fn set_quit(&mut self) {
        self.should_quit = true;
    }

    pub fn push_char(&mut self, c: char) {
        self.input.push(c);
    }

    pub fn pop_char(&mut self) {
        self.input.pop();
    }

    /// Drains the input buffer, adds it to the output, sets status to Thinking,
    /// and returns the input string if it wasn't empty.
    pub fn submit_input(&mut self) -> Option<String> {
        let input = std::mem::take(&mut self.input);
        if input.is_empty() {
            return None;
        }

        self.push_line(OutputLine::User(format!("You: {}", input)));
        self.status = AppStatus::Thinking;

        Some(input)
    }

    pub fn push_line(&mut self, line: OutputLine) {
        let max_idx = self.output_lines.len().saturating_sub(1);
        let at_bottom = self.output_lines.is_empty() || self.scroll == max_idx;

        self.output_lines.push(line);

        if at_bottom {
            self.scroll = self.output_lines.len() - 1;
        }
    }

    pub fn update_tool_result(&mut self, id: &str, output: String) {
        for line in self.output_lines.iter_mut().rev() {
            if let OutputLine::ToolCall { id: tool_id, output: tool_output, .. } = line {
                if tool_id == id {
                    *tool_output = Some(output);
                    return;
                }
            }
        }
    }

    pub fn handle_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => {
                let max_idx = self.output_lines.len().saturating_sub(1);
                let at_bottom = self.output_lines.is_empty() || self.scroll == max_idx;

                let mut parts = chunk.split('\n');

                if let Some(first) = parts.next() {
                    match self.output_lines.last_mut() {
                        Some(OutputLine::Assistant(content)) => content.push_str(first),
                        _ => self.output_lines.push(OutputLine::Assistant(first.to_string())),
                    }
                }

                self.output_lines
                    .extend(parts.map(|p| OutputLine::Assistant(p.to_string())));

                if at_bottom {
                    self.scroll = self.output_lines.len().saturating_sub(1);
                }
            }

            AgentEvent::ReasoningChunk(chunk) => {
                let max_idx = self.output_lines.len().saturating_sub(1);
                let at_bottom = self.output_lines.is_empty() || self.scroll == max_idx;

                match self.output_lines.last_mut() {
                    Some(OutputLine::Reasoning(content)) => content.push_str(&chunk),
                    _ => self.output_lines.push(OutputLine::Reasoning(chunk)),
                }

                if at_bottom {
                    self.scroll = self.output_lines.len().saturating_sub(1);
                }
            }
            AgentEvent::ToolStarted { id, name, args } => {
                self.status = AppStatus::ToolRunning(name.clone());
                self.push_line(OutputLine::ToolCall {
                    id,
                    name,
                    args,
                    output: None,
                    is_expanded: false,
                });
            }
            AgentEvent::ToolResult { id, name: _, output } => {
                self.status = AppStatus::Thinking;
                self.update_tool_result(&id, output);
            }
            AgentEvent::StreamUsage {
                input_tokens,
                output_tokens,
            } => {
                self.input_tokens += input_tokens;
                self.output_tokens += output_tokens;
            }
            AgentEvent::TurnComplete => {
                self.status = AppStatus::Idle;
                self.push_line(OutputLine::System(String::new()));
            }
            AgentEvent::Error(e) => {
                self.status = AppStatus::Error(e.clone());
                self.push_line(OutputLine::Error(format!("❌ {}", e)));
            }
        }
    }
}
