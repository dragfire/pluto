//! Terminal rendering primitives used by Pluto's application UI.

pub mod backend;
pub mod contract;
pub mod driver;
pub mod frame;
pub mod geometry;
pub mod input;
#[cfg(feature = "markdown")]
pub mod markdown;
pub mod render;
pub mod sanitize;
pub mod term;
pub mod text;
pub mod theme;
pub mod view;
