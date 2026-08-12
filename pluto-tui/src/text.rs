//! Shared text utilities for component views: wrapping, truncation, and
//! structured styling. Pure functions with no application-state or terminal I/O.

use crossterm::style::Color;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::geometry::char_width;
use crate::render::{Attributes, Span, Style};

/// One theme-color `Styled` span.
pub fn styled(text: &str, color: Color) -> Span {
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
pub fn styled_bold(text: &str, color: Color) -> Span {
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
/// Layered on [`wrap_text_long_tokens`] rather than wrapping the spans directly:
/// a tool headline whose verb, directory and basename carry different ink has
/// to break in exactly the same places regardless of how many colors it uses.
/// The helper keeps every byte of its input — the space it breaks on stays on
/// the row above — so the inks can be re-applied by byte offset afterwards.
pub fn wrap_styled(spans: &[Span], width: u16) -> Vec<Vec<Span>> {
    let plain: String = spans.iter().map(Span::text).collect();
    let mut rows = Vec::new();
    let mut start = 0usize;
    for line in wrap_text_long_tokens(&plain, width) {
        let end = start + line.len();
        let mut row = spans_in_range(spans, start, end);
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

/// Reapply the original span styles to one byte range of the flattened text.
/// The wrapper only splits at character boundaries, so each range is safe to
/// slice back into its source span.
fn spans_in_range(spans: &[Span], start: usize, end: usize) -> Vec<Span> {
    let mut offset = 0usize;
    let mut row = Vec::new();
    for span in spans {
        let span_start = offset;
        let span_end = span_start + span.text().len();
        offset = span_end;

        let from = start.max(span_start);
        let to = end.min(span_end);
        if from < to {
            row.push(span_slice(span, from - span_start, to - span_start));
        }
    }
    row
}

fn span_slice(span: &Span, start: usize, end: usize) -> Span {
    let text = &span.text()[start..end];
    match span {
        Span::Styled { style, .. } => Span::styled(text, *style),
        Span::Plain(_) | Span::RawAnsi(_) => Span::plain(text),
    }
}

/// Drop trailing rows whose display text is blank. Streamed text (reasoning,
/// tool output, markdown) frequently ends with a newline; wrapping that leaves
/// a stray empty trailing row on top of the one-block separator. Removing only
/// trailing blank rows preserves internal paragraph spacing.
///
/// Takes whole rows rather than single spans: a row may be several spans — a
/// diff body's muted gutter and its colored line — and blankness is a property
/// of the row's text, not of any one span in it.
pub fn trim_trailing_blank_rows(mut rows: Vec<Vec<Span>>) -> Vec<Vec<Span>> {
    while matches!(rows.last(), Some(row) if row_text(row).trim().is_empty()) {
        rows.pop();
    }
    rows
}

/// Wrap `text` to `width` display columns, then style each line with `color`.
pub fn themed_wrapped(text: &str, width: u16, color: Color) -> Vec<Span> {
    wrap_text(text, width)
        .into_iter()
        .map(|line| styled(&line, color))
        .collect()
}

/// Wrap `text` to `width` display columns, breaking on whitespace when a word
/// would overflow and hard-breaking mid-word otherwise. Each input source line
/// wraps independently.
pub fn wrap_text(text: &str, width: u16) -> Vec<String> {
    wrap_text_inner(text, width, WrapMode::BreakWords)
}

/// Like [`wrap_text`], but a token longer than the frame consumes the room
/// left on the current row before it is hard-wrapped. This is used for styled
/// tool headlines, where moving a long path to a fresh row leaves a conspicuous
/// gap between the verb and its argument.
fn wrap_text_long_tokens(text: &str, width: u16) -> Vec<String> {
    wrap_text_inner(text, width, WrapMode::ConsumeLongTokens)
}

#[derive(Clone, Copy)]
enum WrapMode {
    BreakWords,
    ConsumeLongTokens,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Whitespace,
    Word,
}

#[derive(Clone, Copy)]
enum BreakMode {
    PreferWhitespace,
    Hard,
}

/// Shared implementation for plain and styled wrapping. The mode changes only
/// how an overlong non-whitespace token starts; ordinary words and whitespace
/// always use the same whitespace-aware behavior.
fn wrap_text_inner(text: &str, width: u16, mode: WrapMode) -> Vec<String> {
    let width = width.max(1) as usize;
    let mut lines = Vec::new();

    for source_line in text.split('\n') {
        if source_line.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut state = WrapState::new(width);
        match mode {
            WrapMode::BreakWords => {
                for character in source_line.chars() {
                    state.push(character, BreakMode::PreferWhitespace);
                }
            }
            WrapMode::ConsumeLongTokens => {
                for (token, kind) in token_slices(source_line) {
                    let break_mode = match kind {
                        TokenKind::Whitespace => BreakMode::PreferWhitespace,
                        TokenKind::Word if UnicodeWidthStr::width(token) > width => BreakMode::Hard,
                        TokenKind::Word => BreakMode::PreferWhitespace,
                    };
                    for character in token.chars() {
                        state.push(character, break_mode);
                    }
                }
            }
        }
        lines.extend(state.finish());
    }

    lines
}

/// Split a non-empty source line into contiguous whitespace/word slices
/// without allocating a new `String` for every token.
fn token_slices(source_line: &str) -> Vec<(&str, TokenKind)> {
    let mut characters = source_line.char_indices();
    let Some((_, first)) = characters.next() else {
        return Vec::new();
    };

    let mut slices = Vec::new();
    let mut start = 0usize;
    let mut kind = if first.is_whitespace() {
        TokenKind::Whitespace
    } else {
        TokenKind::Word
    };
    for (index, character) in characters {
        let character_kind = if character.is_whitespace() {
            TokenKind::Whitespace
        } else {
            TokenKind::Word
        };
        if character_kind != kind {
            slices.push((&source_line[start..index], kind));
            start = index;
            kind = character_kind;
        }
    }
    slices.push((&source_line[start..], kind));
    slices
}

struct WrapState {
    width: usize,
    current: String,
    current_width: usize,
    lines: Vec<String>,
}

impl WrapState {
    fn new(width: usize) -> Self {
        Self {
            width,
            current: String::new(),
            current_width: 0,
            lines: Vec::new(),
        }
    }

    fn push(&mut self, character: char, break_mode: BreakMode) {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if self.current_width + character_width > self.width {
            let split_at_space = match break_mode {
                BreakMode::PreferWhitespace => self.split_at_last_space(),
                BreakMode::Hard => false,
            };
            if !split_at_space {
                self.flush_current();
            }
        }
        self.current.push(character);
        self.current_width += character_width;
    }

    fn split_at_last_space(&mut self) -> bool {
        let Some((index, _)) = self
            .current
            .char_indices()
            .rev()
            .find(|(_, character)| character.is_whitespace())
        else {
            return false;
        };
        let Some(split_character) = self.current[index..].chars().next() else {
            return false;
        };
        let split_at = index + split_character.len_utf8();
        let remainder = self.current.split_off(split_at);
        self.lines
            .push(std::mem::replace(&mut self.current, remainder));
        self.current_width = UnicodeWidthStr::width(self.current.as_str());
        true
    }

    fn flush_current(&mut self) {
        if self.current_width > 0 {
            self.lines.push(std::mem::take(&mut self.current));
            self.current_width = 0;
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.lines.push(self.current);
        self.lines
    }
}

/// Truncate `text` to at most `max_width` display columns, appending `…` when
/// it would overflow. Never wraps. The result is at most `max_width` wide.
pub fn truncate_plain(text: &str, max_width: usize) -> String {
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

/// Truncate `text` to at most `width` display columns by eliding its middle.
/// Never splits a character and reserves one column for the ellipsis.
pub fn truncate_middle(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= width {
        return text.to_owned();
    }
    if width <= 1 {
        return "…".to_owned();
    }
    let budget = width - 1;
    let left_budget = budget.div_ceil(2);
    let right_budget = budget / 2;
    let mut left = String::new();
    let mut left_width = 0;
    for character in text.chars() {
        let character_width = char_width(character) as usize;
        if left_width + character_width > left_budget {
            break;
        }
        left.push(character);
        left_width += character_width;
    }
    let mut right = String::new();
    let mut right_width = 0;
    for character in text.chars().rev() {
        let character_width = char_width(character) as usize;
        if right_width + character_width > right_budget {
            break;
        }
        right.push(character);
        right_width += character_width;
    }
    format!("{left}…{}", right.chars().rev().collect::<String>())
}

/// Split `text` at the `width`-th display column, on a character boundary.
/// Returns the prefix (width `<= width`) and the remainder.
pub fn split_at_width(text: &str, width: usize) -> (String, String) {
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
pub use crate::render::strip_ansi;

/// Plain text of one rendered row: span text concatenated, ANSI stripped. A row
/// is a run of styled spans, so assertions about *what* a row says go through
/// here rather than reaching into span zero.
pub fn row_text(row: &[Span]) -> String {
    row.iter().map(|span| strip_ansi(span.text())).collect()
}

#[cfg(test)]
mod tests {
    use super::truncate_middle;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn middle_truncation_keeps_both_ends_inside_the_budget() {
        assert_eq!(truncate_middle("abcdefghij", 7), "abc…hij");
        assert_eq!(truncate_middle("abcdef", 1), "…");
        assert_eq!(truncate_middle("abcdef", 0), "");
    }

    #[test]
    fn middle_truncation_accounts_for_combining_marks_and_wide_text() {
        for text in ["e\u{301}bcdef", "界界abcdef"] {
            let truncated = truncate_middle(text, 5);
            assert!(UnicodeWidthStr::width(truncated.as_str()) <= 5);
            assert!(truncated.contains('…'));
        }
    }
}
