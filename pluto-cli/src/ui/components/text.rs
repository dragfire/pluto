//! Shared text utilities for component views: wrapping, truncation, and
//! structured styling. Pure functions — no `Screen`, no terminal I/O.

use crossterm::style::Color;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::ui::render::{Attributes, Span, Style};

/// One theme-color `Styled` span.
pub(crate) fn styled(text: &str, color: Color) -> Span {
    Span::styled(
        text,
        Style {
            foreground: Some(color),
            ..Default::default()
        },
    )
}

/// One theme-color `Styled` span, bolded — the lit half of a two-tone run such
/// as a tool call's `directory/` + `basename`.
pub(crate) fn styled_bold(text: &str, color: Color) -> Span {
    Span::styled(
        text,
        Style {
            foreground: Some(color),
            attributes: Attributes {
                bold: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
}

/// Wrap a run of differently-inked spans to `width`, one row per wrapped line.
///
/// Layered on [`wrap_text`] rather than wrapping the spans directly: a tool
/// headline whose verb, directory and basename carry different ink has to break
/// in exactly the places the single-ink helper would, or the same text would
/// wrap differently depending on how many colors it happened to use. `wrap_text`
/// keeps every byte of its input — the space it breaks on stays on the row above
/// — so the inks can be re-applied by byte offset afterwards.
pub(crate) fn wrap_styled(spans: &[Span], width: u16) -> Vec<Vec<Span>> {
    let plain: String = spans.iter().map(Span::text).collect();
    let mut rows = Vec::new();
    let mut start = 0usize;
    for line in wrap_text(&plain, width) {
        let end = start + line.len();
        let mut row: Vec<Span> = Vec::new();
        let mut at = 0usize;
        for span in spans {
            let (span_start, span_end) = (at, at + span.text().len());
            at = span_end;
            let (from, to) = (span_start.max(start), span_end.min(end));
            if from >= to {
                continue;
            }
            let slice = &span.text()[from - span_start..to - span_start];
            row.push(match span {
                Span::Styled { style, .. } => Span::styled(slice, *style),
                _ => Span::plain(slice),
            });
        }
        // A blank wrapped line still owns a row; an empty span list would make
        // it vanish and shift everything below it up one.
        if row.is_empty() {
            row.push(Span::plain(""));
        }
        rows.push(row);
        start = end;
    }
    rows
}

/// Drop trailing rows whose display text is blank. Streamed text (reasoning,
/// tool output, markdown) frequently ends with a newline; wrapping that leaves
/// a stray empty trailing row on top of the one-block separator. Removing only
/// trailing blank rows preserves internal paragraph spacing.
///
/// Takes whole rows rather than single spans: a row may be several spans — a
/// diff body's muted gutter and its colored line — and blankness is a property
/// of the row's text, not of any one span in it.
pub(crate) fn trim_trailing_blank_rows(mut rows: Vec<Vec<Span>>) -> Vec<Vec<Span>> {
    while matches!(rows.last(), Some(row) if row_text(row).trim().is_empty()) {
        rows.pop();
    }
    rows
}

/// Wrap `text` to `width` display columns, then style each line with `color`.
pub(crate) fn themed_wrapped(text: &str, width: u16, color: Color) -> Vec<Span> {
    wrap_text(text, width)
        .into_iter()
        .map(|line| styled(&line, color))
        .collect()
}

/// Wrap `text` to `width` display columns, breaking on whitespace when a word
/// would overflow and hard-breaking mid-word otherwise. Each input source line
/// wraps independently.
pub(crate) fn wrap_text(text: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let mut lines = Vec::new();

    for source_line in text.split('\n') {
        if source_line.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut current = String::new();
        let mut current_width = 0usize;
        for character in source_line.chars() {
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if current_width + character_width > width {
                if let Some((index, _)) = current
                    .char_indices()
                    .rev()
                    .find(|(_, character)| character.is_whitespace())
                {
                    let split_at = index + current[index..].chars().next().unwrap().len_utf8();
                    let remainder = current.split_off(split_at);
                    lines.push(std::mem::replace(&mut current, remainder));
                    current_width = UnicodeWidthStr::width(current.as_str());
                } else if current_width > 0 {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                }
            }
            current.push(character);
            current_width += character_width;
        }
        lines.push(current);
    }

    lines
}

/// Truncate `text` to at most `max_width` display columns, appending `…` when
/// it would overflow. Never wraps. The result is at most `max_width` wide.
pub(crate) fn truncate_plain(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    let budget = max_width.saturating_sub(1); // room for the trailing `…`
    let mut prefix = String::new();
    let mut prefix_width = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if prefix_width + character_width > budget {
            break;
        }
        prefix.push(character);
        prefix_width += character_width;
    }
    format!("{prefix}…")
}

/// Split `text` at the `width`-th display column, on a character boundary.
/// Returns the prefix (width `<= width`) and the remainder.
pub(crate) fn split_at_width(text: &str, width: usize) -> (String, String) {
    let mut prefix = String::new();
    let mut prefix_width = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if prefix_width + character_width > width {
            break;
        }
        prefix.push(character);
        prefix_width += character_width;
        if prefix_width == width {
            break;
        }
    }
    let suffix = text[prefix.len()..].to_string();
    (prefix, suffix)
}

/// Strip ANSI SGR/CSI sequences from `text`, leaving plain display text.
pub use crate::ui::render::strip_ansi;

/// Plain text of one rendered row: span text concatenated, ANSI stripped. A row
/// is a run of styled spans, so assertions about *what* a row says go through
/// here rather than reaching into span zero.
pub(crate) fn row_text(row: &[Span]) -> String {
    row.iter().map(|span| strip_ansi(span.text())).collect()
}
