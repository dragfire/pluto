//! Markdown → styled rows.
//!
//! A pull parser (`pulldown-cmark`) is walked into `Vec<Span>` rows whose
//! styling is *semantic*: every run carries a `Style` the encoder turns into
//! SGR bytes. That is the whole point of this module. The previous renderer
//! handed back an opaque pre-styled ANSI blob that had to travel as
//! `Span::RawAnsi` — untestable without an ANSI stripper, unable to honor the
//! theme, and impossible to re-wrap. Here, width and style are decided in the
//! same pass that produces the rows, so geometry is computed from visible text
//! and can never be corrupted by escape bytes.
//!
//! Layout rules, all of them width-bound:
//!
//! - Inline runs are wrapped at word boundaries across style changes, so a bold
//!   phrase spanning a line break stays bold on both rows.
//! - Block prefixes (list bullets, quote gutters, nested indentation) are part
//!   of the row, and the wrap width is reduced by them — never added after the
//!   fact, which is how a "wrapped" line ends up one column too wide.
//! - Code is hard-wrapped, never word-wrapped: its line structure is content.

use pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use unicode_width::UnicodeWidthChar;

use crate::theme::Theme;
use crate::ui::render::{Attributes, Span, Style};

/// One rendered terminal row: styled runs, left to right.
pub(crate) type Row = Vec<Span>;

/// Render `markdown` into styled rows at most `width` columns wide.
pub(crate) fn render(markdown: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    let mut renderer = Renderer::new(width.max(1), theme);
    renderer.run(Parser::new_ext(markdown, options));
    renderer.finish()
}

/// A word or a run of spaces carrying the style it inherited. Wrapping happens
/// over these, not over `Span`s, so a break can fall inside what was one styled
/// run and the two halves keep their style.
#[derive(Debug, Clone)]
struct Token {
    text: String,
    style: Style,
    space: bool,
    /// A forced break (`HardBreak`, or the newline of a soft-wrapped block).
    newline: bool,
}

/// What a list level needs to number its items.
struct ListLevel {
    /// Next ordinal for an ordered list; `None` for a bullet list.
    ordinal: Option<u64>,
}

struct Renderer<'a> {
    theme: &'a Theme,
    width: u16,
    rows: Vec<Row>,
    /// Inline content of the block being built.
    tokens: Vec<Token>,
    /// Style stack: emphasis, strong and friends nest.
    styles: Vec<Style>,
    /// Prefix repeated on every row of the current block (quote gutters, list
    /// continuation indent), outermost first.
    prefixes: Vec<Row>,
    /// One-shot prefix for the next row emitted — a list bullet or ordinal.
    marker: Option<Row>,
    lists: Vec<ListLevel>,
    /// Suppresses the blank separator row before the next block, so a list item
    /// does not open with an empty row under its own bullet.
    tight: bool,
    /// Verbatim buffer for the fenced block being read, if any.
    code: Option<String>,
    /// Cells of the table being built, and whether the current row is its head.
    table: Option<Table>,
}

#[derive(Default)]
struct Table {
    head: Vec<Row>,
    body: Vec<Vec<Row>>,
    row: Vec<Row>,
    in_head: bool,
}

impl<'a> Renderer<'a> {
    fn new(width: u16, theme: &'a Theme) -> Self {
        Self {
            theme,
            width,
            rows: Vec::new(),
            tokens: Vec::new(),
            styles: Vec::new(),
            prefixes: Vec::new(),
            marker: None,
            lists: Vec::new(),
            tight: false,
            code: None,
            table: None,
        }
    }

    fn finish(mut self) -> Vec<Row> {
        while matches!(self.rows.last(), Some(row) if row_is_blank(row)) {
            self.rows.pop();
        }
        self.rows
    }

    // -- styling ---------------------------------------------------------

    fn body_style(&self) -> Style {
        self.styles.last().copied().unwrap_or(Style {
            foreground: Some(self.theme.assistant),
            ..Default::default()
        })
    }

    fn push_style(&mut self, mutate: impl FnOnce(&mut Style)) {
        let mut style = self.body_style();
        mutate(&mut style);
        self.styles.push(style);
    }

