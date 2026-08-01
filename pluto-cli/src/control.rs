//! Neutral driver -> UI intent contract.
//!
//! A driver (the real engine's `run_loop` or a mock engine) sends these
//! intents into the UI loop. Owning the type here — outside both the mock
//! module and the UI module — keeps `main.rs`'s event loop from naming any
//! mock-specific type.

/// An intent a driver sends into the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UiCommand {
    Prompt(String),
    Cancel,
    Quit,
}
