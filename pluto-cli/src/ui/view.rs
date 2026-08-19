//! Render-frame facade over `view/layout.rs` and `view/history.rs`.
//!
//! Re-exports only what this module *produces*. It used to pass `Caret`,
//! `RenderLine`, `Region`, `strip_ansi` and `wrap_text` through as well, which
//! made framework types read as Pluto types and gave `Region` two paths to one
//! type — reached directly from `pluto_tui` five times as often as through
//! here. Those are named at their own crate now, including by this module's own
//! submodules, which were routing back up through the parent to reach them.
//!
//! `Frame` stays: it is what `layout` returns, so naming it here says something
//! about this module rather than merely forwarding.

mod history;
mod layout;

pub use pluto_tui::frame::Frame;

pub use history::render_history_tail;
#[cfg(test)]
pub use layout::{layout, normalize};
pub use layout::{
    layout_live_with_registry, layout_with_registry, normalize_live_with_registry,
    normalize_with_registry,
};

#[cfg(test)]
mod tests;
