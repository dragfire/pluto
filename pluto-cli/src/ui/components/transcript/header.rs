//! Scrollback-backed session header rendering.

use crate::ui::transcript::SessionHeaderMeta;
use pluto_tui::geometry::capped_u16;
use pluto_tui::markdown::Row;
use pluto_tui::render::Span;
use pluto_tui::text::{styled, styled_bold, wrap_styled};
use pluto_tui::theme::Theme;

/// The approved wordmark: four rows of exactly [`WORDMARK_WIDTH`] cells, with
/// `>_` on the O's upper interior row.
///
/// Held as literal rows rather than composed from per-letter parts. The shape
/// is the design, not an output of one, and a generator would invite variants.
const WORDMARK: [&str; 4] = [
    "╭────╮  ╷       ╷    ╷  ──┬───  ╭────╮",
    "│    │  │       │    │    │     │ >_ │",
    "├────╯  │       │    │    │     │    │",
    "╵       ╰─────  ╰────╯    ╵     ╰────╯",
];

/// The same lettering for terminals without box-drawing glyphs. Same cell
/// width, same `>_`.
const WORDMARK_ASCII: [&str; 4] = [
    " ____   |       |    |  ______   ____ ",
    "|    |  |       |    |    |     | >_ |",
    "|____|  |       |    |    |     |    |",
    "|       |_____  |____|    |     |____|",
];

const WORDMARK_WIDTH: usize = 38;
const INSET: usize = 2;
const GAP: usize = 4;
const COMPACT_MARK: &str = "PLUTO";
const COMMAND_HINT: &str = "/ for commands";

/// Narrowest content width that still fits the wordmark and useful metadata
/// beside it: inset, lettering, gap, and room for a short model name.
///
/// A content width, not a terminal width — the caller has already subtracted
/// the reserved final column. The 116-column reference and an 80-column
/// terminal both land above it; the preview's compact cut at 68 terminal
/// columns lands below.
const WIDE_MIN_WIDTH: u16 = (INSET + WORDMARK_WIDTH + GAP + 16) as u16;

pub(crate) fn render_session_header(
    meta: &SessionHeaderMeta,
    width: u16,
    theme: &Theme,
) -> Vec<Row> {
    if width >= WIDE_MIN_WIDTH {
        render_wide(meta, width, theme)
    } else {
        render_narrow(meta, width, theme)
    }
}

pub(crate) fn render_session_update(message: &str, width: u16, theme: &Theme) -> Vec<Row> {
    wrap_styled(
        &[styled("• ", theme.muted), styled(message, theme.status)],
        width,
    )
}

/// A blank value reads as a rendering fault; an unconfigured session has no
/// model, and saying so is the first half of the onboarding notice cemented
/// directly below this header.
fn model_label(meta: &SessionHeaderMeta) -> &str {
    if meta.model.is_empty() {
        "not set"
    } else {
        &meta.model
    }
}

/// The metadata column, in order, as unwrapped spans.
fn metadata(meta: &SessionHeaderMeta, theme: &Theme) -> Vec<Vec<Span>> {
    let mut lines = vec![vec![styled_bold(model_label(meta), theme.assistant)]];
    if let Some(provider) = &meta.provider {
        lines.push(vec![styled(provider, theme.muted)]);
    }
    if !meta.workspace.is_empty() {
        lines.push(vec![styled(&meta.workspace, theme.assistant)]);
    }
    lines.push(vec![styled(COMMAND_HINT, theme.muted)]);
    lines
}

fn render_wide(meta: &SessionHeaderMeta, width: u16, theme: &Theme) -> Vec<Row> {
    let lettering = if meta.ascii { WORDMARK_ASCII } else { WORDMARK };
    let metadata_width =
        capped_u16(usize::from(width).saturating_sub(INSET + WORDMARK_WIDTH + GAP));
    // Wrapped rather than truncated, so a long path or model name stays
    // readable. Extra rows extend past the lettering instead of stretching it.
    let metadata: Vec<Row> = metadata(meta, theme)
        .into_iter()
        .flat_map(|line| wrap_styled(&line, metadata_width))
        .collect();

    (0..lettering.len().max(metadata.len()))
        .map(|index| {
            let mut row = vec![styled(&" ".repeat(INSET), theme.muted)];
            match lettering.get(index) {
                Some(line) => row.push(styled(line, theme.status)),
                None => row.push(styled(&" ".repeat(WORDMARK_WIDTH), theme.muted)),
            }
            if let Some(line) = metadata.get(index) {
                row.push(styled(&" ".repeat(GAP), theme.muted));
                row.extend(line.iter().cloned());
            }
            row
        })
        .collect()
}

