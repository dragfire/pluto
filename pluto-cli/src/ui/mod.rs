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
    /// Terminal row where the viewport is anchored. Captured from the cursor
    /// on the first draw so we draw from the current cursor, not terminal top.
    base_row: u16,
    base_row_set: bool,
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
            base_row: 0,
            base_row_set: false,
        }
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
    }

    /// If a tool call is rendered on the given terminal row, return its cement
    /// id. Rows are absolute (0-based from the terminal top).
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

        if !self.base_row_set {
            self.base_row = self.sink.cursor_row()?;
            self.base_row_set = true;
        }

        let (ops, hits) = repaint(&self.previous, &next, self.base_row);
        for op in &ops {
            self.sink.exec(op)?;
        }
        self.sink.flush()?;
        self.previous = next;
        self.hits = hits;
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
    fn renderer_anchors_drawing_at_the_current_cursor_row() {
        // Cursor starts at row 2; rendering must start there, not at row 0.
        let terminal = VirtualTerminal::with_cursor(40, 8, 2);
        let mut renderer = Renderer::with_sink(terminal, Theme::dark());
        let mut screen = Screen::new();
        screen.input = "hello".to_string();
        renderer.draw(&mut screen, 40, 8).unwrap();

        // The bottom status row is the last drawn line; its position must be
        // base (2) + relative, i.e. the bottom of the anchor block.
        let visible = renderer.into_sink().visible_lines();
        // Rows at/above the anchor (0 and 1) must remain untouched/blank.
        assert_eq!(visible[0], "                                        ");
        assert_eq!(visible[1], "                                        ");
        assert!(visible.iter().skip(2).any(|line| line.contains("[build]")));
    }
}

