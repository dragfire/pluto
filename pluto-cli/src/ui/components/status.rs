//! Status region: the token/context summary line below the input box.
//! Stateless view; no behavior.

use crate::ui::components::{RegionView, ViewContext};
use crate::ui::screen::statusline::StatusLine;
use pluto_tui::render::{Region, Span};
use pluto_tui::text::{styled, wrap_styled};
use unicode_width::UnicodeWidthStr;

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
        let mut segments = screen
            .statusline_state()
            .effective()
            .order()
            .filter(|status| {
                let compaction_pending =
                    *status == StatusLine::Context && screen.context_state().is_compacting();
                (screen.statusline_state().layout().shows_status()
                    || *status == StatusLine::Approval
                    || compaction_pending)
                    && (compaction_pending
                        || screen
                            .statusline_state()
                            .is_visible(*status, screen.auto_approve()))
            })
            .map(|status| (status, status.parts(screen, theme)))
            .filter(|(_, spans)| !spans.is_empty())
            .collect::<Vec<_>>();
        fit_model_segment(&mut segments, screen, theme, ctx.width as usize);
        let mut parts = segments
            .into_iter()
            .flat_map(|(_, spans)| spans)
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

/// Ink one model id: the qualifying path muted, the name that distinguishes it
/// in `foreground`.
///
/// Split on the last `/` rather than the first. A selectable id is
/// `provider/wire-model`, and the wire model routinely carries its own vendor
/// path (`inclusionai/ling-3.0-flash-sante:free`), so counting from the left
/// would emphasize a different component depending on the provider.
fn model_spans(model: &str, theme: &pluto_tui::theme::Theme) -> Vec<Span> {
    match model.rfind('/') {
        Some(cut) => vec![
            styled(&format!("{GAP}{}", &model[..=cut]), theme.muted),
            styled(&model[cut + 1..], theme.foreground),
        ],
        None => vec![styled(&format!("{GAP}{model}"), theme.foreground)],
    }
}

/// Shorten the model segment until the status line fits on one row.
///
/// The model id is the only elastic segment: every other one is already a
/// handful of columns whose value cannot be abbreviated without losing it.
/// Components are dropped from the *left*, most general first, because the
/// provider is a session-long fact the user chose and the trailing name is the
/// one thing that distinguishes this model from the next. A full id returns
/// the moment the terminal is wide enough again — nothing here is sticky.
fn fit_model_segment(
    segments: &mut [(StatusLine, Vec<Span>)],
    screen: &crate::ui::screen::Screen,
    theme: &pluto_tui::theme::Theme,
    width: usize,
) {
    let Some(index) = segments
        .iter()
        .position(|(status, _)| *status == StatusLine::Model)
    else {
        return;
    };
    let total = segments
        .iter()
        .flat_map(|(_, spans)| spans)
        .map(|span| UnicodeWidthStr::width(span.text()))
        .sum::<usize>();
    // Exactly one leading separator is stripped after this runs, so the line
    // is three columns narrower than the segments measure. Ignoring that would
    // elide a model that would have fit.
    let total = total.saturating_sub(UnicodeWidthStr::width(GAP));
    if total <= width {
        return;
    }
    let model_width = segments[index]
        .1
        .iter()
        .map(|span| UnicodeWidthStr::width(span.text()))
        .sum::<usize>();
    // What the rest of the line leaves, minus the separator this segment
    // carries. Saturating: on a terminal too narrow for the other segments
    // alone there is nothing to give, and the model shrinks to its minimum
    // rather than underflowing into an enormous budget.
    let budget = width
        .saturating_sub(total - model_width)
        .saturating_sub(UnicodeWidthStr::width(GAP));
    segments[index].1 = model_spans(elide_model(screen.selection().model(), budget), theme);
}

