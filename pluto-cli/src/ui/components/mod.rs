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
pub mod permissions_picker;
pub mod picker;
pub mod plan_handoff;
pub mod provider_setup;
pub mod session_picker;
pub mod status;
pub mod transcript;

use crate::ui::command::CommandRegistry;
use crate::ui::screen::Screen;
pub use pluto_tui::view::Behavior;

/// Everything a view needs to lay out its region: read-only `Screen` access
/// plus the shared line accumulator. Views mutate `lines` only — never
/// `Screen`.
#[derive(Debug, Clone, Copy)]
pub struct ViewEnv<'a> {
    pub screen: &'a Screen,
    pub registry: &'a CommandRegistry,
}

/// Layout facts the transcript discovers while rendering and the compositor
/// needs for separator policy. Returned from `render`, not written back through
/// the context — a view's output belongs in its return type.
#[derive(Debug, Clone, Copy, Default)]
pub struct TranscriptHints {
    pub cement_live_separator: bool,
}

pub type ViewContext<'a, 'state> = pluto_tui::view::ViewContext<'a, ViewEnv<'state>>;

/// Pluto's render contract over one screen region.
///
/// This is `pluto_tui::view::View` specialized to `ViewEnv`. It exists as its
/// own trait so no impl has to name a lifetime: the generic form forces
/// `impl View<ViewEnv<'_>> for X`, because an elided lifetime is not allowed
/// in an impl header path (E0726). Here the env is baked into the trait, so both
/// the header and the `&mut ViewContext` argument elide completely.
///
/// `Out` is a defaulted type parameter rather than an associated type so the
/// views that return nothing cost an impl no extra line.
pub trait RegionView<Out = ()> {
    fn render(&self, ctx: &mut ViewContext) -> Out;
}