    // -- inline collection -----------------------------------------------

    fn push_text(&mut self, text: &str, style: Style) {
        for word in split_words(text) {
            self.tokens.push(Token {
                space: word.chars().all(char::is_whitespace),
                text: word,
                style,
                newline: false,
            });
        }
    }

    /// Both break kinds end the row. CommonMark folds a soft break into a
    /// space, but a terminal transcript is not a browser: a model that wrote
    /// two lines meant two lines, and re-flowing them merges shell output,
    /// addresses and verse into a paragraph the model never wrote.
    fn push_break(&mut self, _hard: bool) {
        let style = self.body_style();
        self.tokens.push(Token {
            text: String::new(),
            style,
            space: true,
            newline: true,
        });
    }

    // -- block emission ---------------------------------------------------

    /// Width left for content after the current prefixes.
    fn content_width(&self) -> u16 {
        let used: u16 = self
            .prefixes
            .iter()
            .map(|prefix| prefix.iter().map(Span::display_width).sum::<u16>())
            .sum();
        self.width.saturating_sub(used).max(1)
    }

    /// Emit one already-wrapped content row under the current prefixes,
    /// consuming the one-shot marker if present. The marker replaces the *last*
    /// prefix's leading columns, which is why a bullet lines up with the indent
    /// its own children get.
    fn emit(&mut self, content: Row) {
        let mut row: Row = Vec::new();
        let mut prefixes = self.prefixes.clone();
        if let Some(marker) = self.marker.take()
            && let Some(last) = prefixes.last_mut()
        {
            *last = marker;
        }
        for prefix in prefixes {
            row.extend(prefix);
        }
        row.extend(content);
        while matches!(row.last(), Some(span) if span.text().trim_end().is_empty()) {
            row.pop();
        }
        // Last line of defense on geometry. Content is already wrapped to the
        // width its prefixes leave, but at extreme widths the prefixes alone
        // can outgrow the frame, and a row wider than the terminal corrupts
        // every row below it.
        self.rows.push(clamp(row, self.width));
    }

    /// Close the inline run: wrap it and emit its rows.
    fn flush_block(&mut self) {
        if self.tokens.is_empty() {
            return;
        }
        let tokens = std::mem::take(&mut self.tokens);
        for line in wrap(tokens, self.content_width()) {
            self.emit(line);
        }
    }

    /// One blank row between blocks, never two, never leading.
    fn separate(&mut self) {
        if self.tight {
            self.tight = false;
            return;
        }
        if self.rows.is_empty() || self.rows.last().is_some_and(row_is_blank) {
            return;
        }
        self.rows.push(Vec::new());
    }

    // -- the walk ---------------------------------------------------------