/// Drop leading `/`-separated components while the id overruns `budget`,
/// keeping at least the final one.
///
/// The final component is a floor, never truncated. Two things argued for
/// cutting into it and both were wrong: a budget can collapse to zero on a
/// narrow terminal, which erased the model and left a separator pointing at
/// nothing; and `ling-3.0-fl…:free` does not identify a model any better than
/// wrapping does. The status line has always wrapped when it must, and
/// wrapping costs a row while losing nothing.
fn elide_model(model: &str, budget: usize) -> &str {
    let mut remainder = model;
    while UnicodeWidthStr::width(remainder) > budget {
        match remainder.find('/') {
            Some(cut) => remainder = &remainder[cut + 1..],
            None => return remainder,
        }
    }
    remainder
}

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
            Self::Agent => match screen.selection().queued_agent() {
                None => vec![styled(
                    &format!("{GAP}[{}]", screen.selection().agent()),
                    theme.status,
                )],
                Some(next) => vec![styled(
                    &format!("{GAP}[{} \u{2192}{next}]", screen.selection().agent()),
                    theme.status,
                )],
            },
            Self::Layout => {
                vec![styled(
                    &format!("{GAP}{}", screen.statusline_state().layout().label()),
                    theme.muted,
                )]
            }
            Self::Context if screen.context_state().is_compacting() => {
                vec![styled(&format!("{GAP}Summarizing context…"), theme.status)]
            }
            Self::Context => {
                let context_limit = screen
                    .context_state()
                    .snapshot()
                    .map(|snapshot| snapshot.context_limit_tokens)
                    .unwrap_or(Some(screen.tokens().context_limit()))
                    .map_or_else(|| "?".to_string(), |limit| compact(u64::from(limit)));
                let mut spans = vec![
                    styled(GAP, theme.muted),
                    styled(&compact(screen.tokens().context_tokens()), theme.foreground),
                    styled(&format!("/{context_limit}"), theme.muted),
                ];
                if let Some(snapshot) = screen.context_state().snapshot() {
                    let over_cap = snapshot
                        .active_pressure_budget_bytes
                        .is_some_and(|cap| snapshot.active_pressure_bytes > cap);
                    let demand = snapshot.active_pressure_budget_bytes.map_or_else(
                        || compact_bytes(snapshot.active_pressure_bytes),
                        |cap| {
                            format!(
                                "{}/{}",
                                compact_bytes(snapshot.active_pressure_bytes),
                                compact_bytes(cap)
                            )
                        },
                    );
                    spans.push(styled(
                        &format!("{GAP}demand {demand}"),
                        if over_cap { theme.error } else { theme.muted },
                    ));
                    if screen.context_state().summarization_abandoned()
                        && screen
                            .context_state()
                            .mode()
                            .is_some_and(|mode| mode.summarizes())
                    {
                        spans.push(styled(&format!("{GAP}summary stopped"), theme.status));
                    }
                }
                spans
            }
            // ↑/↓ carry the direction word labels used to: `in`/`out` spent
            // three columns each on text the arrow says in one.
            Self::Input => vec![
                styled(&format!("{GAP}\u{2191}"), theme.muted),
                styled(&compact(screen.tokens().input_tokens()), theme.foreground),
            ],
            Self::Output => vec![
                styled(&format!("{GAP}\u{2193}"), theme.muted),
                styled(&compact(screen.tokens().output_tokens()), theme.foreground),
            ],
            // The model id names itself; a `model` label in front of it only
            // repeated what the value already says. What the id does need is
            // emphasis: `openrouter/inclusionai/ling-3.0-flash-sante:free` is
            // 47 columns of which only the last segment identifies the model,
            // so the qualifying path is inked as structure and the name as a
            // value — the same two-tone rule the counters follow.
            Self::Model if screen.selection().model().is_empty() => Vec::new(),
            Self::Model => model_spans(screen.selection().model(), theme),
            Self::Approval if !screen.auto_approve() => Vec::new(),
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
/// tokens are a running sum, and a single prompt turn can reach tens of
/// millions. None of the arithmetic below can overflow at this width.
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

fn compact_bytes(bytes: u64) -> String {
    format!("{}B", compact(bytes))
}

#[cfg(test)]
mod tests {
    use super::{GAP, compact, elide_model, model_spans};
    use pluto_tui::render::Span;
    use pluto_tui::theme::Theme;

    /// The id that prompted this: 48 columns, of which the last 25 identify
    /// the model. Every budget below is a component's exact fitting width or
    /// one column under it, so an off-by-one in the loop's comparison changes
    /// an answer rather than surviving on slack.
    const LONG: &str = "openrouter/inclusionai/ling-3.0-flash-sante:free";
    const VENDORED: &str = "inclusionai/ling-3.0-flash-sante:free";
    const LEAF: &str = "ling-3.0-flash-sante:free";

    #[test]
    fn a_model_id_keeps_every_component_that_fits() {
        assert_eq!(elide_model(LONG, 48), LONG);
        assert_eq!(elide_model(LONG, 100), LONG);
    }

    #[test]
    fn components_are_dropped_from_the_left_one_at_a_time() {
        assert_eq!(elide_model(LONG, 47), VENDORED);
        assert_eq!(elide_model(LONG, 37), VENDORED);
        assert_eq!(elide_model(LONG, 36), LEAF);
        assert_eq!(elide_model(LONG, 25), LEAF);
    }

    /// The floor. A budget under the leaf's own width leaves the leaf intact
    /// and lets the line wrap, because a truncated leaf identifies nothing and
    /// a zero budget once erased the segment entirely.
    #[test]
    fn the_final_component_is_never_cut() {
        assert_eq!(elide_model(LONG, 24), LEAF);
        assert_eq!(elide_model(LONG, 1), LEAF);
        assert_eq!(elide_model(LONG, 0), LEAF);
    }

    #[test]
    fn an_id_with_no_components_to_drop_is_returned_whole() {
        assert_eq!(elide_model("mock", 0), "mock");
        assert_eq!(elide_model("mock", 10), "mock");
    }

    /// The emphasis is invisible to every plain-text assertion in the suite,
    /// so it is checked here or nowhere. The name carries `foreground` and the
    /// path that qualifies it carries `muted` — split at the *last* separator,
    /// because the wire model brings its own vendor path and splitting from
    /// the left would emphasize `inclusionai` for one provider and the model
    /// name for another.
    #[test]
    fn a_model_id_inks_its_name_and_mutes_the_path_before_it() {
        let theme = Theme::dark();
        let spans = model_spans(LONG, &theme);
        let ink = |span: &Span| match span {
            Span::Styled { style, .. } => style.foreground,
            Span::Plain(_) | Span::RawAnsi(_) => None,
        };

        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text(), format!("{GAP}openrouter/inclusionai/"));
        assert_eq!(ink(&spans[0]), Some(theme.muted));
        assert_eq!(spans[1].text(), LEAF);
        assert_eq!(ink(&spans[1]), Some(theme.foreground));
    }

    /// An id with nothing to qualify it is all name.
    #[test]
    fn a_bare_id_is_all_foreground() {
        let theme = Theme::dark();
        let spans = model_spans("mock", &theme);
        assert_eq!(spans.len(), 1);
        assert!(spans[0].text().ends_with("mock"));
    }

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
