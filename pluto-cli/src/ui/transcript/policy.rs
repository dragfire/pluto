//! Decisions shared by transcript state and transcript rendering.

use crate::ui::transcript::content::ActivityCall;
use pluto_engine::agent::ToolStatus;
use pluto_tui::markdown;
use pluto_tui::theme::Theme;

pub(crate) const REASONING_WINDOW_ROWS: usize = 3;
const MIN_TRANSCRIPT_WIDTH: u16 = 20;

/// Columns available to reasoning after its gutter. Both the live window and
/// its expansion use this width, so a resize cannot make their wrapping rules
/// diverge.
pub(crate) fn reasoning_body_width(width: u16) -> u16 {
    width.saturating_sub(2).max(1)
}

/// Whether reasoning can exceed the fixed live window at the narrowest
/// transcript width. The answer is width-free so expansion ordinals remain
/// stable when the terminal is resized.
pub(crate) fn reasoning_may_clip(text: &str) -> bool {
    // The theme only supplies colors here; the same Markdown layout pass used
    // by the renderer owns heading, list, and wrapping geometry.
    markdown::render(
        text,
        reasoning_body_width(MIN_TRANSCRIPT_WIDTH),
        &Theme::dark(),
    )
    .len()
        > REASONING_WINDOW_ROWS
}

/// Whether a settled activity call receives its full body below the compact
/// rail. Mutations and failures need their details; ordinary successful calls
/// are represented by the rail row.
pub(crate) fn is_promoted_call(call: &ActivityCall) -> bool {
    match call.status {
        Some(ToolStatus::Ok) => crate::ui::toolview::is_mutation(&call.name),
        Some(ToolStatus::Err | ToolStatus::Cancelled) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::reasoning_may_clip;

    #[test]
    fn clipping_policy_drops_trailing_blank_rows_before_the_budget_check() {
        assert!(!reasoning_may_clip("one\ntwo\nthree\n"));
        assert!(reasoning_may_clip("one\ntwo\nthree\nfour"));
    }

    #[test]
    fn clipping_policy_includes_markdown_block_geometry() {
        assert!(reasoning_may_clip("# a\n# b\n# c"));
    }
}
