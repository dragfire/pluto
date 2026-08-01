pub mod model;
pub mod term;
pub mod view;

use std::io::Result;

use term::{StdoutSink, TermSink, repaint};
use termimad::MadSkin;
use view::{Frame, HitMap, layout};

use crate::theme::Theme;

pub struct Renderer<S: TermSink> {
    sink: S,
    theme: Theme,
    skin: MadSkin,
    previous: Frame,
    hits: HitMap,
    /// True until the first frame has been drawn; the first repaint clears the
    /// screen so the app owns the full alternate-buffer viewport.
    first: bool,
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
            hits: HitMap::new(),
            first: true,
        }
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
    }

    /// If a tool call is rendered on the given terminal row, return its cement
    /// id. Rows are absolute (0-based from the top of the viewport).
    pub fn hit_at(&self, row: u16) -> Option<u64> {
        self.hits.get(&row).copied()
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

        let (ops, hits) = repaint(&self.previous, &next, self.first);
        for op in &ops {
            self.sink.exec(op)?;
        }
        self.sink.flush()?;
        self.previous = next;
        self.hits = hits;
        self.first = false;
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
    fn tool_rows_are_hittable_and_toggle_expands_body() {
        let terminal = VirtualTerminal::new(40, 20);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();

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

        // Find the tool's row via the hit map, then toggle it and re-draw.
        let tool_row = (0..20u16).find(|row| renderer.hit_at(*row) == Some(1)).expect("tool row");
        let before = renderer.hit_at(tool_row);
        assert_eq!(before, Some(1));

        screen.toggle_tool(before.unwrap());
        renderer.draw(&mut screen, 40, 20).unwrap();

        let terminal = renderer.into_sink();
        let visible = terminal.visible_lines();
        assert!(visible.iter().any(|line| line.contains("file1")), "expanded body");
        assert!(visible.iter().any(|line| line.contains("file2")), "expanded body");
    }

    #[test]
    fn renderer_clears_and_top_anchors_the_full_viewport() {
        let terminal = VirtualTerminal::new(40, 8);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hello".to_string();
        renderer.draw(&mut screen, 40, 8).unwrap();

        // The first frame clears the whole screen and anchors at the top: the
        // status line is the last rendered row near the bottom, and rows above
        // it hold the input box prompt.
        let visible = renderer.into_sink().visible_lines();
        assert!(visible.iter().any(|line| line.contains("> hello")));
        assert!(visible.iter().any(|line| line.contains("[build]")));
    }
}

