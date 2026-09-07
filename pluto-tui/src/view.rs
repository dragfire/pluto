//! Generic application view and behavior contracts.

use crate::contract::Key;
use crate::frame::{Caret, Frame};
use crate::render::{Attributes, Region, RenderLine, Span};
use crate::theme::Theme;

/// Per-frame view input and render output.
///
/// The environment is held *by value*: `E` is expected to be a small `Copy`
/// bundle of borrows (`ViewEnv { screen, registry }`), not a borrow of one.
/// Taking `&'a E` instead would make the type a reference to a bag of
/// references, forcing a second lifetime through every view signature.
#[derive(Debug)]
pub struct ViewContext<'a, E> {
    pub env: E,
    pub width: u16,
    pub theme: &'a Theme,
    pub lines: Vec<RenderLine>,
    /// Column on the last row of the view that claimed the caret.
    pub caret_column: Option<u16>,
}

impl<'a, E> ViewContext<'a, E> {
    pub fn new(env: E, width: u16, theme: &'a Theme) -> Self {
        Self {
            env,
            width: width.max(1),
            theme,
            lines: Vec::new(),
            caret_column: None,
        }
    }

    pub fn push_plain(&mut self, region: Region, text: impl Into<String>, cement_id: Option<u64>) {
        self.lines.push(RenderLine {
            region,
            // `Span::plain`, not the variant: the constructor is where the
            // control-sequence contract is applied.
            spans: vec![Span::plain(text)],
            cement_id,
            attributes: Attributes::default(),
        });
    }

    pub fn push(&mut self, region: Region, spans: Vec<Span>, cement_id: Option<u64>) {
        self.lines.push(RenderLine {
            region,
            spans,
            cement_id,
            attributes: Attributes::default(),
        });
    }

    pub fn push_line(&mut self, line: RenderLine) {
        self.lines.push(line);
    }
}

/// A statically-dispatched rendering unit over application state.
///
/// `Out` lets a view hand layout facts back to the compositor. It is a
/// defaulted type parameter rather than an associated type so the common
/// `Out = ()` case costs an impl nothing.
pub trait View<E, Out = ()> {
    fn render(&self, ctx: &mut ViewContext<E>) -> Out;
}

/// A statically-dispatched input transition over application state.
pub trait Behavior {
    type State: ?Sized;
    type Env: ?Sized;
    type Effect;

    fn handle(&self, key: Key, state: &mut Self::State, env: &Self::Env) -> Vec<Self::Effect>;
}

/// Application-selected frame metadata around the shared assembly protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBuilder {
    cement_live: bool,
    fallback_caret: Option<Caret>,
}

impl FrameBuilder {
    pub fn new() -> Self {
        Self {
            cement_live: false,
            fallback_caret: None,
        }
    }

    pub fn cement_live(mut self, cement_live: bool) -> Self {
        self.cement_live = cement_live;
        self
    }

    pub fn fallback_caret(mut self, caret: Option<Caret>) -> Self {
        self.fallback_caret = caret;
        self
    }

    pub fn finish<E>(self, ctx: ViewContext<'_, E>) -> Frame {
        let live_height = ctx
            .lines
            .iter()
            .filter(|line| line.region != Region::Cement)
            .count();
        let caret = derive_caret(&ctx.lines, live_height, ctx.caret_column, ctx.width)
            .or(self.fallback_caret);
        Frame {
            lines: ctx.lines,
            cement_live: self.cement_live,
            live_height,
            caret,
        }
    }
}

impl Default for FrameBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Locate the claimed caret relative to the bottom of the live tail.
pub fn derive_caret(
    lines: &[RenderLine],
    live_height: usize,
    caret_column: Option<u16>,
    width: u16,
) -> Option<Caret> {
    let caret_column = caret_column?;
    let caret_idx = lines
        .iter()
        .rposition(|line| line.region == Region::InputContent)?;
    let live_before_including_caret = lines[..=caret_idx]
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();
    Some(Caret {
        rows_up: crate::geometry::capped_u16(
            live_height.saturating_sub(live_before_including_caret),
        ),
        col: caret_column.min(width.max(4).saturating_sub(1)),
    })
}

#[cfg(test)]
mod tests {
    use super::{Behavior, FrameBuilder, View, ViewContext, derive_caret};
    use crate::contract::{Key, Reducer, UiEvent};
    use crate::render::Region;
    use crate::theme::Theme;

