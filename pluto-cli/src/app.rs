use pluto_engine::agent::AgentEvent;

/// The single source of truth for what the agent is currently doing.
/// Replaces the old `AppStatus` + `active_line: Option<OutputLine>` pair.
/// Illegal combinations (e.g. Thinking + live assistant text) are now unrepresentable.
#[derive(Debug)]
pub(crate) enum AgentPhase {
    /// No agent turn in progress. Input bar is live.
    Idle,
    /// Waiting for the first token. Spinner shown.
    Thinking,
    /// Streaming assistant text. Spinner hidden.
    Streaming(String),
    /// Streaming reasoning/thinking tokens. Shown in a distinct style.
    Reasoning(String),
    /// A tool call is in-flight. Spinner shown alongside the tool name.
    ToolRunning { name: String, args: String },
    /// Tool call completed with its result. Ready to be finalized.
    ToolComplete { name: String, args: String, output: String },
    /// A terminal error state.
    Error(String),
}

impl AgentPhase {
    /// Returns true if this phase has renderable live content (not just a spinner).
    pub fn has_content(&self) -> bool {
        matches!(
            self,
            AgentPhase::Streaming(_)
                | AgentPhase::Reasoning(_)
                | AgentPhase::ToolRunning { .. }
                | AgentPhase::ToolComplete { .. }
                | AgentPhase::Error(_)
        )
    }

    /// Returns true if a spinner should be shown for this phase.
    pub fn is_busy(&self) -> bool {
        matches!(self, AgentPhase::Thinking | AgentPhase::ToolRunning { .. })
    }
}

pub(crate) struct App {
    pub session_id: String,
    pub phase: AgentPhase,
    pub input: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub should_quit: bool,
    pub agent_task: Option<tokio::task::AbortHandle>,
}

impl App {
    pub fn new(session_id: String) -> Self {
        Self {
            session_id,
            phase: AgentPhase::Idle,
            input: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            should_quit: false,
            agent_task: None,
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
        self.phase = AgentPhase::Thinking;
        Some(std::mem::take(&mut self.input))
    }

    pub fn cancel_or_quit(&mut self) {
        match self.phase {
            AgentPhase::Thinking
            | AgentPhase::Streaming(_)
            | AgentPhase::Reasoning(_)
            | AgentPhase::ToolRunning { .. } => {
                if let Some(handle) = self.agent_task.take() {
                    handle.abort();
                }
                self.phase = AgentPhase::Idle;
            }
            _ => {
                self.should_quit = true;
            }
        }
    }

    /// Handles an incoming agent event, transitioning the FSM.
    ///
    /// Returns the *previous* phase when a content-bearing transition occurs,
    /// so the caller can cement it to the terminal via `renderer.print_finalized(prev)`.
    pub fn handle_event(&mut self, event: AgentEvent) -> Option<AgentPhase> {
        match event {
            AgentEvent::TextChunk(chunk) => {
                // Accumulate into existing Streaming phase without a transition.
                if let AgentPhase::Streaming(s) = &mut self.phase {
                    s.push_str(&chunk);
                    return None;
                }
                // Any other phase → finalize it and start Streaming.
                let prev = self.take_finalized();
                self.phase = AgentPhase::Streaming(chunk);
                prev
            }

            AgentEvent::ReasoningChunk(chunk) => {
                if let AgentPhase::Reasoning(s) = &mut self.phase {
                    s.push_str(&chunk);
                    return None;
                }
                let prev = self.take_finalized();
                self.phase = AgentPhase::Reasoning(chunk);
                prev
            }

            AgentEvent::ToolStarted { id: _, name, args } => {
                // Always finalize whatever was live (e.g. trailing Streaming text).
                let prev = self.take_finalized();
                self.phase = AgentPhase::ToolRunning { name, args };
                prev
            }

            AgentEvent::ToolResult { id: _, name: _, output } => {
                // Replace ToolRunning with Thinking; return the completed call to cement.
                let prev = std::mem::replace(&mut self.phase, AgentPhase::Thinking);
                match prev {
                    AgentPhase::ToolRunning { name, args } => {
                        Some(AgentPhase::ToolComplete { name, args, output })
                    }
                    _ => None,
                }
            }

            AgentEvent::StreamUsage { input_tokens, output_tokens } => {
                self.input_tokens += input_tokens;
                self.output_tokens += output_tokens;
                None
            }

            AgentEvent::TurnComplete => {
                // Finalize whatever was streaming (last assistant text block).
                let prev = self.take_finalized();
                self.phase = AgentPhase::Idle;
                prev
            }

            AgentEvent::Error(e) => {
                // Discard any in-progress content; surface the error via draw().
                self.take_finalized();
                self.phase = AgentPhase::Error(e);
                None
            }
        }
    }

    /// If the current phase has cementable content, replaces it with `Idle`
    /// and returns the old phase. Otherwise returns `None`.
    fn take_finalized(&mut self) -> Option<AgentPhase> {
        if self.phase.has_content() {
            Some(std::mem::replace(&mut self.phase, AgentPhase::Idle))
        } else {
            None
        }
    }
}
