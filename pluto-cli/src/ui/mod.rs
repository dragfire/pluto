pub mod util;

use crate::app::{AgentPhase, App};
use crate::theme::Theme;
use crossterm::style::Color;
use crossterm::style::Stylize;
use crossterm::{cursor, queue, terminal};
use std::io::{BufWriter, Stdout, Write, stdout};
use termimad::MadSkin;
use util::{count_rendered_lines, to_raw};

pub trait TerminalOps {
    fn hide_cursor(&mut self) -> std::io::Result<()>;
    fn show_cursor(&mut self) -> std::io::Result<()>;
    fn move_to_column(&mut self, col: u16) -> std::io::Result<()>;
    fn move_up(&mut self, rows: u16) -> std::io::Result<()>;
    fn clear_from_cursor_down(&mut self) -> std::io::Result<()>;
}

impl<W: Write> TerminalOps for W {
    fn hide_cursor(&mut self) -> std::io::Result<()> {
        queue!(self, cursor::Hide)
    }

    fn show_cursor(&mut self) -> std::io::Result<()> {
        queue!(self, cursor::Show)
    }

    fn move_to_column(&mut self, col: u16) -> std::io::Result<()> {
        queue!(self, cursor::MoveToColumn(col))
    }

    fn move_up(&mut self, rows: u16) -> std::io::Result<()> {
        queue!(self, cursor::MoveUp(rows))
    }

    fn clear_from_cursor_down(&mut self) -> std::io::Result<()> {
        queue!(self, terminal::Clear(terminal::ClearType::FromCursorDown))
    }
}

pub struct Renderer {
    stdout: BufWriter<Stdout>,
    /// Height of the live content region (active phase + spinner), in terminal rows.
    last_rendered_lines: u16,
    /// Height of the input bar, in terminal rows.
    last_input_lines: u16,
    tick: usize,
    pub theme: Theme,
    pub skin: MadSkin,
}

impl Renderer {
    pub fn new(theme: Theme) -> Self {
        Self {
            stdout: BufWriter::new(stdout()),
            last_rendered_lines: 0,
            last_input_lines: 1,
            tick: 0,
            theme,
            skin: MadSkin::default(),
        }
    }

    pub fn tick(&mut self) {
        self.tick += 1;
    }

    // ── Private helpers ────────────────────────────────────────────────────────

    /// Erases the entire live region (content + input bar prompt) and
    /// repositions the cursor at the start of that region.
    fn erase_live_region(&mut self) -> std::io::Result<()> {
        let total_up = self.last_rendered_lines + (self.last_input_lines - 1);
        self.stdout.move_to_column(0)?;
        if total_up > 0 {
            self.stdout.move_up(total_up)?;
        }
        self.stdout.clear_from_cursor_down()
    }

    /// Renders a single `AgentPhase` variant as raw-mode-safe text to stdout.
    /// Returns the number of terminal rows written.
    fn render_phase(&mut self, phase: &AgentPhase, width: u16) -> std::io::Result<u16> {
        match phase {
            AgentPhase::Streaming(text) => {
                // termimad handles its own ANSI styling for markdown.
                let formatted = format!("{}", self.skin.term_text(text));
                let lines = count_rendered_lines(&formatted, width);
                write!(self.stdout, "{}", to_raw(&formatted))?;
                Ok(lines)
            }

            AgentPhase::Reasoning(text) => {
                let lines = count_rendered_lines(text, width);
                write!(self.stdout, "{}", to_raw(text).clone().with(self.theme.reasoning))?;
                Ok(lines)
            }

            AgentPhase::ToolRunning { name, args } => {
                let block = format!("⚙  {}({})", name, args);
                let lines = count_rendered_lines(&block, width);
                write!(self.stdout, "{}", to_raw(&block).clone().with(self.theme.tool_call))?;
                Ok(lines)
            }

            AgentPhase::ToolComplete { name, args, output } => {
                let block = format!("⚙  {}({}) -> {}", name, args, output);
                let lines = count_rendered_lines(&block, width);
                write!(self.stdout, "{}", to_raw(&block).clone().with(self.theme.tool_result))?;
                Ok(lines)
            }

            AgentPhase::Error(e) => {
                let block = format!("❌ {}", e);
                let lines = count_rendered_lines(&block, width);
                write!(self.stdout, "{}", to_raw(&block).clone().with(self.theme.error))?;
                Ok(lines)
            }

            // Idle and Thinking have no content to render.
            AgentPhase::Idle | AgentPhase::Thinking => Ok(0),
        }
    }

    /// Draws the spinner line for busy phases. Returns rows written (always 1).
    fn draw_spinner(&mut self, label: &str, color: Color) -> std::io::Result<u16> {
        let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame = frames[self.tick % frames.len()];
        write!(self.stdout, "{} {}...\r\n", frame.with(color), label)?;
        Ok(1)
    }

    // ── Public API ─────────────────────────────────────────────────────────────

    /// Redraws the entire live region: active content + optional spinner + input bar.
    /// Called every tick from the main loop.
    pub fn draw(&mut self, app: &App) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));

        self.stdout.hide_cursor()?;
        self.erase_live_region()?;

        let mut drawn_lines = 0u16;

        if app.phase.has_content() {
            drawn_lines += self.render_phase(&app.phase, width)?;
        }

        if app.phase.is_busy() {
            drawn_lines += match &app.phase {
                AgentPhase::Thinking => self.draw_spinner("Thinking", self.theme.assistant)?,
                AgentPhase::ToolRunning { name, .. } => {
                    self.draw_spinner(name, self.theme.tool_call)?
                }
                _ => 0,
            };
        }

        self.last_rendered_lines = drawn_lines;
        self.draw_input(app)?;
        
        self.stdout.show_cursor()?;
        self.stdout.flush()
    }

    /// Permanently cements a finalized phase to the terminal scrollback buffer,
    /// then resets the live region tracking.
    /// Called when `App::handle_event` returns a `Some(prev_phase)`.
    pub fn print_finalized(&mut self, phase: AgentPhase) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));
        self.stdout.hide_cursor()?;
        self.erase_live_region()?;
        self.render_phase(&phase, width)?;
        self.last_rendered_lines = 0;
        self.last_input_lines = 1;
        self.stdout.show_cursor()?;
        self.stdout.flush()
    }

    /// Cements the input bar text to the scrollback buffer on Enter.
    /// Resets tracking so the next draw starts fresh below it.
    pub fn cement_input(&mut self) -> std::io::Result<()> {
        write!(self.stdout, "\r\n")?;
        self.last_input_lines = 1;
        self.last_rendered_lines = 0;
        self.stdout.flush()
    }

    fn draw_input(&mut self, app: &App) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));
        let prompt_len = 3 + app.input.chars().count();
        let input_lines = (prompt_len as u16 / width) + 1;

        write!(self.stdout, "{}", format!(">> {}", app.input).with(self.theme.user))?;

        self.last_input_lines = input_lines;
        Ok(())
    }
}