    fn run(&mut self, parser: Parser<'_>) {
        for event in parser {
            match event {
                Event::Start(tag) => self.start(tag),
                Event::End(tag) => self.end(tag),
                // Inside a fence the newlines ARE the content, so the text is
                // buffered verbatim instead of being tokenized into words.
                Event::Text(text) if self.code.is_some() => {
                    if let Some(code) = &mut self.code {
                        code.push_str(&text);
                    }
                }
                Event::Text(text) => {
                    let style = self.body_style();
                    self.push_text(&text, style);
                }
                Event::Code(code) => {
                    let style = Style {
                        foreground: Some(self.theme.tool_call),
                        ..self.body_style()
                    };
                    self.push_text(&code, style);
                }
                // Raw HTML has no terminal rendering; show it as written rather
                // than dropping content the model chose to emit.
                Event::Html(html) | Event::InlineHtml(html) => {
                    let style = Style {
                        foreground: Some(self.theme.muted),
                        ..Default::default()
                    };
                    self.push_text(html.trim_end_matches('\n'), style);
                }
                Event::SoftBreak => self.push_break(false),
                Event::HardBreak => self.push_break(true),
                Event::Rule => {
                    self.separate();
                    let width = self.content_width() as usize;
                    self.emit(vec![Span::styled(
                        "─".repeat(width),
                        Style {
                            foreground: Some(self.theme.muted),
                            ..Default::default()
                        },
                    )]);
                }
                Event::TaskListMarker(done) => {
                    let style = Style {
                        foreground: Some(self.theme.muted),
                        ..Default::default()
                    };
                    self.push_text(if done { "[x] " } else { "[ ] " }, style);
                }
                Event::FootnoteReference(label) => {
                    let style = self.body_style();
                    self.push_text(&format!("[{label}]"), style);
                }
                Event::InlineMath(text) | Event::DisplayMath(text) => {
                    let style = self.body_style();
                    self.push_text(&text, style);
                }
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        // A tight list item holds its text directly, with no paragraph around
        // it, so an inline run can still be open when a nested block starts.
        // Closing it here is what keeps a nested list off its parent's row.
        if matches!(
            tag,
            Tag::List(_)
                | Tag::CodeBlock(_)
                | Tag::BlockQuote(_)
                | Tag::Table(_)
                | Tag::Heading { .. }
                | Tag::Paragraph
        ) {
            self.flush_block();
        }
        match tag {
            Tag::Paragraph => self.separate(),
            Tag::Heading { level, .. } => {
                self.separate();
                self.push_style(|style| {
                    style.attributes.bold = true;
                });
                // Only the deeper levels carry a visible rank: `#` marks would
                // otherwise be noise on the one heading level models emit most.
                if level > HeadingLevel::H2 {
                    let hashes = "#".repeat(level as usize);
                    let muted = Style {
                        foreground: Some(self.theme.muted),
                        ..Default::default()
                    };
                    self.push_text(&format!("{hashes} "), muted);
                }
            }
            Tag::BlockQuote(kind) => {
                self.separate();
                let gutter = Style {
                    foreground: Some(self.theme.muted),
                    ..Default::default()
                };
                self.prefixes.push(vec![Span::styled("│ ", gutter)]);
                if let Some(kind) = kind {
                    let label = match kind {
                        BlockQuoteKind::Note => "NOTE",
                        BlockQuoteKind::Tip => "TIP",
                        BlockQuoteKind::Important => "IMPORTANT",
                        BlockQuoteKind::Warning => "WARNING",
                        BlockQuoteKind::Caution => "CAUTION",
                    };
                    self.emit(vec![Span::styled(
                        label,
                        Style {
                            attributes: Attributes {
                                bold: true,
                                ..Default::default()
                            },
                            ..gutter
                        },
                    )]);
                }
            }
            Tag::CodeBlock(kind) => {
                self.separate();
                if let CodeBlockKind::Fenced(language) = &kind
                    && !language.is_empty()
                {
                    self.emit(vec![Span::styled(
                        language.to_string(),
                        Style {
                            foreground: Some(self.theme.muted),
                            ..Default::default()
                        },
                    )]);
                }
                self.prefixes.push(vec![Span::plain("  ")]);
                self.styles.push(Style {
                    foreground: Some(self.theme.tool_call),
                    ..Default::default()
                });
                self.code = Some(String::new());
            }
            Tag::List(first) => {
                if self.lists.is_empty() {
                    self.separate();
                }
                self.lists.push(ListLevel { ordinal: first });
                self.tight = true;
            }
            Tag::Item => {
                let muted = Style {
                    foreground: Some(self.theme.muted),
                    ..Default::default()
                };
                let marker = match self.lists.last_mut() {
                    Some(level) => match &mut level.ordinal {
                        Some(next) => {
                            let text = format!("{next}. ");
                            *next += 1;
                            text
                        }
                        None => "• ".to_string(),
                    },
                    None => "• ".to_string(),
                };
                let indent = " ".repeat(marker.chars().count());
                self.prefixes.push(vec![Span::plain(indent)]);
                self.marker = Some(vec![Span::styled(marker, muted)]);
                self.tight = true;
            }
            Tag::Emphasis => self.push_style(|style| style.attributes.italic = true),
            Tag::Strong => self.push_style(|style| style.attributes.bold = true),
            Tag::Strikethrough => self.push_style(|style| style.attributes.strikethrough = true),
            Tag::Link { .. } | Tag::Image { .. } => self.push_style(|style| {
                style.attributes.underline = true;
            }),
            Tag::Table(_) => {
                self.separate();
                self.table = Some(Table::default());
            }
            Tag::TableHead => {
                if let Some(table) = &mut self.table {
                    table.in_head = true;
                }
            }
            Tag::TableRow | Tag::TableCell => {}
            Tag::FootnoteDefinition(_) | Tag::HtmlBlock | Tag::MetadataBlock(_) => {}
            Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => {
                self.flush_block();
                if matches!(tag, TagEnd::Heading(_)) {
                    self.styles.pop();
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_block();
                self.prefixes.pop();
            }
            TagEnd::CodeBlock => {
                self.flush_code();
                self.styles.pop();
                self.prefixes.pop();
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.tight = false;
            }
            TagEnd::Item => {
                self.flush_block();
                // An item whose content was empty still owes its bullet a row.
                if let Some(marker) = self.marker.take() {
                    self.marker = Some(marker);
                    self.emit(Vec::new());
                }
                self.prefixes.pop();
                self.tight = true;
            }
            TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Link
            | TagEnd::Image => {
                self.styles.pop();
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.in_head = false;
                    table.head = std::mem::take(&mut table.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.body.push(row);
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.tokens);
                let cell: Row = merge(cell.into_iter().filter(|token| !token.newline).collect());
                if let Some(table) = &mut self.table {
                    table.row.push(cell);
                }
            }
            TagEnd::Table => self.flush_table(),
            TagEnd::FootnoteDefinition | TagEnd::HtmlBlock | TagEnd::MetadataBlock(_) => {}
            TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript => {}
        }
    }

    /// Code keeps its own line structure: each source line is emitted as-is and
    /// hard-wrapped when too wide, because a word-wrapped shell command or a
    /// re-flowed string literal is wrong in a way prose never is.
    fn flush_code(&mut self) {
        let Some(text) = self.code.take() else {
            return;
        };
        let style = self.body_style();
        let width = self.content_width() as usize;
        for line in text.trim_end_matches('\n').split('\n') {
            for chunk in hard_wrap(line, width) {
                self.emit(vec![Span::styled(chunk, style)]);
            }
        }
    }

    /// Render the buffered table as aligned columns. Columns share the content
    /// width proportionally to their natural size, so a table always fits and a
    /// narrow terminal degrades by wrapping cells rather than overflowing.
    fn flush_table(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        let columns = table
            .head
            .len()
            .max(table.body.iter().map(Vec::len).max().unwrap_or(0));
        if columns == 0 {
            return;
        }
        let mut natural = vec![0u16; columns];
        for row in std::iter::once(&table.head).chain(table.body.iter()) {
            for (index, cell) in row.iter().enumerate() {
                let width: u16 = cell.iter().map(Span::display_width).sum();
                natural[index] = natural[index].max(width);
            }
        }
        // Separators cost 3 columns between each pair (" │ ").
        let separators = 3 * (columns as u16 - 1);
        let available = self
            .content_width()
            .saturating_sub(separators)
            .max(columns as u16);
        let widths = fit_columns(&natural, available);

        let muted = Style {
            foreground: Some(self.theme.muted),
            ..Default::default()
        };
        let head = table.head.clone();
        let mut rendered = vec![head];
        rendered.extend(table.body.iter().cloned());
        for (index, row) in rendered.into_iter().enumerate() {
            if row.is_empty() {
                continue;
            }
            self.emit_table_row(&row, &widths, muted, index == 0);
            if index == 0 {
                let rule: Row = widths
                    .iter()
                    .enumerate()
                    .flat_map(|(column, width)| {
                        let mut spans = vec![Span::styled("─".repeat(*width as usize), muted)];
                        if column + 1 < widths.len() {
                            spans.push(Span::styled("─┼─", muted));
                        }
                        spans
                    })
                    .collect();
                self.emit(rule);
            }
        }
    }

    fn emit_table_row(&mut self, row: &[Row], widths: &[u16], separator: Style, head: bool) {
        // Every cell wraps within its column, so the row is as tall as its
        // tallest cell and no cell can push the row past the frame width.
        let cells: Vec<Vec<Row>> = widths
            .iter()
            .enumerate()
            .map(|(index, width)| {
                let cell = row.get(index).cloned().unwrap_or_default();
                let cell = if head {
                    cell.into_iter()
                        .map(|span| match span {
                            Span::Styled { text, mut style } => {
                                style.attributes.bold = true;
                                Span::styled(text, style)
                            }
                            other => other,
                        })
                        .collect()
                } else {
                    cell
                };
                let lines = wrap(tokenize_spans(&cell), *width);
                if lines.is_empty() {
                    vec![Vec::new()]
                } else {
                    lines
                }
            })
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        for line in 0..height {
            let mut out: Row = Vec::new();
            for (index, cell) in cells.iter().enumerate() {
                let empty = Vec::new();
                let content = cell.get(line).unwrap_or(&empty);
                let used: u16 = content.iter().map(Span::display_width).sum();
                out.extend(content.iter().cloned());
                let pad = widths[index].saturating_sub(used) as usize;
                if pad > 0 {
                    out.push(Span::plain(" ".repeat(pad)));
                }
                if index + 1 < cells.len() {
                    out.push(Span::styled(" │ ", separator));
                }
            }
            self.emit(out);
        }
    }
}

/// Truncate a row to `width` display columns, splitting the span it lands in.
fn clamp(row: Row, width: u16) -> Row {
    let mut used = 0u16;
    let mut out: Row = Vec::new();
    for span in row {
        let span_width = span.display_width();
        if used + span_width <= width {
            used += span_width;
            out.push(span);
            continue;
        }
        let room = width.saturating_sub(used) as usize;
        if room > 0 {
            let head: String = hard_wrap(span.text(), room)
                .into_iter()
                .next()
                .unwrap_or_default();
            out.push(match span {
                Span::Styled { style, .. } => Span::styled(head, style),
                _ => Span::plain(head),
            });
        }
        break;
    }
    out
}

/// Distribute `available` columns over cells of `natural` width: everything
/// fits at its natural width when there is room, otherwise the overflow is
/// taken from the widest columns first, never below one column.
fn fit_columns(natural: &[u16], available: u16) -> Vec<u16> {
    let mut widths: Vec<u16> = natural.iter().map(|width| (*width).max(1)).collect();
    loop {
        let total: u16 = widths.iter().sum();
        if total <= available {
            return widths;
        }
        let widest = widths
            .iter()
            .enumerate()
            .max_by_key(|(_, width)| **width)
            .map(|(index, _)| index)
            .unwrap_or(0);
        if widths[widest] <= 1 {
            return widths;
        }
        widths[widest] -= 1;
    }
}

/// Split text into word and whitespace runs, preserving both.
fn split_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_space = false;
    for character in text.chars() {
        let space = character.is_whitespace();
        if !current.is_empty() && space != in_space {
            out.push(std::mem::take(&mut current));
        }
        in_space = space;
        // A newline inside a text event is a soft break: it wraps as a space.
        current.push(if character == '\n' { ' ' } else { character });
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Break `text` into chunks of at most `width` display columns, on character
/// boundaries.
fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for character in text.chars() {
        let cell = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + cell > width && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(character);
        used += cell;
    }
    if chunks.is_empty() || !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Greedy word wrap over styled tokens. Trailing spaces are dropped at a break
/// (they would otherwise pad the row past `width`), and a single word wider
/// than the line is hard-split rather than allowed to overflow.
fn wrap(tokens: Vec<Token>, width: u16) -> Vec<Row> {
    let width = width.max(1) as usize;
    let mut rows: Vec<Row> = Vec::new();
    let mut line: Vec<Token> = Vec::new();
    let mut used = 0usize;

    for token in tokens {
        if token.newline {
            rows.push(merge(std::mem::take(&mut line)));
            used = 0;
            continue;
        }
        let token_width = str_width(&token.text);
        if token.space {
            if used == 0 {
                continue; // never open a row with padding
            }
            if used + token_width > width {
                rows.push(merge(std::mem::take(&mut line)));
                used = 0;
                continue;
            }
            used += token_width;
            line.push(token);
            continue;
        }
        if used + token_width > width && used > 0 {
            trim_trailing_spaces(&mut line);
            rows.push(merge(std::mem::take(&mut line)));
            used = 0;
        }
        if token_width > width {
            for chunk in hard_wrap(&token.text, width) {
                let chunk_width = str_width(&chunk);
                if used + chunk_width > width && used > 0 {
                    rows.push(merge(std::mem::take(&mut line)));
                    used = 0;
                }
                line.push(Token {
                    text: chunk,
                    style: token.style,
                    space: false,
                    newline: false,
                });
                used += chunk_width;
            }
            continue;
        }
        used += token_width;
        line.push(token);
    }
    trim_trailing_spaces(&mut line);
    if !line.is_empty() {
        rows.push(merge(line));
    }
    rows
}

fn trim_trailing_spaces(line: &mut Vec<Token>) {
    while matches!(line.last(), Some(token) if token.space) {
        line.pop();
    }
}

/// Collapse adjacent tokens sharing a style into one span per style run.
fn merge(tokens: Vec<Token>) -> Row {
    let mut row: Row = Vec::new();
    for token in tokens {
        match row.last_mut() {
            Some(Span::Styled { text, style }) if *style == token.style => {
                text.push_str(&token.text);
            }
            _ => row.push(Span::styled(token.text, token.style)),
        }
    }
    row
}

/// Re-tokenize already-styled spans (table cells are built before their column
/// width is known).
fn tokenize_spans(spans: &[Span]) -> Vec<Token> {
    let mut tokens = Vec::new();
    for span in spans {
        let style = match span {
            Span::Styled { style, .. } => *style,
            _ => Style::default(),
        };
        for word in split_words(span.text()) {
            tokens.push(Token {
                space: word.chars().all(char::is_whitespace),
                text: word,
                style,
                newline: false,
            });
        }
    }
    tokens
}

fn str_width(text: &str) -> usize {
    text.chars()
        .map(|character| UnicodeWidthChar::width(character).unwrap_or(0))
        .sum()
}

fn row_is_blank(row: &Row) -> bool {
    row.iter().all(|span| span.text().trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{Row, render};
    use crate::theme::Theme;
    use crate::ui::render::{Span, Style};

    fn text(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| row.iter().map(|span| span.text()).collect())
            .collect()
    }

    fn style_of(rows: &[Row], needle: &str) -> Style {
        for row in rows {
            for span in row {
                if span.text().contains(needle) {
                    return match span {
                        Span::Styled { style, .. } => *style,
                        _ => Style::default(),
                    };
                }
            }
        }
        panic!("no span containing {needle:?} in {:?}", text(rows));
    }

    fn widths(rows: &[Row]) -> Vec<u16> {
        rows.iter()
            .map(|row| row.iter().map(Span::display_width).sum())
            .collect()
    }

    #[test]
    fn paragraphs_wrap_at_word_boundaries_and_separate_with_one_blank_row() {
        let rows = render("one two three four\n\nsecond", 10, &Theme::dark());
        assert_eq!(
            text(&rows),
            vec!["one two", "three four", "", "second"],
            "{:?}",
            text(&rows)
        );
        assert!(widths(&rows).iter().all(|width| *width <= 10));
    }

    /// The point of the whole module: styling survives as structure, so a bold
    /// phrase broken across a wrap keeps its style on both rows.
    #[test]
    fn emphasis_survives_a_line_break() {
        let rows = render("plain **bold across the break** tail", 12, &Theme::dark());
        let bold_rows: Vec<&Row> = rows
            .iter()
            .filter(|row| {
                row.iter()
                    .any(|span| matches!(span, Span::Styled { style, .. } if style.attributes.bold))
            })
            .collect();
        assert!(
            bold_rows.len() >= 2,
            "bold run should span rows: {:?}",
            text(&rows)
        );
        assert!(widths(&rows).iter().all(|width| *width <= 12));
    }

    #[test]
    fn inline_styles_map_to_semantic_attributes() {
        let theme = Theme::dark();
        let rows = render("a *it* **st** ~~sk~~ `code` [x](u)", 60, &theme);
        assert!(style_of(&rows, "it").attributes.italic);
        assert!(style_of(&rows, "st").attributes.bold);
        assert!(style_of(&rows, "sk").attributes.strikethrough);
        assert!(style_of(&rows, "x").attributes.underline);
        assert_eq!(style_of(&rows, "code").foreground, Some(theme.tool_call));
        assert_eq!(style_of(&rows, "a").foreground, Some(theme.assistant));
    }

    /// Code is content, not prose: its lines are preserved and hard-wrapped,
    /// never re-flowed on spaces.
    #[test]
    fn code_blocks_keep_their_lines_and_hard_wrap() {
        let rows = render("```sh\necho one two\nls\n```", 8, &Theme::dark());
        assert_eq!(
            text(&rows),
            vec!["sh", "  echo o", "  ne two", "  ls"],
            "{:?}",
            text(&rows)
        );
        assert!(widths(&rows).iter().all(|width| *width <= 8));
    }

    #[test]
    fn lists_number_and_indent_their_continuations() {
        let rows = render(
            "1. first item wraps\n2. second\n\n- bullet",
            12,
            &Theme::dark(),
        );
        assert_eq!(
            text(&rows),
            vec![
                "1. first",
                "   item",
                "   wraps",
                "2. second",
                "",
                "• bullet",
            ],
            "{:?}",
            text(&rows)
        );
        assert!(widths(&rows).iter().all(|width| *width <= 12));
    }

    #[test]
    fn nested_lists_indent_by_level() {
        let rows = render("- outer\n  - inner\n- next", 20, &Theme::dark());
        assert_eq!(
            text(&rows),
            vec!["• outer", "  • inner", "• next"],
            "{:?}",
            text(&rows)
        );
    }

    #[test]
    fn block_quotes_gutter_every_row() {
        let rows = render("> quoted text that wraps", 12, &Theme::dark());
        assert!(
            text(&rows).iter().all(|row| row.starts_with("│ ")),
            "{:?}",
            text(&rows)
        );
        assert!(widths(&rows).iter().all(|width| *width <= 12));
    }

    #[test]
    fn headings_are_bold_and_deep_levels_carry_their_rank() {
        let theme = Theme::dark();
        let rows = render("# Title\n\n### Deep", 40, &theme);
        assert!(style_of(&rows, "Title").attributes.bold);
        assert_eq!(text(&rows)[0], "Title");
        assert_eq!(text(&rows)[2], "### Deep");
    }

    #[test]
    fn tables_fit_the_width_and_bold_their_header() {
        let markdown = "| name | value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |";
        let rows = render(markdown, 30, &Theme::dark());
        let rendered = text(&rows);
        assert!(style_of(&rows, "name").attributes.bold);
        assert!(rendered[1].contains('┼'), "{rendered:?}");
        assert!(
            rendered.iter().any(|row| row.contains("alpha")),
            "{rendered:?}"
        );
        assert!(widths(&rows).iter().all(|width| *width <= 30));
    }

    #[test]
    fn narrow_widths_never_overflow() {
        let markdown = "# Heading\n\ntext **bold** `code`\n\n- item one\n\n> quote\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\n```\nfn main() {}\n```";
        for width in 1..=24u16 {
            let rows = render(markdown, width, &Theme::dark());
            for row in &rows {
                let used: u16 = row.iter().map(Span::display_width).sum();
                assert!(used <= width, "width {width}: row {:?} is {used} wide", row);
            }
        }
    }

    #[test]
    fn wide_characters_count_two_columns() {
        let rows = render("界界界界界", 6, &Theme::dark());
        assert!(widths(&rows).iter().all(|width| *width <= 6));
        assert_eq!(text(&rows).concat(), "界界界界界");
    }

    /// A single newline is a row break, not a space: joined lines would merge
    /// output the model deliberately laid out.
    #[test]
    fn soft_breaks_keep_their_own_row() {
        let rows = render("first line\nsecond line", 40, &Theme::dark());
        assert_eq!(text(&rows), vec!["first line", "second line"]);
    }

    #[test]
    fn trailing_blank_rows_are_dropped() {
        let rows = render("text\n\n\n", 20, &Theme::dark());
        assert_eq!(text(&rows), vec!["text"]);
    }
}
