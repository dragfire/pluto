use crate::app::{App, OutputLine};
use crate::theme::Theme;
use std::io::{stdout, Stdout};
use termimad::MadSkin;
use crossterm::{cursor, execute, terminal};

pub struct Renderer {
    stdout: Stdout,
    last_rendered_lines: u16,
    tick: usize,
    pub theme: Theme,
    pub skin: MadSkin,
}

fn count_rendered_lines(text: &str, width: u16) -> u16 {
    let clean_text = if text.ends_with('\n') { &text[..text.len()-1] } else { text };
    if clean_text.is_empty() { return 1; }
    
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
            tick: 0,
            theme,
            skin,
        }
    }

    pub fn tick(&mut self) {
        self.tick += 1;
    }

    pub fn draw_stream(&mut self, app: &App) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));
        let prompt_len = 3 + app.input.chars().count();
        let input_lines = (prompt_len as u16 / width) + 1;
        
        let total_up = self.last_rendered_lines + (input_lines - 1);
        
        execute!(self.stdout, cursor::MoveToColumn(0))?;
        if total_up > 0 {
            execute!(self.stdout, cursor::MoveUp(total_up))?;
        }
        execute!(self.stdout, terminal::Clear(terminal::ClearType::FromCursorDown))?;

        self.last_rendered_lines = 0;
        
        use crossterm::style::Stylize;
        match app.status {
            crate::app::AppStatus::Thinking => {
                let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let frame = frames[self.tick % frames.len()];
                println!("{} Thinking...", frame.with(self.theme.assistant));
                self.last_rendered_lines = 1;
            }
            crate::app::AppStatus::ToolRunning(ref name) => {
                let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let frame = frames[self.tick % frames.len()];
                println!("{} Running {}...", frame.with(self.theme.tool_call), name);
                self.last_rendered_lines = 1;
            }
            _ => {
                if let Some(line) = &app.active_line {
                    match line {
                        OutputLine::Assistant(text) => {
                            let formatted_string = format!("{}", self.skin.term_text(&text));
                            print!("{}", formatted_string);
                            if !formatted_string.ends_with('\n') {
                                println!();
                            }
                            self.last_rendered_lines = formatted_string.lines().count() as u16;
                        }
                        OutputLine::Reasoning(text) => {
                            self.last_rendered_lines = count_rendered_lines(text, width);
                            let formatted_string = format!("{}", text.clone().with(self.theme.reasoning));
                            println!("{}", formatted_string);
                        }
                        OutputLine::ToolCall { name, args, output, .. } => {
                            if let Some(out) = output {
                                let block = format!("⚙  {}({}) -> {}", name, args, out);
                                self.last_rendered_lines = count_rendered_lines(&block, width);
                                println!("{}", block.with(self.theme.tool_result));
                            } else {
                                let block = format!("⚙  {}({})", name, args);
                                self.last_rendered_lines = count_rendered_lines(&block, width);
                                println!("{}", block.with(self.theme.tool_call));
                            }
                        }
                        OutputLine::Error(e) => {
                            let block = format!("❌ {}", e);
                            self.last_rendered_lines = count_rendered_lines(&block, width);
                            println!("{}", block.with(self.theme.error));
                        }
                    }
                }
            }
        }
        
        self.draw_input(app)
    }

    pub fn draw_input(&mut self, app: &App) -> std::io::Result<()> {
        let (width, _) = terminal::size().unwrap_or((80, 24));
        let prompt_len = 3 + app.input.chars().count();
        let input_lines = (prompt_len as u16 / width) + 1;
        
        execute!(self.stdout, cursor::MoveToColumn(0))?;
        if input_lines > 1 {
            execute!(self.stdout, cursor::MoveUp(input_lines - 1))?;
        }
        execute!(self.stdout, terminal::Clear(terminal::ClearType::FromCursorDown))?;
        
        use crossterm::style::Stylize;
        use std::io::Write;
        print!("{}", format!(">> {}", app.input).with(self.theme.user));
        self.stdout.flush()
    }

    pub fn finalize_turn(&mut self) -> std::io::Result<()> {
        self.last_rendered_lines = 0;
        Ok(())
    }
}
