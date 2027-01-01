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
//!
//! # Where a component's halves live
//!
//! A component with its own state is split across two files that share a name,
//! with the layer carried by the path:
//!
//! ```text
//! ui/session_picker.rs              SessionChoice, SessionPickerState
//! ui/components/session_picker.rs   SessionPickerView
//! ```
//!
//! The same holds for `agent_picker`, `model_picker`, `permissions_picker` and
//! `provider_setup`. The repeated file name is deliberate: the types differ
//! (`…State` / `…View`), and the `…Choice` row types in the state half are
//! imported across the runtime boundary — `runtime/effects.rs`, `control.rs`,
//! `contract.rs`, `bootstrap.rs` — so a path like `ui::overlay::…` or a
//! `_state` suffix would misdescribe what is actually a domain row.
//!
//! Two components do not follow it, and both are deliberate:
//!
//! - `plan_handoff`'s state is in `ui/plan.rs`, which is named for the wider
//!   job it also does — parsing a final plan out of assistant markdown.
//! - `approval`, `exit_confirmation`, `input`, `palette`, `status` and
//!   `transcript` have no state file at all: they read `Screen` through its
//!   immutable accessors, because their state is the composer and the transcript rather
//!   than anything a modal owns.

pub mod agent_picker;
pub mod approval;
pub(crate) mod background_jobs;
pub(crate) mod child_session;
pub mod exit_confirmation;
mod external_approval;
pub mod input;
pub mod model_picker;
pub mod palette;
pub mod permissions_picker;
pub mod picker;
pub mod plan_handoff;
pub mod provider_setup;
pub mod session_picker;
pub mod state_band;
pub mod status;
pub(crate) mod subagent;
pub(crate) mod subagent_picker;
pub mod task_list;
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
    /// Settled transcript content immediately precedes a front palette or
    /// approval surface, including when the rendered frame omits old history.
    pub cement_before_front_surface: bool,
    /// The last rendered transcript block needs a visual boundary before state
    /// chrome. Compact session updates provide their own boundary.
    pub state_band_boundary: bool,
    /// The live region is volatile activity detail rather than model Markdown.
    /// The state-band compositor may clip its middle rows to keep the composer
    /// visible on a short terminal.
    pub live_activity: bool,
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
