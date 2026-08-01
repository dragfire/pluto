pub mod model;
pub mod term;
pub mod view;

use std::io::Result;

use term::{StdoutSink, TermSink, repaint};
use termimad::MadSkin;
use view::{Frame, layout};

use crate::theme::Theme;

pub struct Renderer<S: TermSink> {
    sink: S,
    theme: Theme,
    skin: MadSkin,
    previous: Frame,
    /// Watermark of the last cement row already emitted into scrollback.
    emitted_cement: u64,
}

impl Renderer<StdoutSink> {
    pub fn new(theme: Theme) -> Self {
        Self::with_sink(StdoutSink::new(), theme)
    }
}

impl<S: TermSink> Renderer<S> {
    pub fn with_sink(sink: S, theme: Theme) -> Self {
        Self {
            sink,
            theme,
            skin: MadSkin::default(),
            previous: Frame::default(),
            emitted_cement: 0,
        }
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
    }

    pub fn draw(
        &mut self,
        screen: &mut model::Screen,
        width: u16,
        terminal_height: u16,
    ) -> Result<()> {
        let mut next = layout(screen, width, terminal_height, &self.skin, &self.theme);
        if next.cement_live {
            screen.cement_live();
            next = layout(screen, width, terminal_height, &self.skin, &self.theme);
        }

        let (ops, emitted_cement) = repaint(&self.previous, &next, self.emitted_cement);
        for op in &ops {
            self.sink.exec(op)?;
        }
        self.sink.flush()?;
        self.previous = next;
        self.emitted_cement = emitted_cement;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::model::Screen;
    use crate::ui::term::VirtualTerminal;
    use pluto_engine::agent::AgentEvent;

    #[test]
    fn renderer_repaints_the_visible_screen_from_frames() {
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hello".to_string();
        renderer.draw(&mut screen, 40, 8).unwrap();

        screen.submit_input();
        screen.on_event(AgentEvent::TextChunk("answer".to_string()));
        renderer.draw(&mut screen, 40, 8).unwrap();

        let terminal = renderer.into_sink();
        let visible = terminal.visible_lines();
        assert!(visible.iter().any(|line| line.starts_with("> hello")));
        assert!(visible.iter().any(|line| line.starts_with("answer")));
        assert!(visible.iter().any(|line| line.contains("[build]")));
    }

    #[test]
    fn cursor_lands_in_the_input_area() {
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hi".to_string();
        renderer.draw(&mut screen, 40, 8).unwrap();

        let (col, row) = renderer.into_sink().cursor();
        // The input box is the last element above the single status line. With
        // a fresh screen the input content line sits one row above its bottom
        // border, pointed into square (col should be after "│ > hi": 4+2=6).
        assert_eq!(col, 6);
        assert!(row <= 3, "cursor should start from the top, got row {row}");
    }

    #[test]
    fn repeated_draws_do_not_clear_lines_above_the_input() {
        // Simulate typing: several draws with the cursor always ending in the
        // input area. Each repaint rewinds from the caret — not the terminal
        // bottom — so previously drawn transcript must not be wiped.
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();

        screen.submit_input();
        screen.on_event(AgentEvent::TextChunk("visible answer".to_string()));
        renderer.draw(&mut screen, 40, 8).unwrap();

        // Now type a couple of characters, redrawing each time.
        for ch in ['a', 'b', 'c'] {
            screen.push_char(ch);
            renderer.draw(&mut screen, 40, 8).unwrap();
        }

        let visible = renderer.into_sink().visible_lines().join("\n");
        // The cemented answer must survive the rewinds.
        assert!(
            visible.contains("visible answer"),
            "transcript cleared on redraw:\n{visible}"
        );
    }

    #[test]
    fn tool_output_scrolls_into_the_transcript() {
        let terminal = VirtualTerminal::new(40, 20);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();

        // A completed tool call is cemented and becomes part of the scrollback
        // transcript (text-only, no expander).
        screen.on_event(AgentEvent::ToolStarted {
            id: "t1".to_string(),
            name: "bash".to_string(),
            args: "ls".to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "t1".to_string(),
            name: "bash".to_string(),
            output: "file1\nfile2".to_string(),
            status: pluto_engine::agent::ToolStatus::Ok,
        });
        renderer.draw(&mut screen, 40, 20).unwrap();

        let visible = renderer.into_sink().visible_lines();
        let joined = visible.join("\n");
        assert!(joined.contains("file1"), "tool output in transcript: {joined}");
        assert!(joined.contains("file2"), "tool output in transcript: {joined}");
    }
}

