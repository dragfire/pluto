//! Render-frame facade. Layout composition and bounded history replay live in
//! submodules; callers continue to use the established view API.

mod history;
mod layout;

#[cfg(test)]
pub(crate) use crate::ui::components::transcript::{render_item, render_tool};
pub use pluto_tui::frame::{Caret, Frame};
pub use pluto_tui::render::{Region, RenderLine};
#[cfg(test)]
pub use pluto_tui::text::strip_ansi;
#[cfg(test)]
pub(crate) use pluto_tui::text::wrap_text;

pub use history::render_history_tail;
#[cfg(test)]
pub use layout::{layout, normalize};
pub use layout::{
    layout_live_with_registry, layout_with_registry, normalize_live_with_registry,
    normalize_with_registry,
};

#[cfg(test)]
mod tests;
