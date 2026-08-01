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

    #[cfg(test)]
    pub fn sink(&self) -> &S {
        &self.sink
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
        assert!(
            joined.contains("file1"),
            "tool output in transcript: {joined}"
        );
        assert!(
            joined.contains("file2"),
            "tool output in transcript: {joined}"
        );
    }
}

/// Property tests for the inline-repaint invariants (see
/// `UI_INLINE_REPAINT_PLAN.md`): over random event sequences the cemented
/// scrollback must be append-only, the cursor must always rest at the input
/// caret, no transcript line may be lost, and the visible tail must equal the
/// frame's live region.
#[cfg(test)]
mod repaint_proptests {
    use super::Renderer;
    use crate::theme::Theme;
    use crate::ui::model::{Screen, UiLayout};
    use crate::ui::term::VirtualTerminal;
    use crate::ui::view;
    use proptest::prelude::*;
    use pluto_engine::agent::{AgentEvent, ToolStatus};

    /// A random mutation applied to the screen.
    #[derive(Debug, Clone)]
    enum Step {
        Push(char),
        Pop,
        Submit,
        Text(String),
        Reason(String),
        ToolOk,
        ToolErr,
        TurnComplete,
        Usage(u32, u32),
        Error(String),
        Tick,
    }

    fn step_strategy() -> impl Strategy<Value = Step> {
        let wide = prop_oneof![Just('界'), Just('a'), Just('汉'), Just(' '), Just('x')];
        prop_oneof![
            wide.prop_map(Step::Push).boxed(),
            Just(Step::Pop).boxed(),
            Just(Step::Submit).boxed(),
            proptest::string::string_regex("[a-z]{0,12}")
                .unwrap()
                .prop_map(Step::Text)
                .boxed(),
            proptest::string::string_regex("[a-z]{0,12}")
                .unwrap()
                .prop_map(Step::Reason)
                .boxed(),
            Just(Step::ToolOk).boxed(),
            Just(Step::ToolErr).boxed(),
            Just(Step::TurnComplete).boxed(),
            (0u32..500, 0u32..500)
                .prop_map(|(i, o)| Step::Usage(i, o))
                .boxed(),
            Just(Step::Error("boom".to_string())).boxed(),
            Just(Step::Tick).boxed(),
        ]
    }

    fn apply(screen: &mut Screen, step: &Step) {
        match step {
            Step::Push(c) => screen.push_char(*c),
            Step::Pop => screen.pop_char(),
            Step::Submit => {
                screen.submit_input();
            }
            Step::Text(t) => screen.on_event(AgentEvent::TextChunk(t.clone())),
            Step::Reason(t) => screen.on_event(AgentEvent::ReasoningChunk(t.clone())),
            Step::ToolOk => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "t".into(),
                    name: "bash".into(),
                    args: "ls".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "t".into(),
                    name: "bash".into(),
                    output: "file1\nfile2".into(),
                    status: ToolStatus::Ok,
                });
            }
            Step::ToolErr => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "t".into(),
                    name: "bash".into(),
                    args: "ls".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "t".into(),
                    name: "bash".into(),
                    output: "boom".into(),
                    status: ToolStatus::Err,
                });
            }
            Step::TurnComplete => screen.on_event(AgentEvent::TurnComplete),
            Step::Usage(i, o) => screen.on_event(AgentEvent::StreamUsage {
                input_tokens: *i,
                output_tokens: *o,
            }),
            Step::Error(e) => screen.on_event(AgentEvent::Error(e.clone())),
            Step::Tick => screen.tick(),
        }
    }

    /// Expected cemented text (ANSI-stripped, wrapped to `width`) from the
    /// screen model.
    fn expected_cement(screen: &Screen, width: u16) -> Vec<String> {
        let skin = termimad::MadSkin::default();
        let theme = Theme::dark();
        screen
            .cemented
            .iter()
            .flat_map(|item| {
                view::render_cemented_item_for_proptest(
                    item,
                    width,
                    0,
                    &skin,
                    &theme,
                    screen.layout,
                )
            })
            .map(|s| view::strip_ansi(&s))
            .collect()
    }

    proptest! {
        #[test]
        fn repaint_preserves_invariants(
            steps in proptest::collection::vec(step_strategy(), 1..40),
            width in 10u16..120u16,
            height in 4u16..40u16,
            layout in prop_oneof![
                Just(UiLayout::Classic),
                Just(UiLayout::Hybrid),
                Just(UiLayout::Zen),
            ],
        ) {
            let mut screen = Screen::new();
            screen.layout = layout;
            let mut renderer = Renderer::with_sink(VirtualTerminal::new(width, height), Theme::dark());
            let mut prev_scrollback: Vec<String> = Vec::new();

            for step in &steps {
                apply(&mut screen, step);
                renderer.draw(&mut screen, width, height).unwrap();

                // (a) scrollback is prefix-stable (append-only).
                let current = renderer.sink().scrollback_lines();
                assert!(
                    current.starts_with(&prev_scrollback),
                    "scrollback mutated: prev={prev_scrollback:?} cur={current:?}"
                );
                prev_scrollback = current;

                // (b) cursor rests at the input caret column.
                let (col, _row) = renderer.sink().cursor();
                let prefix = "│ > ";
                let expected_col = (unicode_width::UnicodeWidthStr::width(prefix)
                    + unicode_width::UnicodeWidthStr::width(screen.input.as_str()))
                    .min((width.saturating_sub(1)) as usize) as u16;
                assert_eq!(col, expected_col, "input={:?} w={width}", screen.input);
            }

            // (c) no transcript loss: each expected cemented line is present
            // at least once in scrollback ++ screen. Rows are space-padded,
            // wrapping/padding inserts whitespace, and VirtualTerminal fills a
            // wide char's trailing column with `' '` — so compare on the
            // whitespace-free content only (the goal here is no-loss, not
            // exact spacing).
            fn norm(s: &str) -> String {
                s.chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
            }
            let expected: Vec<String> = expected_cement(&screen, width)
                .iter()
                .map(|s| norm(s))
                .collect();
            let visible: Vec<String> = renderer
                .sink()
                .visible_lines()
                .iter()
                .map(|s| norm(&crate::ui::view::strip_ansi(s)))
                .collect();
            let scroll: Vec<String> = prev_scrollback
                .iter()
                .map(|s| norm(&crate::ui::view::strip_ansi(s)))
                .collect();
            let mut pool = Vec::new();
            pool.extend(visible.iter().cloned());
            pool.extend(scroll.iter().cloned());
            for line in &expected {
                assert!(
                    pool.contains(line),
                    "cemented line not present anywhere: {line:?} (pool has {pool:?})"
                );
            }
        }
    }
}
