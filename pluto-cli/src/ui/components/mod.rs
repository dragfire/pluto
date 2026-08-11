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
pub mod exit_confirmation;
pub mod input;
pub mod model_picker;
pub mod palette;
pub mod status;
pub mod transcript;

use crate::ui::command::CommandRegistry;
use crate::ui::model::Screen;
pub use pluto_tui::view::{Behavior, View};

/// Everything a view needs to lay out its region: read-only `Screen` access
/// plus the shared line accumulator. Views mutate `lines` only — never
/// `Screen`.
#[derive(Debug, Clone, Copy)]
pub struct ViewEnv<'a> {
    pub screen: &'a Screen,
    pub registry: &'a CommandRegistry,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TranscriptHints {
    pub cement_live_separator: bool,
}

pub type ViewContext<'a, 'state> =
    pluto_tui::view::ViewContext<'a, ViewEnv<'state>, TranscriptHints>;
