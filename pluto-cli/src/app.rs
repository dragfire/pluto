use pluto_engine::agent::AgentEvent;

#[derive(Debug, Default)]
pub(crate) enum AppStatus {
    #[default]
    Idle,
    Thinking,
    ToolRunning(String),
    Error(String),
}

#[derive(Debug, Default)]
pub(crate) struct App {
    session_id: String,
    output_lines: Vec<String>,
    input: String,
    status: AppStatus,
    input_tokens: u32,
    output_tokens: u32,
    pub should_quit: bool,
    pub scroll: usize,
    pub agent_task: Option<tokio::task::AbortHandle>,
}

impl App {
    pub fn new(session_id: String) -> Self {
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
        }
    }

    pub fn cancel_or_quit(&mut self) {
        if matches!(self.status, AppStatus::Thinking | AppStatus::ToolRunning(_)) {
            if let Some(handle) = self.agent_task.take() {
                handle.abort();
            }
            self.status = AppStatus::Idle;
            self.push_line("🚫 Cancelled by user".to_string());
        } else {
            self.should_quit = true;
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn output_lines(&self) -> &[String] {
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
        
        self.push_line(format!("You: {}", input));
        self.status = AppStatus::Thinking;
        
        Some(input)
    }

    pub fn push_line(&mut self, line: String) {
        let max_idx = self.output_lines.len().saturating_sub(1);
        let at_bottom = self.output_lines.is_empty() || self.scroll == max_idx;
        
        self.output_lines.push(line);
        
        if at_bottom {
            self.scroll = self.output_lines.len() - 1;
        }
    }

    pub fn handle_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextChunk(chunk) => {
                let max_idx = self.output_lines.len().saturating_sub(1);
                let at_bottom = self.output_lines.is_empty() || self.scroll == max_idx;

                for (i, part) in chunk.split('\n').enumerate() {
                    if i == 0 {
                        match self.output_lines.last_mut() {
                            Some(last) => last.push_str(part),
                            None => self.output_lines.push(part.to_string()),
                        }
                    } else {
                        self.output_lines.push(part.to_string());
                    }
                }

                if at_bottom {
                    self.scroll = self.output_lines.len().saturating_sub(1);
                }
            }

            AgentEvent::ReasoningChunk(chunk) => {
                let max_idx = self.output_lines.len().saturating_sub(1);
                let at_bottom = self.output_lines.is_empty() || self.scroll == max_idx;

                for (i, part) in chunk.split('\n').enumerate() {
                    if i == 0 {
                        match self.output_lines.last_mut() {
                            Some(last) => {
                                // If the last line is empty or just created, prefix it
                                if last.is_empty() {
                                    last.push_str("💭 ");
                                }
                                last.push_str(part);
                            }
                            None => self.output_lines.push(format!("💭 {}", part)),
                        }
                    } else {
                        self.output_lines.push(format!("💭 {}", part));
                    }
                }

                if at_bottom {
                    self.scroll = self.output_lines.len().saturating_sub(1);
                }
            }
            AgentEvent::ToolStarted { name, args } => {
                self.status = AppStatus::ToolRunning(name.clone());
                self.push_line(format!("Tool: {}({})", name, args));
            }
            AgentEvent::ToolResult { name, output } => {
                self.status = AppStatus::Thinking;
                let truncated = if output.chars().count() > 50 {
                    format!("{}...", output.chars().take(47).collect::<String>())
                } else {
                    output
                };
                self.push_line(format!("Tool Result: {}", truncated));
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
            }
            AgentEvent::Error(e) => {
                self.status = AppStatus::Error(e.clone());
                self.push_line(format!("❌ Error: {}", e));
            }
        }
    }
}
