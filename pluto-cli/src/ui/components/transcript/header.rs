//! Scrollback-backed session header rendering.

use pluto_tui::markdown::Row;
use pluto_tui::render::Span;
use pluto_tui::text::{styled, wrap_styled};
use pluto_tui::theme::Theme;

const LOGO_WIDTH: usize = 11;
const TWO_COLUMN_MIN_WIDTH: u16 = 56;

pub(crate) fn render_session_header(
    session_id: &str,
    model: &str,
    tip: &str,
    width: u16,
    theme: &Theme,
) -> Vec<Row> {
    // A blank value after the `model` label reads as a rendering fault. An
    // unconfigured session has no model, and saying so is the first half of
    // the onboarding notice cemented directly below this header.
    let model = if model.is_empty() { "not set" } else { model };
    if width >= TWO_COLUMN_MIN_WIDTH {
        render_wide(session_id, model, tip, width, theme)
    } else {
        render_narrow(session_id, model, tip, width, theme)
    }
}

pub(crate) fn render_session_update(message: &str, width: u16, theme: &Theme) -> Vec<Row> {
    wrap_styled(
        &[styled("• ", theme.muted), styled(message, theme.status)],
        width,
    )
}

fn render_wide(session_id: &str, model: &str, tip: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let width = usize::from(width);
    // `╭` + left column + `┬` + right column + `╮` is exactly `width`.
    let right_width = pluto_tui::geometry::capped_u16(width.saturating_sub(LOGO_WIDTH + 3).max(1));
    let metadata_width = right_width.saturating_sub(1).max(1);
    let face = if theme.is_light() {
        "○  >_  ○"
    } else {
        "◉  >_  ◉"
    };
    let top = format!(
        "╭{}┬{}╮",
        "─".repeat(LOGO_WIDTH),
        "─".repeat(usize::from(right_width))
    );
    let bottom = format!(
        "╰{}┴{}╯",
        "─".repeat(LOGO_WIDTH),
        "─".repeat(usize::from(right_width))
    );
    let metadata = [
        wrap_styled(
            &[
                styled("model    ", theme.muted),
                styled(model, theme.assistant),
            ],
            metadata_width,
        ),
        wrap_styled(
            &[
                styled("session  ", theme.muted),
                styled(session_id, theme.assistant),
            ],
            metadata_width,
        ),
    ]
    .concat();
    let mut rows = vec![vec![styled(&top, theme.muted)]];
    for (index, row) in metadata.into_iter().enumerate() {
        let logo = match index {
            0 => face,
            1 => "  PLUTO",
            _ => "",
        };
        let mut line = vec![
            styled("│", theme.muted),
            // Keep the face and wordmark off the border; the left column's
            // fixed width still preserves the right metadata column.
            styled(
                &format!(" {logo:<width$}", width = LOGO_WIDTH - 1),
                theme.status,
            ),
            styled("│ ", theme.muted),
        ];
        let row_width = row.iter().map(Span::display_width).sum::<u16>();
        line.extend(row);
        // The metadata content is deliberately untruncated, but its wrapped
        // rows still need to occupy the entire right cell before its border.
        // Without this fill the closing glyph visually hugs short values.
        line.push(styled(
            &" ".repeat(usize::from(metadata_width.saturating_sub(row_width))),
            theme.assistant,
        ));
        line.push(styled("│", theme.muted));
        rows.push(line);
    }
    rows.push(vec![styled(&bottom, theme.muted)]);
    rows.extend(tip_rows(tip, pluto_tui::geometry::capped_u16(width), theme));
    rows
}

fn render_narrow(session_id: &str, model: &str, tip: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let face = if theme.is_light() {
        "○ >_ ○"
    } else {
        "◉ >_ ◉"
    };
    let mut rows = vec![vec![styled(&format!("{face}  PLUTO"), theme.status)]];
    rows.extend(wrap_styled(
        &[
            styled("model    ", theme.muted),
            styled(model, theme.assistant),
        ],
        width,
    ));
    rows.extend(wrap_styled(
        &[
            styled("session  ", theme.muted),
            styled(session_id, theme.assistant),
        ],
        width,
    ));
    rows.push(vec![styled(
        &"─".repeat(usize::from(width.max(1))),
        theme.muted,
    )]);
    rows.extend(tip_rows(tip, width, theme));
    rows
}

fn tip_rows(tip: &str, width: u16, theme: &Theme) -> Vec<Row> {
    wrap_styled(
        &[styled("Tip: ", theme.muted), styled(tip, theme.assistant)],
        width,
    )
}

#[cfg(test)]
mod tests {
    use super::{render_session_header, render_session_update};
    use pluto_tui::render::Span;
    use pluto_tui::theme::Theme;

    fn text(rows: Vec<Vec<Span>>) -> String {
        rows.into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|span| span.text().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wide_and_narrow_headers_keep_model_and_session_in_order() {
        let id = "7c57b6cb-7783-4f2e-a6f6-99d04e4afbaa";
        let wide = text(render_session_header(
            id,
            "opencode/deepseek-v4-flash-free",
            "tip",
            80,
            &Theme::dark(),
        ));
        assert!(wide.contains("◉"));
        assert!(wide.find("model").unwrap() < wide.find("session").unwrap());
        assert!(wide.contains(id));
        let narrow = text(render_session_header(
            id,
            "opencode/deepseek-v4-flash-free",
            "tip",
            20,
            &Theme::light(),
        ));
        assert!(narrow.contains("○"));
        assert!(narrow.replace('\n', "").contains(id));
    }

    #[test]
    fn header_uses_the_documented_theme_roles() {
        let theme = Theme::dark();
        let rows = render_session_header("session", "model", "tip", 80, &theme);
        let styled = rows
            .into_iter()
            .flatten()
            .filter_map(|span| match span {
                Span::Styled { text, style } => Some((text, style.foreground)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            styled
                .iter()
                .any(|(text, color)| text.contains("PLUTO") && *color == Some(theme.status))
        );
        assert!(
            styled
                .iter()
                .any(|(text, color)| text.contains("model") && *color == Some(theme.muted))
        );
        assert!(
            styled
                .iter()
                .any(|(text, color)| text.contains("session") && *color == Some(theme.assistant))
        );
        assert!(
            styled
                .iter()
                .any(|(text, color)| text.contains("Tip:") && *color == Some(theme.muted))
        );
        assert!(
            styled
                .iter()
                .any(|(text, color)| text == "│" && *color == Some(theme.muted))
        );
    }

    #[test]
    fn wide_box_rows_close_at_the_same_column() {
        let rows = render_session_header("session", "model", "tip", 80, &Theme::dark());
        for row in rows.iter().take(4) {
            assert_eq!(row.iter().map(Span::display_width).sum::<u16>(), 80);
        }
        assert!(matches!(rows[1].last(), Some(Span::Styled { text, .. }) if text == "│"));
        assert!(matches!(rows[2].last(), Some(Span::Styled { text, .. }) if text == "│"));
    }

    #[test]
    fn session_update_is_only_the_transition_message() {
        let rows = render_session_update(
            "Model changed to deepseek/deepseek-v4-flash-0731",
            80,
            &Theme::dark(),
        );
        let text = text(rows.clone());
        assert_eq!(text, "• Model changed to deepseek/deepseek-v4-flash-0731");
        assert!(matches!(
            rows[0].get(1),
            Some(Span::Styled { style, .. }) if style.foreground == Some(Theme::dark().status)
        ));
    }
}
