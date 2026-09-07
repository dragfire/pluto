//! Decisions shared by transcript state and transcript rendering.

use crate::ui::transcript::content::ActivityCall;
use pluto_engine::agent::ToolStatus;
use pluto_tui::text::wrap_text;

pub(crate) const REASONING_WINDOW_ROWS: usize = 3;
const MIN_TRANSCRIPT_WIDTH: u16 = 20;

/// Columns available to reasoning after its gutter. Both the live window and
/// its expansion use this width, so a resize cannot make their wrapping rules
/// diverge.
pub(crate) fn reasoning_body_width(width: u16) -> u16 {
    width.saturating_sub(2).max(1)
}

/// Reasoning text wrapped for transcript display, with provider-ending blank
/// rows removed. This is the shared source for both the clipped live window
/// and the full expansion.
pub(crate) fn reasoning_rows(text: &str, width: u16) -> Vec<String> {
    let mut rows = wrap_text(text, width);
    while matches!(rows.last(), Some(row) if row.trim().is_empty()) {
        rows.pop();
    }
    rows
}

/// Whether reasoning can exceed the fixed live window at the narrowest
/// transcript width. The answer is width-free so expansion ordinals remain
/// stable when the terminal is resized.
pub(crate) fn reasoning_may_clip(text: &str) -> bool {
    reasoning_rows(text, reasoning_body_width(MIN_TRANSCRIPT_WIDTH)).len() > REASONING_WINDOW_ROWS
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
    use super::{reasoning_may_clip, reasoning_rows};

    #[test]
    fn reasoning_rows_wraps_and_drops_trailing_blank_rows() {
        assert_eq!(reasoning_rows("1234567890\n", 5), ["12345", "67890"]);
    }

    #[test]
    fn clipping_policy_drops_trailing_blank_rows_before_the_budget_check() {
        assert!(!reasoning_may_clip("one\ntwo\nthree\n"));
        assert!(reasoning_may_clip("one\ntwo\nthree\nfour"));
    }
}
