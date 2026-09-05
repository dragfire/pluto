//! Status region: the token/context summary line below the input box.
//! Stateless view; no behavior.

use crate::ui::components::{RegionView, ViewContext};
use crate::ui::screen::StatusLine;
use pluto_tui::render::{Region, Span};
use pluto_tui::text::{styled, wrap_styled};

/// Renders the status line in the "Signal" design:
/// `[agent] · layout · used/limit · ↑in · ↓out · model-id · auto`,
/// two-tone with a `status` accent: agent and the approval flag draw
/// `status`, the metric values draw `foreground`, and every structural
/// glyph (separators, arrows, the limit, the model id) stays `muted`.
/// Reserving the transcript accent slots (`tool_call`, `tool_result`,
/// `reasoning`, `assistant`) for transcript content is deliberate: a color
/// that also inks chrome stops meaning anything. The approval segment only
/// appears while automatic host approval is active.
#[derive(Debug)]
pub struct StatusView;

impl RegionView for StatusView {
    fn render(&self, ctx: &mut ViewContext) {
        let screen = ctx.env.screen;
        let theme = ctx.theme;
        // Every segment embeds the same leading separator ([GAP]) so the gap
        // between segments is a property of the segment, not of its position:
        // reordering the statusline or hiding its usual leading `agent` segment
        // keeps one uniform `·` gap and never leaves a stray gap at the
        // start of the line. The first rendered segment has that separator
        // stripped so the line never *opens* with whitespace. `wrap_styled`
        // keeps every remaining byte when it wraps, so the borders stay
        // preserved too.
        let mut parts = screen
            .statusline_order()
            .filter(|status| {
                (screen.layout().shows_status() || *status == StatusLine::Approval)
                    && screen.statusline_visible(*status)
            })
            .flat_map(|status| status.parts(screen, theme))
            .collect::<Vec<_>>();
        if let Some(first) = parts.first_mut() {
            *first = trim_leading_separator(first);
        }
        for row in wrap_styled(&parts, ctx.width) {
            ctx.push(Region::Status, row, None);
        }
    }
}

/// Uniform gap between adjacent status segments, embedded as the leading text
/// of every segment. A spaced middot reads as a separator rather than as part
/// of either neighbor's text, which a bare multi-space gap cannot promise.
const GAP: &str = " \u{b7} ";

/// Drop exactly one leading [`GAP`] from a span, leaving anything else alone.
///
/// Strips the prefix rather than trimming whitespace: a segment is free to
/// begin with meaningful space of its own, and `trim_start` would silently eat
/// that too the moment the segment happened to render first.
/// [`Span::RawAnsi`] never carries our embedded gap, so it is returned untouched.
fn trim_leading_separator(span: &Span) -> Span {
    match span {
        Span::Plain(text) => match text.strip_prefix(GAP) {
            Some(rest) => Span::Plain(rest.to_string()),
            None => span.clone(),
        },
        Span::Styled { text, style } => match text.strip_prefix(GAP) {
            Some(rest) => Span::styled(rest, *style),
            None => span.clone(),
        },
        Span::RawAnsi(_) => span.clone(),
    }
}

impl StatusLine {
    fn parts(
        self,
        screen: &crate::ui::screen::Screen,
        theme: &pluto_tui::theme::Theme,
    ) -> Vec<Span> {
        match self {
            // A queued switch renders inline (`[build →plan]`) rather than
            // waiting for the turn to end: the user pressed a key, and the
            // status line is where they look to see whether it registered.
            Self::Agent => match screen.queued_agent() {
                None => vec![styled(&format!("{GAP}[{}]", screen.agent()), theme.status)],
                Some(next) => vec![styled(
                    &format!("{GAP}[{} \u{2192}{next}]", screen.agent()),
                    theme.status,
                )],
            },
            Self::Layout => {
                vec![styled(
                    &format!("{GAP}{}", screen.layout().label()),
                    theme.muted,
                )]
            }
            Self::Context => vec![
                styled(GAP, theme.muted),
                styled(&compact(screen.context_tokens()), theme.foreground),
                styled(
                    &format!("/{}", compact(u64::from(screen.context_limit()))),
                    theme.muted,
                ),
            ],
            // ↑/↓ carry the direction word labels used to: `in`/`out` spent
            // three columns each on text the arrow says in one.
            Self::Input => vec![
                styled(&format!("{GAP}\u{2191}"), theme.muted),
                styled(&compact(screen.input_tokens()), theme.foreground),
            ],
            Self::Output => vec![
                styled(&format!("{GAP}\u{2193}"), theme.muted),
                styled(&compact(screen.output_tokens()), theme.foreground),
            ],
            // The model id names itself; a `model` label in front of it only
            // repeated what the value already says.
            Self::Model if screen.model().is_empty() => Vec::new(),
            Self::Model => vec![styled(&format!("{GAP}{}", screen.model()), theme.muted)],
            Self::Approval if !screen.auto_approve => Vec::new(),
            Self::Approval => vec![styled(&format!("{GAP}auto"), theme.status)],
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
/// `u64` for the same reason the counters are: a session's cumulative input
/// tokens are a running sum, and the incident this widening came from reported
/// 53.8M in a single prompt turn. The arithmetic below is unchanged — none of
/// it can overflow at this width.
fn compact(count: u64) -> String {
    if count >= 1_000_000 {
        let (whole, fraction, digits) = if count < 10_000_000 {
            let rounded = (count + 5_000) / 10_000;
            (rounded / 100, rounded % 100, 2)
        } else {
            let truncated = count / 100_000;
            (truncated / 10, truncated % 10, 1)
        };
        if fraction == 0 {
            format!("{whole}M")
        } else if digits == 1 || fraction % 10 == 0 {
            format!(
                "{whole}.{}M",
                if digits == 1 { fraction } else { fraction / 10 }
            )
        } else {
            format!("{whole}.{fraction:02}M")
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
        assert_eq!(compact(1_048_576), "1.05M");
        assert_eq!(compact(999_999_999), "999.9M");
        // A count that merely reaches a millionth of the way there stays a k.
        assert_eq!(compact(999_999), "999.9k");
    }
}
