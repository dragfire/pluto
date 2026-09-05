//! A small, independent application proving the public framework boundary.

use pluto_tui::contract::{Key, Reducer, UiEvent};
use pluto_tui::frame::Frame;
use pluto_tui::render::Region;
use pluto_tui::text::wrap_text;
use pluto_tui::theme::Theme;
use pluto_tui::view::{Behavior, FrameBuilder, View, ViewContext};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Todo {
    id: u64,
    text: String,
    done: bool,
}

#[derive(Debug, Default)]
struct TodoState {
    items: Vec<Todo>,
    editing: String,
    filter: String,
    filter_open: bool,
    next_id: u64,
}

impl TodoState {
    fn visible_items(&self) -> impl Iterator<Item = &Todo> {
        self.items
            .iter()
            .filter(|todo| todo.text.contains(&self.filter))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TodoEvent {
    Seed(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TodoEffect {
    Added(u64),
}

struct TodoBehavior;

impl Behavior for TodoBehavior {
    type State = TodoState;
    type Env = ();
    type Effect = TodoEffect;

    fn handle(&self, key: Key, state: &mut TodoState, (): &()) -> Vec<TodoEffect> {
        match key {
            Key::Char('/') if state.editing.is_empty() => state.filter_open = true,
            Key::Char(character) => {
                if state.filter_open {
                    state.filter.push(character);
                } else {
                    state.editing.push(character);
                }
            }
            Key::Backspace => {
                if state.filter_open {
                    state.filter.pop();
                } else {
                    state.editing.pop();
                }
            }
            Key::Esc if state.filter_open => {
                state.filter_open = false;
                state.filter.clear();
            }
            Key::Enter if state.filter_open => state.filter_open = false,
            Key::Enter if !state.editing.is_empty() => {
                let id = state.next_id;
                state.next_id += 1;
                state.items.push(Todo {
                    id,
                    text: std::mem::take(&mut state.editing),
                    done: false,
                });
                return vec![TodoEffect::Added(id)];
            }
            Key::Enter => {}
            Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::Tab
            | Key::BackTab
            | Key::ShiftUp
            | Key::ShiftDown
            | Key::Ctrl(_)
            | Key::Alt(_)
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Delete
            | Key::Insert
            | Key::Function(_)
            | Key::ShiftLeft
            | Key::ShiftRight
            | Key::Esc => {}
        }
        Vec::new()
    }
}

impl Reducer for TodoState {
    type Event = UiEvent<TodoEvent>;
    type Effect = TodoEffect;

    fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect> {
        match event {
            UiEvent::Key(key) => TodoBehavior.handle(key, self, &()),
            UiEvent::Paste(text) => {
                self.editing.push_str(&text);
                Vec::new()
            }
            UiEvent::App(TodoEvent::Seed(items)) => {
                for text in items {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.items.push(Todo {
                        id,
                        text,
                        done: false,
                    });
                }
                Vec::new()
            }
            UiEvent::Resize { .. } | UiEvent::Tick => Vec::new(),
        }
    }
}

struct TodoListView;

impl View<&TodoState> for TodoListView {
    fn render(&self, ctx: &mut ViewContext<'_, &TodoState>) {
        for todo in ctx.env.visible_items() {
            let marker = if todo.done { "x" } else { " " };
            let prefix = format!("[{marker}] #{} ", todo.id);
            for (index, row) in wrap_text(&format!("{prefix}{}", todo.text), ctx.width)
                .into_iter()
                .enumerate()
            {
                let row = if index == 0 {
                    row
                } else {
                    format!("{}{}", " ".repeat(prefix.len()), row)
                };
                ctx.push_plain(Region::Cement, row, Some(todo.id + 1));
            }
        }
    }
}

struct FilterView;

impl View<&TodoState> for FilterView {
    fn render(&self, ctx: &mut ViewContext<'_, &TodoState>) {
        if ctx.env.filter_open {
            ctx.push_plain(Region::Palette, format!("filter: {}", ctx.env.filter), None);
        }
    }
}

struct ComposerView;

impl View<&TodoState> for ComposerView {
    fn render(&self, ctx: &mut ViewContext<'_, &TodoState>) {
        let rows = wrap_text(&format!("> {}", ctx.env.editing), ctx.width);
        for row in &rows {
            ctx.push_plain(Region::InputContent, row, None);
        }
        ctx.caret_column = rows.last().map(|row| {
            pluto_tui::geometry::capped_u16(unicode_width::UnicodeWidthStr::width(row.as_str()))
        });
    }
}

struct StatusView;

impl View<&TodoState> for StatusView {
    fn render(&self, ctx: &mut ViewContext<'_, &TodoState>) {
        let visible = ctx.env.visible_items().count();
        ctx.push_plain(
            Region::Status,
            format!("{visible} visible / {} total", ctx.env.items.len()),
            None,
        );
    }
}

fn layout(state: &TodoState, width: u16, theme: &Theme) -> Frame {
    let mut ctx = ViewContext::new(state, width, theme);
    TodoListView.render(&mut ctx);
    FilterView.render(&mut ctx);
    ComposerView.render(&mut ctx);
    StatusView.render(&mut ctx);
    FrameBuilder::new().finish(ctx)
}

fn main() {
    let mut state = TodoState::default();
    state.reduce(UiEvent::App(TodoEvent::Seed(vec![
        "press / to filter".into(),
        "type a task and press Enter".into(),
    ])));
    let theme = Theme::dark();
    for line in layout(&state, 80, &theme).lines {
        println!("{}", line.plain_text());
    }
}

#[cfg(test)]
mod tests {
    use super::{TodoEvent, TodoState, layout};
    use pluto_tui::contract::{Reducer, UiEvent};
    use pluto_tui::driver::FrameDriver;
    use pluto_tui::frame::FrameCompiler;
    use pluto_tui::geometry::{Position, Size};
    use pluto_tui::render::RenderFrame;
    use pluto_tui::term::VirtualTerminal;
    use pluto_tui::theme::Theme;

    #[test]
    fn independent_app_renders_through_the_virtual_terminal() {
        let mut state = TodoState::default();
        state.reduce(UiEvent::App(TodoEvent::Seed(vec![
            "ship framework".into(),
            "write docs".into(),
        ])));
        for character in "test".chars() {
            let event = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(character),
                crossterm::event::KeyModifiers::NONE,
            );
            let key = pluto_tui::input::translate_key(event).expect("character press");
            state.reduce(UiEvent::Key(key));
        }
        assert_eq!(state.editing, "test");
        let control = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('a'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        state.reduce(UiEvent::Key(
            pluto_tui::input::translate_key(control).unwrap(),
        ));
        assert_eq!(state.editing, "test", "control keys must not insert text");

        let theme = Theme::dark();
        let size = Size::new(40, 8);
        let compiled =
            FrameCompiler::new(theme.clone()).compile_layout(layout(&state, 40, &theme), size);
        let previous = RenderFrame {
            viewport: size,
            ..Default::default()
        };
        let mut driver = FrameDriver::with_viewport(
            VirtualTerminal::new(40, 8),
            size,
            Position::new(0, 0),
            Some(100),
        );
        driver.render(&compiled, &previous).expect("virtual render");

        let rows = driver.backend().visible_lines().join("\n");
        assert!(rows.contains("[ ] #0 ship framework"), "{rows}");
        assert!(rows.contains("[ ] #1 write docs"), "{rows}");
        assert!(rows.contains("> test"), "{rows}");
        assert!(rows.contains("2 visible / 2 total"), "{rows}");
    }
}
