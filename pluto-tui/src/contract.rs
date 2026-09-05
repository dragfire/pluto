//! Application-neutral input and reducer contracts.

/// Everything the terminal framework can hand an application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEvent<A> {
    Key(Key),
    Paste(String),
    Resize { width: u16, height: u16 },
    Tick,
    App(A),
}

/// A terminal key normalized away from the backend implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Backspace,
    Enter,
    Esc,
    Tab,
    BackTab,
    Up,
    Down,
    ShiftUp,
    ShiftDown,
    Left,
    Right,
    Ctrl(char),
    Alt(char),
    Home,
    End,
    PageUp,
    PageDown,
    Delete,
    Insert,
    Function(u8),
    ShiftLeft,
    ShiftRight,
}

/// A state machine that returns effects for its application shell to execute.
pub trait Reducer {
    type Event;
    type Effect;

    fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect>;
}
