//! Region views over centralized `Screen` state, plus behavior for the two
//! interactive regions and shared text-rendering helpers.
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
//! pair a behavior with a view. The two behaviors are dispatched explicitly by
//! `UiState`; this module deliberately has no registry or dynamic dispatch.

pub mod agent_picker;
pub mod approval;
pub mod input;
pub mod model_picker;
pub mod palette;
pub mod status;
pub mod text;
pub mod transcript;

use crate::theme::Theme;
use crate::ui::command::CommandRegistry;
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model::Screen;
use crate::ui::render::{Attributes, Region, RenderLine, Span};

/// Everything a view needs to lay out its region: read-only `Screen` access
/// plus the shared line accumulator. Views mutate `lines` only — never
/// `Screen`.
pub struct ViewContext<'a> {
    pub screen: &'a Screen,
    pub registry: &'a CommandRegistry,
    pub width: u16,
    pub theme: &'a Theme,
    /// Output accumulator, appended to in region order.
    pub lines: Vec<RenderLine>,
    /// Render-out from the input view: the column the caret sits at on the last
    /// composer row, consumed by `view::layout` for structural caret derivation.
    /// Unused by every other view.
    ///
    /// The *column*, not the prefix width it used to be. Only the input view
    /// knows how the prompt wrapped, and the caret belongs after the last
    /// wrapped row — not after the whole string, which is a column that does
    /// not exist once the input spans more than one row.
    pub input_caret_column: usize,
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
        theme: &'a Theme,
    ) -> Self {
        Self {
            screen,
            registry,
            width,
            theme,
            lines: Vec::new(),
            input_caret_column: 0,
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
    fn handle(&self, key: Key, screen: &mut Screen, registry: &CommandRegistry) -> Vec<UiEffect>;
}