    #[derive(Debug, Default)]
    struct Counter {
        value: i64,
        editing: String,
    }

    #[test]
    fn view_context_accumulates_lines_for_a_non_screen_state() {
        let state = Counter::default();
        let theme = Theme::dark();
        let mut ctx = ViewContext::new(&state, 20, &theme);
        ctx.push_plain(Region::Cement, "old", Some(1));
        ctx.push_plain(Region::Live, "new", None);
        assert_eq!(ctx.lines[0].plain_text(), "old");
        assert_eq!(ctx.lines[1].region, Region::Live);
    }

    struct CounterView;

    impl View<&Counter> for CounterView {
        fn render(&self, ctx: &mut ViewContext<'_, &Counter>) {
            ctx.push_plain(Region::InputContent, ctx.env.editing.clone(), None);
            ctx.caret_column = Some(crate::geometry::capped_u16(ctx.env.editing.len()));
        }
    }

    #[test]
    fn a_view_claims_the_caret_and_others_leave_it_none() {
        let state = Counter {
            value: 0,
            editing: "abc".into(),
        };
        let theme = Theme::dark();
        let mut claimed = ViewContext::new(&state, 20, &theme);
        CounterView.render(&mut claimed);
        assert_eq!(claimed.caret_column, Some(3));
        let untouched = ViewContext::new(&state, 20, &theme);
        assert_eq!(untouched.caret_column, None);
    }

    #[test]
    fn derive_caret_places_the_caret_on_the_last_wrapped_row() {
        for (width, requested, expected) in [(1, 2, 2), (20, 7, 7), (80, 79, 79)] {
            let state = Counter::default();
            let theme = Theme::dark();
            let mut ctx = ViewContext::new(&state, width, &theme);
            ctx.push_plain(Region::InputContent, "界界", None);
            ctx.push_plain(Region::Status, "status", None);
            assert_eq!(
                derive_caret(&ctx.lines, 2, Some(requested), width),
                Some(crate::frame::Caret {
                    rows_up: 1,
                    col: expected
                })
            );
        }
    }

    #[test]
    fn frame_builder_assembles_lines_caret_and_live_height() {
        let state = Counter::default();
        let theme = Theme::dark();
        let mut ctx = ViewContext::new(&state, 20, &theme);
        ctx.push_plain(Region::Cement, "done", Some(1));
        ctx.push_plain(Region::InputContent, "edit", None);
        ctx.caret_column = Some(4);
        let frame = FrameBuilder::new().finish(ctx);
        assert_eq!(frame.lines.len(), 2);
        assert_eq!(frame.live_height, 1);
        assert_eq!(
            frame.caret,
            Some(crate::frame::Caret { rows_up: 0, col: 4 })
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum CounterEffect {
        Changed(i64),
    }
    struct CounterBehavior;
    impl Behavior for CounterBehavior {
        type State = Counter;
        type Env = i64;
        type Effect = CounterEffect;
        fn handle(&self, key: Key, state: &mut Counter, step: &i64) -> Vec<CounterEffect> {
            if key == Key::Up {
                state.value += step;
            }
            vec![CounterEffect::Changed(state.value)]
        }
    }

    #[test]
    fn behavior_mutates_a_non_screen_state_and_returns_app_effects() {
        let mut state = Counter::default();
        assert_eq!(
            CounterBehavior.handle(Key::Up, &mut state, &2),
            vec![CounterEffect::Changed(2)]
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum CounterEvent {
        Reset,
    }

    #[test]
    fn ui_event_carries_an_app_event_the_framework_never_names() {
        assert_eq!(
            UiEvent::App(CounterEvent::Reset),
            UiEvent::App(CounterEvent::Reset)
        );
    }

    impl Reducer for Counter {
        type Event = UiEvent<CounterEvent>;
        type Effect = CounterEffect;
        fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect> {
            match event {
                UiEvent::Key(key) => CounterBehavior.handle(key, self, &1),
                UiEvent::App(CounterEvent::Reset) => {
                    self.value = 0;
                    vec![CounterEffect::Changed(0)]
                }
                UiEvent::Paste(_) | UiEvent::Resize { .. } | UiEvent::Tick => Vec::new(),
            }
        }
    }

    #[test]
    fn a_reducer_over_a_non_screen_state_round_trips_key_to_effect() {
        let mut state = Counter::default();
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Up)),
            vec![CounterEffect::Changed(1)]
        );
    }
}
