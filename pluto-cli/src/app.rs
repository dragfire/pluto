use std::usize;

use pluto_engine::agent::AgentEvent;

use crate::theme::Theme;

#[derive(Debug)]
pub(crate) enum OutputLine {
    Assistant(String),
    Reasoning(String),
    ToolCall {
        id: String,
        name: String,
        args: String,
        output: Option<String>,
    },
    Error(String),
}

#[derive(Debug, Default)]
pub(crate) enum AppStatus {
    #[default]
    Idle,
    Thinking,
    ToolRunning(String),
    Error(String),
}

pub(crate) struct App {
    pub session_id: String,
    pub status: AppStatus,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub should_quit: bool,
    pub agent_task: Option<tokio::task::AbortHandle>,
    pub active_line: Option<OutputLine>,
    pub input: String,
}

impl App {
    pub fn new(session_id: String) -> Self {
        Self {
            session_id,
            should_quit: false,
            status: AppStatus::Idle,
            input_tokens: 0,
            output_tokens: 0,
            agent_task: None,
            active_line: None,
            input: String::new(),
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
        self.set_status(AppStatus::Thinking);
        Some(std::mem::take(&mut self.input))
    }

    pub fn cancel_or_quit(&mut self) {
        if matches!(self.status, AppStatus::Thinking | AppStatus::ToolRunning(_)) {
            if let Some(handle) = self.agent_task.take() {
                handle.abort();
            }
            self.set_status(AppStatus::Idle);
            todo!("Print cancellation message to stdout");
        } else {
            self.should_quit = true;
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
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

    pub fn handle_event(&mut self, event: AgentEvent) -> Option<OutputLine> {
        let mut finalized = None;
        match event {
            AgentEvent::TextChunk(chunk) => {
                self.set_status(AppStatus::Idle);
                match &mut self.active_line {
                    Some(OutputLine::Assistant(s)) => s.push_str(&chunk),
                    _ => {
                        finalized = self.active_line.take();
                        self.active_line = Some(OutputLine::Assistant(chunk));
                    }
                }
            }
            AgentEvent::ReasoningChunk(chunk) => {
                self.set_status(AppStatus::Idle);
                match &mut self.active_line {
                    Some(OutputLine::Reasoning(s)) => s.push_str(&chunk),
                    _ => {
                        finalized = self.active_line.take();
                        self.active_line = Some(OutputLine::Reasoning(chunk));
                    }
                }
            }
            AgentEvent::ToolStarted { id, name, args } => {
                finalized = self.active_line.take();
                self.set_status(AppStatus::ToolRunning(name.clone()));
                self.active_line = Some(OutputLine::ToolCall {
                    id,
                    name,
                    args,
                    output: None,
                });
            }
            AgentEvent::ToolResult {
                id: _,
                name: _,
                output,
            } => {
                self.set_status(AppStatus::Thinking);
                if let Some(OutputLine::ToolCall { output: out, .. }) = &mut self.active_line {
                    *out = Some(output);
                }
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
                finalized = self.active_line.take();
                self.set_status(AppStatus::Error(e.clone()));
                self.active_line = Some(OutputLine::Error(e));
            }
        }
        finalized
    }
}
