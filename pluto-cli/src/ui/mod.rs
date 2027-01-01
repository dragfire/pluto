/// The mark introducing the person's prompt: in the composer, in a queued
/// steer, and on the cemented echo.
///
/// One constant rather than a literal at each site — the composer computes its
/// caret column from this mark's width, so a site that disagreed about the
/// glyph would put the caret in the wrong column rather than merely look odd.
///
/// U+276F is East Asian *Ambiguous*, so a terminal configured to render
/// ambiguous width as 2 will disagree with `unicode-width`. U+203A has the same
/// exposure.
pub(crate) const PROMPT_MARKER: &str = "\u{276F}";

pub mod agent_picker;
pub(crate) mod background_jobs;
#[cfg(any(test, feature = "bench"))]
pub mod bench;
pub mod child_session;
pub mod command;
pub mod components;
pub mod contract;
pub mod experiments;
pub mod filter_list;
pub mod frame;
pub(crate) mod mcp_report;
pub mod modal;
pub mod model_picker;
pub mod overlay;
pub mod permissions_picker;
pub mod plan;
pub mod profile;
pub(crate) mod program_status;
pub mod provider_setup;
pub mod screen;
pub mod session_picker;
pub mod state;
pub mod subagent_picker;
pub mod task_list;
#[cfg(test)]
pub mod test_utils;
pub mod tips;
pub mod toolview;
pub mod transcript;
pub mod view;

#[cfg(test)]
mod regression_seeds;
#[cfg(test)]
mod repaint_invariants;
