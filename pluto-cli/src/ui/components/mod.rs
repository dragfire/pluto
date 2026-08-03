//! Component layer over centralized `Screen` state (component-extraction
//! milestone). A component pairs behavior with a view for one region:
//!
//! - `Behavior` handles events as pure transitions over `Screen` — it may only
//!   mutate `Screen` through its own methods, and returns the effects the
//!   reducer must perform. State stays centralized in `Screen`; components
//!   never own it.
//! - `View` lays out a region into a `ViewContext` (line accumulator). The
//!   signature enforces the render contract: a view sees `&Screen` (immutable)
//!   and mutates only the context — never UI state.
//!
//! Transcript and status are stateless views (no behavior); input and palette
//! pair a behavior with a view.

pub mod input;
pub mod palette;
pub mod status;
pub mod text;
pub mod transcript;

use crate::theme::Theme;
use crate::ui::command::CommandRegistry;
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model::Screen;
use crate::ui::render::{Attributes, Region, RenderLine, Span};
use termimad::MadSkin;

/// Everything a view needs to lay out its region: read-only `Screen` access
/// plus the shared line accumulator. Views mutate `lines` only — never
/// `Screen`.
pub struct ViewContext<'a> {
    pub screen: &'a Screen,
    pub registry: &'a CommandRegistry,
    pub width: u16,
    pub skin: &'a MadSkin,
    pub theme: &'a Theme,
    /// Output accumulator, appended to in region order.
    pub lines: Vec<RenderLine>,
    /// Render-out from the input view: the display width of the prompt prefix
    /// before the typed text, consumed by `view::layout` for structural caret
    /// derivation. Unused by every other view.
    pub input_prefix_width: usize,
    /// Whether the transcript emitted a cement-owned separator before live
    /// content. Transcript layout uses this to avoid adding a second spacer
    /// above the input box.
    pub cement_live_separator: bool,
}

impl<'a> ViewContext<'a> {
    pub fn new(
        screen: &'a Screen,
        registry: &'a CommandRegistry,
        width: u16,
        skin: &'a MadSkin,
        theme: &'a Theme,
    ) -> Self {
        Self {
            screen,
            registry,
            width,
            skin,
            theme,
            lines: Vec::new(),
            input_prefix_width: 0,
            cement_live_separator: false,
        }
    }

    /// Append one plain (unstyled) line.
    pub fn push_plain(&mut self, region: Region, text: impl Into<String>, cement_id: Option<u64>) {
        self.lines.push(RenderLine {
            region,
            spans: vec![Span::Plain(text.into())],
            cement_id,
            attributes: Attributes::default(),
        });
    }

    /// Append one line built from styled/raw spans.
    pub fn push(&mut self, region: Region, spans: Vec<Span>, cement_id: Option<u64>) {
        self.lines.push(RenderLine {
            region,
            spans,
            cement_id,
            attributes: Attributes::default(),
        });
    }

    /// Append a fully-constructed line (e.g. a palette row carrying a
    /// line-level reverse attribute).
    pub fn push_line(&mut self, line: RenderLine) {
        self.lines.push(line);
    }
}

/// A stateless rendering unit over one region of `Screen`. The signature
/// enforces the render contract: only the `ViewContext` line accumulator is
/// mutated, never `Screen`.
pub trait View {
    fn render(&self, ctx: &mut ViewContext);
}

/// An event handler for one region's behavior. Pure transition over
/// centralized state: `screen` is mutated only through `Screen`'s own methods,
/// and the returned effects are performed by the controller.
pub trait Behavior {
    fn handle(
        &mut self,
        key: Key,
        screen: &mut Screen,
        registry: &CommandRegistry,
    ) -> Vec<UiEffect>;
}
