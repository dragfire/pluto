//! Render-frame facade over `view/layout.rs` and `view/history.rs`.
//!
//! Re-exports only what this module *produces*. Forwarding framework types —
//! `Caret`, `RenderLine`, `Region`, `strip_ansi`, `wrap_text` — makes them read
//! as Pluto types and gives each one two import paths that drift in popularity.
//! They are named at `pluto_tui` instead, by this module's own submodules too.
//!
//! `Frame` stays: it is what `layout` returns, so naming it here says something
//! about this module rather than merely forwarding.

mod history;
mod layout;

pub use pluto_tui::frame::Frame;

pub use history::render_history_tail;
pub(crate) use layout::{
    LayoutFeedback, TrackedLayout, layout_live_with_registry_visibility,
    layout_tracked_with_registry, normalize_live_with_registry_visibility,
    normalize_tracked_with_registry, normalize_with_registry_visibility,
};
#[cfg(test)]
pub use layout::{layout, normalize};
pub use layout::{
    layout_live_with_registry, layout_with_registry, normalize_live_with_registry,
    normalize_with_registry,
};

#[cfg(test)]
mod tests;