/// Below [`WIDE_MIN_WIDTH`] the lettering is dropped rather than broken, and
/// the same facts are stacked: the wordmark as text beside the model, then the
/// workspace and provider, then the hint.
fn render_narrow(meta: &SessionHeaderMeta, width: u16, theme: &Theme) -> Vec<Row> {
    let mut rows = wrap_styled(
        &[
            styled_bold(COMPACT_MARK, theme.status),
            styled("  ", theme.muted),
            styled_bold(model_label(meta), theme.assistant),
        ],
        width,
    );
    let mut context = meta.workspace.clone();
    if let Some(provider) = &meta.provider {
        if context.is_empty() {
            context = provider.clone();
        } else {
            context.push_str(" / ");
            context.push_str(provider);
        }
    }
    if !context.is_empty() {
        rows.extend(wrap_styled(&[styled(&context, theme.muted)], width));
    }
    rows.extend(wrap_styled(&[styled(COMMAND_HINT, theme.muted)], width));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_tui::theme::Theme;

    fn meta() -> SessionHeaderMeta {
        SessionHeaderMeta {
            model: "Ling 3.0 Flash".to_string(),
            provider: Some("OpenRouter".to_string()),
            workspace: "~/code/pluto".to_string(),
            ascii: false,
        }
    }

    fn text(rows: Vec<Row>) -> String {
        rows.into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|span| span.text().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn width_of(row: &Row) -> u16 {
        row.iter().map(Span::display_width).sum()
    }

    /// The lettering is the design; a cell lost anywhere in it is a defect no
    /// other assertion here would notice.
    #[test]
    fn both_wordmarks_are_four_rows_of_thirty_eight_cells() {
        for lettering in [WORDMARK, WORDMARK_ASCII] {
            assert_eq!(lettering.len(), 4);
            for line in lettering {
                assert_eq!(
                    line.chars().count(),
                    WORDMARK_WIDTH,
                    "{line:?} is not {WORDMARK_WIDTH} cells"
                );
            }
        }
    }

    #[test]
    fn the_prompt_sits_inside_the_o_on_both_wordmarks() {
        assert!(WORDMARK[1].ends_with("│ >_ │"));
        assert!(WORDMARK_ASCII[1].ends_with("| >_ |"));
        for lettering in [WORDMARK, WORDMARK_ASCII] {
            let rows_with_prompt = lettering.iter().filter(|line| line.contains(">_")).count();
            assert_eq!(rows_with_prompt, 1, "the prompt must appear exactly once");
        }
    }

    /// The locked reference: two-cell inset, the wordmark, a four-cell gap,
    /// then the metadata column.
    #[test]
    fn the_reference_width_matches_the_locked_composition() {
        let rows = render_session_header(&meta(), 116, &Theme::dark());
        assert_eq!(rows.len(), 4);
        let expected = ["Ling 3.0 Flash", "OpenRouter", "~/code/pluto", COMMAND_HINT];
        for (index, value) in expected.iter().enumerate() {
            assert_eq!(
                text(vec![rows[index].clone()]),
                format!("  {}    {value}", WORDMARK[index]),
                "row {index} does not match the locked composition"
            );
        }
    }

    #[test]
    fn no_row_exceeds_the_terminal_width_at_any_size() {
        for width in [0, 1, 4, 20, 32, 44, 56, 59, 60, 68, 80, 116, 200] {
            for ascii in [false, true] {
                for theme in [Theme::dark(), Theme::light()] {
                    let subject = SessionHeaderMeta { ascii, ..meta() };
                    let rows = render_session_header(&subject, width, &theme);
                    for row in &rows {
                        assert!(
                            width_of(row) <= width.max(WIDE_MIN_WIDTH),
                            "row wider than {width}: {:?}",
                            text(vec![row.clone()])
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_widths_drop_the_lettering_but_keep_the_facts() {
        let rendered = text(render_session_header(&meta(), 40, &Theme::dark()));
        assert!(rendered.contains(COMPACT_MARK));
        assert!(!rendered.contains('╭'));
        for value in ["Ling 3.0 Flash", "~/code/pluto", "OpenRouter", COMMAND_HINT] {
            assert!(rendered.contains(value), "narrow header lost {value}");
        }
    }

    /// A model the catalog does not describe still has an id, and a session
    /// with nothing configured says so rather than rendering a blank.
    #[test]
    fn missing_metadata_degrades_to_something_readable() {
        let bare = SessionHeaderMeta::default();
        let rendered = text(render_session_header(&bare, 116, &Theme::dark()));
        assert!(rendered.contains("not set"));
        assert!(rendered.contains(COMMAND_HINT));

        let uncatalogued = SessionHeaderMeta {
            model: "openrouter/some-model".to_string(),
            provider: None,
            workspace: "~/w".to_string(),
            ascii: false,
        };
        let rendered = text(render_session_header(&uncatalogued, 116, &Theme::dark()));
        assert!(rendered.contains("openrouter/some-model"));
    }

    /// Long values wrap under the metadata column; the lettering keeps its
    /// four rows and its width.
    #[test]
    fn long_metadata_wraps_without_stretching_the_lettering() {
        let long = SessionHeaderMeta {
            model: "A Very Long Model Name That Goes On".to_string(),
            provider: Some("Some Provider / a rather long tier".to_string()),
            workspace: "~/code/deeply/nested/workspace/that/keeps/going/further".to_string(),
            ascii: false,
        };
        let rows = render_session_header(&long, 80, &Theme::dark());
        assert!(rows.len() > 4, "long metadata should add rows");
        let rendered = text(rows);
        for line in WORDMARK {
            assert!(rendered.contains(line), "lettering was altered: {line:?}");
        }
    }

    #[test]
    fn the_header_uses_the_accent_for_lettering_and_muted_for_secondary_text() {
        let theme = Theme::dark();
        let spans = render_session_header(&meta(), 116, &theme)
            .into_iter()
            .flatten()
            .filter_map(|span| match span {
                Span::Styled { text, style } => Some((text, style.foreground)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(
            spans
                .iter()
                .any(|(text, color)| text.contains('╭') && *color == Some(theme.status)),
            "the wordmark is not painted in the header accent"
        );
        assert!(
            spans
                .iter()
                .any(|(text, color)| text == COMMAND_HINT && *color == Some(theme.muted))
        );
    }

    #[test]
    fn session_update_is_only_the_transition_message() {
        let rows = render_session_update("Model changed to ling-3.0", 80, &Theme::dark());
        assert_eq!(text(rows.clone()), "• Model changed to ling-3.0");
        assert!(matches!(
            rows[0].get(1),
            Some(Span::Styled { style, .. }) if style.foreground == Some(Theme::dark().status)
        ));
    }
}
