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

/// Narrowest content width that still fits the wordmark and useful metadata
/// beside it: inset, lettering, gap, and room for workspace context.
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

fn tip_label(meta: &SessionHeaderMeta) -> String {
    format!("✨ Tip: {}", meta.tip.text())
}

/// The metadata column, in order, as unwrapped spans.
fn metadata(meta: &SessionHeaderMeta, theme: &Theme) -> Vec<Vec<Span>> {
    let mut lines = Vec::new();
    if !meta.workspace.is_empty() {
        lines.push(vec![styled(&meta.workspace, theme.assistant)]);
    }
    lines.push(vec![styled(&tip_label(meta), theme.muted)]);
    lines
}

fn render_wide(meta: &SessionHeaderMeta, width: u16, theme: &Theme) -> Vec<Row> {
    let lettering = if meta.ascii { WORDMARK_ASCII } else { WORDMARK };
    let metadata_width =
        capped_u16(usize::from(width).saturating_sub(INSET + WORDMARK_WIDTH + GAP));
    // Wrapped rather than truncated, so a long path or tip stays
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

/// Below [`WIDE_MIN_WIDTH`] the lettering becomes a compact text mark,
/// followed by the workspace and tip.
fn render_narrow(meta: &SessionHeaderMeta, width: u16, theme: &Theme) -> Vec<Row> {
    let mut rows = wrap_styled(&[styled_bold(COMPACT_MARK, theme.status)], width);
    for line in metadata(meta, theme) {
        rows.extend(wrap_styled(&line, width));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_tui::theme::Theme;

    const COMMAND_HINT: &str = "✨ Tip: / for commands";

    fn meta() -> SessionHeaderMeta {
        SessionHeaderMeta {
            tip: Default::default(),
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
        let expected = ["    ~/code/pluto", "    ✨ Tip: / for commands", "", ""];
        for (index, value) in expected.iter().enumerate() {
            assert_eq!(
                text(vec![rows[index].clone()]),
                format!("  {}{value}", WORDMARK[index]),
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
        for value in ["~/code/pluto", COMMAND_HINT] {
            assert!(rendered.contains(value), "narrow header lost {value}");
        }
    }

    #[test]
    fn missing_workspace_keeps_the_tip() {
        let rendered = text(render_session_header(
            &SessionHeaderMeta::default(),
            116,
            &Theme::dark(),
        ));
        assert!(rendered.contains(COMMAND_HINT));
        assert!(!rendered.contains("not set"));
    }

    /// Long values wrap under the metadata column; the lettering keeps its
    /// four rows and its width.
    #[test]
    fn long_metadata_wraps_without_stretching_the_lettering() {
        let long = SessionHeaderMeta {
            tip: Default::default(),
            workspace: "~/code/deeply/nested/workspace/that/keeps/going/further/and/further/and/further/and/further/and/further/and/further".to_string(),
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
