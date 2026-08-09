//! Status region: the token/context summary line below the input box.
//! Stateless view; no behavior.

use crate::ui::components::text::{styled, wrap_styled};
use crate::ui::components::{View, ViewContext};
use crate::ui::render::Region;

/// Renders the status line:
/// `[mode] layout  ctx used/limit  in N  out N  model <id>`, one ink per segment
/// drawn from the theme palette — operating mode in `status`, labels and the
/// context limit in `muted`, live metrics in accent slots, model id in
/// `assistant`; the `model` segment appears only when a model is set.
pub struct StatusView;

impl View for StatusView {
    fn render(&self, ctx: &mut ViewContext) {
        let screen = ctx.screen;
        let theme = ctx.theme;
        // Spaces are embedded in their segment's text so the plain
        // concatenation is byte-identical to the old single-string format:
        // "[plan] transcript  ctx 100/200k  in 42  out 7". `wrap_styled`
        // keeps every byte when it wraps, so the borders stay preserved too.
        let mut parts = vec![
            styled(&format!("[{}]", screen.mode.label()), theme.status),
            styled(&format!(" {}", screen.layout.label()), theme.muted),
            styled("  ctx ", theme.muted),
            styled(&compact(screen.context_tokens), theme.tool_call),
            styled(&format!("/{}", compact(screen.context_limit)), theme.muted),
            styled("  in ", theme.muted),
            styled(&compact(screen.input_tokens), theme.tool_result),
            styled("  out ", theme.muted),
            styled(&compact(screen.output_tokens), theme.reasoning),
        ];
        // The active model id, when one is set, hangs off the right edge after
        // the metrics. Kept behind `out N` so `transcript  ctx` stays contiguous
        // (the native-history rebuild in `tests/tmux_resize_reflow.rs` keys off
        // that adjacency), and so the measured token columns don't shift as the
        // model id's width varies.
        if !screen.model.is_empty() {
            parts.push(styled("  model ", theme.muted));
            parts.push(styled(&screen.model, theme.assistant));
        }
        for row in wrap_styled(&parts, ctx.width) {
            ctx.push(Region::Status, row, None);
        }
    }
}

/// Render a whole count for the status line, collapsing thousands to one
/// decimal `k` and millions to one decimal `M`: values below 1000 stay exact,
/// `1000 → "1k"`, `1500 → "1.5k"`, `1500000 → "1.5M"`. One decimal so a count
/// near a multiple of 1000 (or 1e6) still reads its magnitude rather than
/// silently rounding to the wrong mark.
///
/// Integer arithmetic throughout — `count / 100` is an exact hundredth-of-a-k,
/// so no `f64` rounding for counts near 2^53, and the millon branch keeps
/// `200000 → "200k"` from escalating to `0.2M`.
fn compact(count: u32) -> String {
    if count >= 1_000_000 {
        let m = count / 1_000_000;
        let tenths = (count / 100_000) % 10;
        if tenths == 0 {
            format!("{m}M")
        } else {
            format!("{m}.{tenths}M")
        }
    } else if count >= 1000 {
        let k = count / 1000;
        let tenths = (count / 100) % 10;
        if tenths == 0 {
            format!("{k}k")
        } else {
            format!("{k}.{tenths}k")
        }
    } else {
        count.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::compact;

    #[test]
    fn compact_leaves_small_counts_exact() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(42), "42");
        assert_eq!(compact(999), "999");
    }

    #[test]
    fn compact_collapses_thousands_to_one_decimal_k() {
        assert_eq!(compact(1000), "1k");
        assert_eq!(compact(1500), "1.5k");
        assert_eq!(compact(1234), "1.2k");
        assert_eq!(compact(999_999), "999.9k");
    }

    #[test]
    fn compact_escalates_millions_to_one_decimal_m() {
        assert_eq!(compact(1_000_000), "1M");
        assert_eq!(compact(1_500_000), "1.5M");
        assert_eq!(compact(2_000_000), "2M");
        assert_eq!(compact(999_999_999), "999.9M");
        // A count that merely reaches a millionth of the way there stays a k.
        assert_eq!(compact(999_999), "999.9k");
    }
}
