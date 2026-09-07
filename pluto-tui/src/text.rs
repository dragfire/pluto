//! Shared text utilities for component views: wrapping, truncation, and
//! structured styling. Pure functions with no application-state or terminal I/O.

use crossterm::style::Color;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use unicode_segmentation::UnicodeSegmentation;

use crate::render::{Attributes, Span, Style};
use crate::sanitize;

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
    let mut rows = Vec::new();
    let mut source_line = Vec::new();
    for span in spans {
        let text = span.text();
        let mut start = 0;
        for (index, character) in text.char_indices() {
            if character == '\n' {
                if start < index {
                    source_line.push(span_slice(span, start, index));
                }
                append_wrapped_line(&source_line, width, &mut rows);
                source_line.clear();
                start = index + character.len_utf8();
            }
        }
        if start < text.len() {
            source_line.push(span_slice(span, start, text.len()));
        }
    }
    append_wrapped_line(&source_line, width, &mut rows);
    rows
}

/// Wrap one source line while preserving its original span boundaries.
/// Newlines are split before this function is called because a `RenderLine`
/// is one physical terminal row; leaving them inside a span would make the
/// terminal advance without the frame geometry accounting for the extra row.
fn append_wrapped_line(source: &[Span], width: u16, rows: &mut Vec<Vec<Span>>) {
    let plain: String = source.iter().map(Span::text).collect();
    let mut start = 0usize;
    for line in wrap_text_long_tokens(&plain, width) {
        let end = start + line.len();
        let mut row = spans_in_range(source, start, end);
        // A blank wrapped line still owns a row; an empty span list would make
        // it vanish and shift everything below it up one.
        if row.is_empty() {
            row.push(Span::plain(""));
        }
        rows.push(row);
        start = end;
    }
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
///
/// Sanitizes first. Wrapping is where text stops being a string and becomes a
/// row count and a column budget, and an escape sequence measured as its
/// printable parameters makes both wrong — before it goes on to move the
/// cursor out from under the frame.
fn wrap_text_inner(text: &str, width: u16, mode: WrapMode) -> Vec<String> {
    let text = sanitize::for_layout(text);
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
                for cluster in source_line.graphemes(true) {
                    state.push(cluster, BreakMode::PreferWhitespace);
                }
            }
            WrapMode::ConsumeLongTokens => {
                for (token, kind) in token_slices(source_line) {
                    let break_mode = match kind {
                        TokenKind::Whitespace => BreakMode::PreferWhitespace,
                        TokenKind::Word if UnicodeWidthStr::width(token) > width => BreakMode::Hard,
                        TokenKind::Word => BreakMode::PreferWhitespace,
                    };
                    for cluster in token.graphemes(true) {
                        state.push(cluster, break_mode);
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

    /// Append one grapheme cluster.
    ///
    /// A cluster, not a `char`: summing per-character widths disagrees with
    /// `UnicodeWidthStr::width` of the same text, because an emoji presentation
    /// sequence is two columns while its base and its variation selector
    /// measure 1 and 0 separately. The frame measures the finished string, so
    /// a wrapper that measured characters produced rows one column wider than
    /// the budget it was given — found by the repaint sweep once combining and
    /// emoji cases were generated.
    fn push(&mut self, cluster: &str, break_mode: BreakMode) {
        let character_width = UnicodeWidthStr::width(cluster);
        if self.current_width + character_width > self.width {
            let split_at_space = match break_mode {
                BreakMode::PreferWhitespace => self.split_at_last_space(),
                BreakMode::Hard => false,
            };
            if !split_at_space {
                self.flush_current();
            }
        }
        self.current.push_str(cluster);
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
    let text = sanitize::for_layout(text);
    let text = text.as_ref();
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    // A zero-column region gets nothing, not an ellipsis. `saturating_sub`
    // reserved the ellipsis's column out of a budget of zero and then appended
    // it anyway, so `truncate_plain("a", 0)` was one column wide — and a
    // caller doing saturating layout arithmetic wrote it past an exhausted
    // region.
    if max_width == 0 {
        return String::new();
    }
    let budget = max_width - 1; // room for the trailing `…`
    let mut prefix = String::new();
    let mut prefix_width = 0usize;
    // Clusters, not characters: the same reason `WrapState::push` measures
    // them, and it keeps a combining mark with the character it belongs to.
    for cluster in text.graphemes(true) {
        let cluster_width = UnicodeWidthStr::width(cluster);
        if prefix_width + cluster_width > budget {
            break;
        }
        prefix.push_str(cluster);
        prefix_width += cluster_width;
    }
    format!("{prefix}…")
}

/// Truncate `text` to at most `width` display columns by eliding its middle.
/// Never splits a character and reserves one column for the ellipsis.
pub fn truncate_middle(text: &str, width: usize) -> String {
    let text = sanitize::for_layout(text);
    let text = text.as_ref();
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
    // Clusters, and `UnicodeWidthStr`, so both halves of the budget mean the
    // same thing they do in `truncate_plain` and in the wrapper. `char_width`
    // counts a combining mark as a column, which would spend budget on
    // something that draws nothing.
    let mut left = String::new();
    let mut left_width = 0;
    for cluster in text.graphemes(true) {
        let character_width = UnicodeWidthStr::width(cluster);
        if left_width + character_width > left_budget {
            break;
        }
        left.push_str(cluster);
        left_width += character_width;
    }
    let mut right = String::new();
    let mut right_width = 0;
    for cluster in text.graphemes(true).rev() {
        let character_width = UnicodeWidthStr::width(cluster);
        if right_width + character_width > right_budget {
            break;
        }
        // Collected front-to-back and reversed at the end would split a
        // cluster; pushing each cluster onto the front keeps it whole.
        right.insert_str(0, cluster);
        right_width += character_width;
    }
    format!("{left}…{right}")
}

/// [`truncate_middle`] for a run of differently-inked spans: elide the middle
/// while every surviving fragment keeps the ink it arrived with.
///
/// The ellipsis inherits the ink of the fragment it follows so the row never
/// drops to the terminal's default foreground mid-line. [`Span::RawAnsi`] is
/// atomic — its escape bytes cannot be split at a display column, so it is kept
/// whole or dropped.
pub fn truncate_middle_spans(spans: &[Span], width: usize) -> Vec<Span> {
    if width == 0 {
        return Vec::new();
    }
    let total: usize = spans.iter().map(span_width).sum();
    if total <= width {
        return spans.to_vec();
    }
    if width <= 1 {
        return vec![Span::plain("…")];
    }
    let budget = width - 1;
    let left = take_span_prefix(spans, budget.div_ceil(2));
    let right = take_span_suffix(spans, budget / 2);
    let ellipsis = left
        .last()
        .or_else(|| right.first())
        .map(|span| respan(span, "…".to_owned()))
        .unwrap_or_else(|| Span::plain("…"));
    let mut truncated = left;
    truncated.push(ellipsis);
    truncated.extend(right);
    truncated
}

/// Display width of one span, reading through any ANSI escapes it carries.
fn span_width(span: &Span) -> usize {
    match span {
        Span::RawAnsi(text) => UnicodeWidthStr::width(strip_ansi(text).as_str()),
        Span::Plain(text) => UnicodeWidthStr::width(text.as_str()),
        Span::Styled { text, .. } => UnicodeWidthStr::width(text.as_str()),
    }
}

/// Re-ink `text` with `span`'s style. A raw fragment cannot survive being cut,
/// so what is left of it is carried as plain text rather than as broken
/// escapes — which is exactly why it goes through the `Span::plain`
/// constructor: a cut through a raw fragment lands anywhere, including the
/// middle of a sequence.
fn respan(span: &Span, text: String) -> Span {
    match span {
        Span::Plain(_) | Span::RawAnsi(_) => Span::plain(text),
        Span::Styled { style, .. } => Span::styled(text, *style),
    }
}

fn take_span_prefix(spans: &[Span], budget: usize) -> Vec<Span> {
    let mut taken = Vec::new();
    let mut used = 0;
    for span in spans {
        if used >= budget {
            break;
        }
        if let Span::RawAnsi(_) = span {
            let width = span_width(span);
            if used + width > budget {
                break;
            }
            used += width;
            taken.push(span.clone());
            continue;
        }
        let mut text = String::new();
        let mut fits = true;
        // Clusters, like every other budget in this module: `char_width`
        // counts a combining mark as a column and undercounts an emoji
        // presentation sequence, either of which puts the result over budget.
        for cluster in span.text().graphemes(true) {
            let character_width = UnicodeWidthStr::width(cluster);
            if used + character_width > budget {
                fits = false;
                break;
            }
            text.push_str(cluster);
            used += character_width;
        }
        if !text.is_empty() {
            taken.push(respan(span, text));
        }
        if !fits {
            break;
        }
    }
    taken
}

fn take_span_suffix(spans: &[Span], budget: usize) -> Vec<Span> {
    let mut taken = Vec::new();
    let mut used = 0;
    for span in spans.iter().rev() {
        if used >= budget {
            break;
        }
        if let Span::RawAnsi(_) = span {
            let width = span_width(span);
            if used + width > budget {
                break;
            }
            used += width;
            taken.push(span.clone());
            continue;
        }
        let mut suffix = String::new();
        let mut fits = true;
        for cluster in span.text().graphemes(true).rev() {
            let character_width = UnicodeWidthStr::width(cluster);
            if used + character_width > budget {
                fits = false;
                break;
            }
            // Onto the front, so a cluster is never reassembled backwards.
            suffix.insert_str(0, cluster);
            used += character_width;
        }
        if !suffix.is_empty() {
            taken.push(respan(span, suffix));
        }
        if !fits {
            break;
        }
    }
    taken.reverse();
    taken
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
    use super::{
        row_text, span_width, styled, truncate_middle, truncate_middle_spans, truncate_plain,
        wrap_styled,
    };
    use crate::render::Span;
    use crossterm::style::Color;
    use unicode_width::UnicodeWidthStr;

    /// R24. `truncate_plain` reserved the ellipsis's column with
    /// `saturating_sub` and then appended it regardless, so a zero-column
    /// region still received one column of output — and a caller doing
    /// saturating layout arithmetic wrote past a region it had exhausted.
    ///
    /// Asserted as one contract over all three helpers, at every narrow
    /// budget, over text the width helpers disagree about if measured per
    /// character.
    #[test]
    fn no_truncation_helper_exceeds_its_budget() {
        let samples = [
            "a",
            "abcdef",
            "界界界",
            "e\u{301}cole",
            "\u{2764}\u{fe0f} ok",
            "a\u{300}\u{301}b",
        ];

        for text in samples {
            for width in 0..8usize {
                let plain = truncate_plain(text, width);
                assert!(
                    UnicodeWidthStr::width(plain.as_str()) <= width,
                    "truncate_plain({text:?}, {width}) = {plain:?}"
                );

                let middle = truncate_middle(text, width);
                assert!(
                    UnicodeWidthStr::width(middle.as_str()) <= width,
                    "truncate_middle({text:?}, {width}) = {middle:?}"
                );

                let spans = truncate_middle_spans(&[Span::plain(text)], width);
                let rendered: String = spans.iter().map(Span::text).collect();
                assert!(
                    UnicodeWidthStr::width(rendered.as_str()) <= width,
                    "truncate_middle_spans({text:?}, {width}) = {rendered:?}"
                );
            }
        }
    }

    /// The specific case the finding names, kept as its own assertion so a
    /// failure says which one it was.
    #[test]
    fn a_zero_width_budget_produces_no_output() {
        assert_eq!(truncate_plain("a", 0), "");
        assert_eq!(truncate_middle("a", 0), "");
        assert!(truncate_middle_spans(&[Span::plain("a")], 0).is_empty());
    }

    #[test]
    fn span_truncation_keeps_each_surviving_fragment_inked() {
        let spans = vec![
            styled("✓ ", Color::Green),
            styled("Ran ", Color::Blue),
            styled("$ cargo test --workspace", Color::Yellow),
        ];
        let plain: String = spans.iter().map(Span::text).collect();
        let truncated = truncate_middle_spans(&spans, 14);
        assert_eq!(truncated.iter().map(span_width).sum::<usize>(), 14);
        // The marker keeps its own ink rather than being flattened into the row.
        assert_eq!(truncated[0], styled("✓ ", Color::Green));
        // Whatever survives on each side is a genuine prefix and suffix of the
        // input, so the row never invents text it did not receive.
        let text: String = truncated.iter().map(Span::text).collect();
        let (head, tail) = text.split_once('…').expect("elided row keeps its mark");
        assert!(plain.starts_with(head), "{head:?} is not a prefix");
        assert!(plain.ends_with(tail), "{tail:?} is not a suffix");
        assert!(!head.is_empty() && !tail.is_empty());
    }

    #[test]
    fn span_truncation_leaves_fitting_rows_untouched() {
        let spans = vec![styled("✓ ", Color::Green), styled("Ran", Color::Blue)];
        assert_eq!(truncate_middle_spans(&spans, 40), spans);
        assert!(truncate_middle_spans(&spans, 0).is_empty());
    }

    /// Raw fragments carry escape bytes, so a display-column cut would split an
    /// escape sequence. They are kept whole or dropped, never halved.
    #[test]
    fn span_truncation_never_splits_a_raw_ansi_fragment() {
        let spans = vec![
            Span::plain("aaaa"),
            Span::raw_ansi("\u{1b}[31mRED\u{1b}[0m"),
            Span::plain("bbbb"),
        ];
        for width in 1..12 {
            let truncated = truncate_middle_spans(&spans, width);
            for span in &truncated {
                if let Span::RawAnsi(text) = span {
                    assert_eq!(text, "\u{1b}[31mRED\u{1b}[0m");
                }
            }
            assert!(truncated.iter().map(span_width).sum::<usize>() <= width);
        }
    }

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

    #[test]
    fn styled_wrapping_emits_one_row_for_each_source_line() {
        let rows = wrap_styled(
            &[
                styled("prefix ", Color::Blue),
                styled("first\nsecond\n", Color::Yellow),
                styled("third", Color::Green),
            ],
            40,
        );

        assert_eq!(
            rows.iter().map(|row| row_text(row)).collect::<Vec<_>>(),
            vec!["prefix first", "second", "third"]
        );
        assert!(
            rows.iter()
                .all(|row| !row.iter().any(|span| span.text().contains('\n'))),
            "a rendered row must not contain a terminal newline: {rows:?}"
        );
    }
}
