use crate::app::{App, AppStatus, OutputLine};
use crate::theme::Theme;
use crossterm::style::Color;
use crossterm::style::Stylize;
use crossterm::{cursor, execute, terminal};
use std::io::{Stdout, stdout};
use termimad::MadSkin;

pub struct Renderer {
    stdout: Stdout,
    last_rendered_lines: u16,
    last_input_lines: u16,
    tick: usize,
    pub theme: Theme,
    pub skin: MadSkin,
}

fn count_rendered_lines(text: &str, width: u16) -> u16 {
    let clean_text = if text.ends_with('\n') {
        &text[..text.len() - 1]
    } else {
        text
    };
    if clean_text.is_empty() {
        return 1;
    }

    let mut count = 0;
    for line in clean_text.split('\n') {
        let chars = line.chars().count() as u16;
        if chars == 0 {
            count += 1;
        } else {
            count += (chars + width - 1) / width;
        }
    }
    count
}

impl Renderer {
    pub fn new(theme: Theme) -> Self {
        let skin = MadSkin::default();
        Self {
            stdout: stdout(),
            last_rendered_lines: 0,
            last_input_lines: 1,
            tick: 0,
            theme,
            skin,
        }
    }

    pub fn tick(&mut self) {
        self.tick += 1;
    }

    fn draw_spinner(&self, label: &str, color: Color) {
        let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame = frames[self.tick % frames.len()];
        print!("{} {}...\r\n", frame.with(color), label);
    }

    fn clear_spinner(&mut self) {}

    pub fn draw(&mut self, app: &App) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));
        let total_up = self.last_rendered_lines + (self.last_input_lines - 1);

        execute!(self.stdout, cursor::MoveToColumn(0))?;
        if total_up > 0 {
            execute!(self.stdout, cursor::MoveUp(total_up))?;
        }
        execute!(
            self.stdout,
            terminal::Clear(terminal::ClearType::FromCursorDown)
        )?;

        let mut drawn_lines = 0;

        if let Some(line) = &app.active_line {
            match line {
                OutputLine::Assistant(text) => {
                    self.clear_spinner();
                    let formatted_string = format!("{}", self.skin.term_text(&text));
                    let safe_string = formatted_string.replace('\n', "\r\n");
                    print!("{}", safe_string);
                    if !safe_string.ends_with("\r\n") {
                        print!("\r\n");
                    }
                    drawn_lines += formatted_string.lines().count() as u16;
                }
                OutputLine::Reasoning(text) => {
                    self.clear_spinner();
                    drawn_lines += count_rendered_lines(text, width);
                    let safe_string = text.replace('\n', "\r\n");
                    print!("{}", safe_string.clone().with(self.theme.reasoning));
                    if !safe_string.ends_with("\r\n") {
                        print!("\r\n");
                    }
                }
                OutputLine::ToolCall {
                    name, args, output, ..
                } => {
                    if let Some(out) = output {
                        let block = format!("⚙  {}({}) -> {}", name, args, out);
                        drawn_lines += count_rendered_lines(&block, width);
                        let safe_block = block.replace('\n', "\r\n");
                        print!("{}", safe_block.clone().with(self.theme.tool_result));
                        if !safe_block.ends_with("\r\n") {
                            print!("\r\n");
                        }
                    } else {
                        let block = format!("⚙  {}({})", name, args);
                        drawn_lines += count_rendered_lines(&block, width);
                        let safe_block = block.replace('\n', "\r\n");
                        print!("{}", safe_block.clone().with(self.theme.tool_call));
                        if !safe_block.ends_with("\r\n") {
                            print!("\r\n");
                        }
                    }
                }
                OutputLine::Error(e) => {
                    self.clear_spinner();
                    let block = format!("❌ {}", e);
                    drawn_lines += count_rendered_lines(&block, width);
                    let safe_block = block.replace('\n', "\r\n");
                    print!("{}", safe_block.clone().with(self.theme.error));
                    if !safe_block.ends_with("\r\n") {
                        print!("\r\n");
                    }
                }
            }
        }

        match app.status {
            AppStatus::Thinking => {
                self.draw_spinner("Thinking", self.theme.assistant);
                drawn_lines += 1;
            }
            AppStatus::ToolRunning(ref name) => {
                self.draw_spinner("Running", self.theme.tool_call);
                drawn_lines += 1;
            }
            _ => {}
        }

        self.last_rendered_lines = drawn_lines;

        self.draw_input(app)
    }

    fn draw_input(&mut self, app: &App) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));
        let prompt_len = 3 + app.input.chars().count();
        let input_lines = (prompt_len as u16 / width) + 1;

        use crossterm::style::Stylize;
        use std::io::Write;
        print!("{}", format!(">> {}", app.input).with(self.theme.user));
        self.stdout.flush()?;

        self.last_input_lines = input_lines;
        Ok(())
    }

    pub fn print_finalized(&mut self, _app: &App, line: OutputLine) -> std::io::Result<()> {
        let width = terminal::size()?.0;
        let total_up = self.last_rendered_lines + (self.last_input_lines - 1);

        execute!(self.stdout, cursor::MoveToColumn(0))?;
        if total_up > 0 {
            execute!(self.stdout, cursor::MoveUp(total_up))?;
        }
        execute!(
            self.stdout,
            terminal::Clear(terminal::ClearType::FromCursorDown)
        )?;

        match line {
            OutputLine::Assistant(text) => {
                let formatted_string = format!("{}", self.skin.term_text(&text));
                let safe_string = formatted_string.replace('\n', "\r\n");
                print!("{}", safe_string);
                if !safe_string.ends_with("\r\n") {
                    print!("\r\n");
                }
            }
            OutputLine::Reasoning(text) => {
                let safe_string = text.replace('\n', "\r\n");
                print!("{}", safe_string.clone().with(self.theme.reasoning));
                if !safe_string.ends_with("\r\n") {
                    print!("\r\n");
                }
            }
            OutputLine::ToolCall {
                name, args, output, ..
            } => {
                if let Some(out) = output {
                    let block = format!("⚙  {}({}) -> {}", name, args, out);
                    let safe_block = block.replace('\n', "\r\n");
                    print!("{}", safe_block.clone().with(self.theme.tool_result));
                    if !safe_block.ends_with("\r\n") {
                        print!("\r\n");
                    }
                } else {
                    let block = format!("⚙  {}({})", name, args);
                    let safe_block = block.replace('\n', "\r\n");
                    print!("{}", safe_block.clone().with(self.theme.tool_call));
                    if !safe_block.ends_with("\r\n") {
                        print!("\r\n");
                    }
                }
            }
            OutputLine::Error(e) => {
                let block = format!("❌ {}", e);
                let safe_block = block.replace('\n', "\r\n");
                print!("{}", safe_block.clone().with(self.theme.error));
                if !safe_block.ends_with("\r\n") {
                    print!("\r\n");
                }
            }
        }

        self.last_rendered_lines = 0;
        self.last_input_lines = 1;
        Ok(())
    }

    pub fn cement_input(&mut self) -> std::io::Result<()> {
        print!("\r\n");
        self.last_input_lines = 1;
        self.last_rendered_lines = 0;
        Ok(())
    }

    pub fn finalize_turn(&mut self) -> std::io::Result<()> {
        self.last_rendered_lines = 0;
        Ok(())
    }
}
