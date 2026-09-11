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
//! - Fenced code is syntax-highlighted into the same semantic spans; unknown
//!   fence labels retain the plain code style.
//! - Code is hard-wrapped, never word-wrapped: its line structure is content.

use crossterm::style::Color as TerminalColor;
use pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use std::str::FromStr;
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    FontStyle, ScopeSelectors, Style as SyntectStyle, StyleModifier, Theme as SyntectTheme,
    ThemeItem, ThemeSettings,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::render::{Attributes, Span, Style};
use crate::theme::Theme;

/// One rendered terminal row: styled runs, left to right.
pub type Row = Vec<Span>;

/// Render `markdown` into styled rows at most `width` columns wide.
pub fn render(markdown: &str, width: u16, theme: &Theme) -> Vec<Row> {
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
    /// Verbatim buffer and optional language for the fenced block being read.
    code: Option<CodeBlock>,
    /// Cells of the table being built, and whether the current row is its head.
    table: Option<Table>,
}

struct CodeBlock {
    language: Option<String>,
    source: String,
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
                        code.source.push_str(&text);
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
                // Rank is carried by color and indent, never by the source `#`
                // marks: a heading that still shows its marks reads as markdown
                // the renderer failed to render, next to bullets and rules that
                // it does draw. H1 takes the accent; H2 sits at body ink; H3 and
                // deeper step in by one flat indent — flat, because scaling it
                // per level would push H5/H6 off a narrow frame for a
                // distinction no reader tracks.
                let accent = self.theme.status;
                self.push_style(|style| {
                    style.attributes.bold = true;
                    if level == HeadingLevel::H1 {
                        style.foreground = Some(accent);
                    }
                });
                if heading_is_indented(level) {
                    self.prefixes.push(vec![Span::plain("  ")]);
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
                let language = match &kind {
                    CodeBlockKind::Fenced(language) if !language.is_empty() => {
                        Some(language.to_string())
                    }
                    CodeBlockKind::Fenced(_) | CodeBlockKind::Indented => None,
                };
                if let Some(language) = &language {
                    self.emit(vec![Span::styled(
                        language.clone(),
                        Style {
                            foreground: Some(self.theme.muted),
                            ..Default::default()
                        },
                    )]);
                }
                self.prefixes.push(vec![Span::plain("  ")]);
                // The block's base ink, matching the highlighter's own default
                // (see `syntax_theme`) so a highlighted block and an
                // unhighlightable one read as the same kind of thing.
                self.styles.push(Style {
                    foreground: Some(self.theme.assistant),
                    ..Default::default()
                });
                self.code = Some(CodeBlock {
                    language,
                    source: String::new(),
                });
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
            TagEnd::Paragraph => self.flush_block(),
            TagEnd::Heading(level) => {
                self.flush_block();
                self.styles.pop();
                // Must test the same predicate the start arm pushed on: an
                // unbalanced prefix stack indents every block that follows.
                if heading_is_indented(level) {
                    self.prefixes.pop();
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
        let Some(code) = self.code.take() else {
            return;
        };
        let width = self.content_width() as usize;
        for line in highlight_code(&code.source, code.language.as_deref(), self.theme) {
            for chunk in hard_wrap_spans(&line, width) {
                self.emit(chunk);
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
                let width: u16 = cell
                    .iter()
                    .map(Span::display_width)
                    .fold(0u16, u16::saturating_add);
                natural[index] = natural[index].max(width);
            }
        }
        // Separators cost 3 columns between each pair (" │ ").
        let separators = crate::geometry::capped_u16(columns.saturating_sub(1).saturating_mul(3));
        let available = self
            .content_width()
            .saturating_sub(separators)
            .max(crate::geometry::capped_u16(columns));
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

/// Whether a heading of this level is drawn one indent step in. H1 and H2 are
/// document-level and stay flush; H3 and deeper are subordinate and say so by
/// position. Shared by the start and end arms so the prefix stack stays balanced.
fn heading_is_indented(level: HeadingLevel) -> bool {
    level > HeadingLevel::H2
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

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    // `two-face` supplies the extra definitions absent from syntect's default
    // bundle, notably TypeScript, TSX, TOML, and Dockerfile.
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}

/// Resolve the token after the opening fence. Markdown producers commonly use
/// aliases (`rs`, `py`, `sh`) instead of the syntax definition's canonical
/// name, so normalize those before asking syntect. Unknown tokens deliberately
/// fall back to the plain code style.
fn syntax_for_language<'a>(set: &'a SyntaxSet, language: &str) -> Option<&'a SyntaxReference> {
    let token = language
        .split(|character: char| character.is_whitespace() || matches!(character, '{' | ','))
        .find(|token| !token.is_empty())?
        .trim_matches(|character: char| character == '.' || character == '#')
        .to_ascii_lowercase();
    let token = match token.as_str() {
        "rs" => "rust",
        "js" => "javascript",
        "jsx" => "javascript",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "py" => "python",
        "rb" => "ruby",
        "sh" | "shell" => "bash",
        "yml" => "yaml",
        "md" => "markdown",
        other => other,
    };
    set.find_syntax_by_token(token)
}

fn syntax_color(color: TerminalColor) -> syntect::highlighting::Color {
    match color {
        TerminalColor::Rgb { r, g, b } => syntect::highlighting::Color { r, g, b, a: 255 },
        TerminalColor::AnsiValue(value) => syntect::highlighting::Color {
            r: value,
            g: value,
            b: value,
            a: 255,
        },
        TerminalColor::Black => syntect::highlighting::Color {
            r: 0,
            g: 0,
            b: 0,
            a: 255,
        },
        TerminalColor::DarkGrey => syntect::highlighting::Color {
            r: 85,
            g: 85,
            b: 85,
            a: 255,
        },
        TerminalColor::Red | TerminalColor::DarkRed => syntect::highlighting::Color {
            r: 205,
            g: 49,
            b: 49,
            a: 255,
        },
        TerminalColor::Green | TerminalColor::DarkGreen => syntect::highlighting::Color {
            r: 13,
            g: 188,
            b: 121,
            a: 255,
        },
        TerminalColor::Yellow | TerminalColor::DarkYellow => syntect::highlighting::Color {
            r: 229,
            g: 229,
            b: 16,
            a: 255,
        },
        TerminalColor::Blue | TerminalColor::DarkBlue => syntect::highlighting::Color {
            r: 36,
            g: 114,
            b: 200,
            a: 255,
        },
        TerminalColor::Magenta | TerminalColor::DarkMagenta => syntect::highlighting::Color {
            r: 188,
            g: 63,
            b: 188,
            a: 255,
        },
        TerminalColor::Cyan | TerminalColor::DarkCyan => syntect::highlighting::Color {
            r: 17,
            g: 168,
            b: 205,
            a: 255,
        },
        TerminalColor::White => syntect::highlighting::Color {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        },
        TerminalColor::Grey => syntect::highlighting::Color {
            r: 204,
            g: 204,
            b: 204,
            a: 255,
        },
        TerminalColor::Reset => syntect::highlighting::Color {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        },
    }
}

/// Build a small TextMate theme from Pluto's palette. Keeping this adapter at
/// the boundary means syntax highlighting remains semantic and custom Pluto
/// themes still control the resulting terminal colors.
fn syntax_theme(theme: &Theme) -> SyntectTheme {
    // Four inks, deliberately. An earlier version colored six scopes and left
    // the *default* foreground on the accent, so every token matching none of
    // them — punctuation, operators, identifiers, every variable and property
    // name — came out in the accent too. That is most of the characters in real
    // code, which is how a code block became a wall of one color that no theme
    // switch could fix: every theme defines an accent, so the switch only
    // changed which color flooded the block.
    //
    // Functions and types are deliberately absent: they render as body text,
    // like the identifiers they sit among. Distinguishing them cost two more
    // inks in a block that already had five, and the reader can see a call from
    // its parentheses.
    //
    // Bold is confined to keywords for the same reason. Weight applied to a
    // large share of tokens stops being emphasis and becomes texture.
    let scopes = [
        ("comment", theme.muted, FontStyle::ITALIC),
        (
            "string | string.quoted",
            theme.tool_result,
            FontStyle::empty(),
        ),
        (
            "constant.numeric | constant.language",
            theme.reasoning,
            FontStyle::empty(),
        ),
        ("keyword | storage", theme.status, FontStyle::BOLD),
    ]
    .into_iter()
    .filter_map(|(selector, color, font_style)| {
        let scope = match ScopeSelectors::from_str(selector) {
            Ok(scope) => scope,
            Err(error) => {
                tracing::error!(%error, selector, "invalid built-in syntax theme scope");
                return None;
            }
        };
        Some(ThemeItem {
            scope,
            style: StyleModifier {
                foreground: Some(syntax_color(color)),
                font_style: Some(font_style),
                ..Default::default()
            },
        })
    })
    .collect();

    SyntectTheme {
        name: Some("Pluto".to_string()),
        settings: ThemeSettings {
            // Body ink, not the accent: this is what every unscoped token gets,
            // so it is the ink the block is mostly written in. Code is text
            // first and syntax second.
            foreground: Some(syntax_color(theme.assistant)),
            ..Default::default()
        },
        scopes,
        ..Default::default()
    }
}

fn terminal_style(style: SyntectStyle) -> Style {
    let font_style = style.font_style;
    Style {
        foreground: Some(TerminalColor::Rgb {
            r: style.foreground.r,
            g: style.foreground.g,
            b: style.foreground.b,
        }),
        attributes: Attributes {
            bold: font_style.contains(FontStyle::BOLD),
            italic: font_style.contains(FontStyle::ITALIC),
            underline: font_style.contains(FontStyle::UNDERLINE),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn merge_spans(spans: impl IntoIterator<Item = Span>) -> Row {
    let mut row = Vec::new();
    for span in spans {
        if let Some(Span::Styled { text, style }) = row.last_mut()
            && let Span::Styled {
                text: next_text,
                style: next_style,
            } = &span
            && *style == *next_style
        {
            text.push_str(next_text);
            continue;
        }
        row.push(span);
    }
    row
}

/// Highlight each logical source line. The highlighter is intentionally kept
/// alive across lines: multiline strings and comments depend on parser state.
///
/// Public because fenced blocks are not the only place source text appears —
/// the compact activity rail inks shell commands with the same function so a
/// command reads identically wherever it is shown. Callers outside a fence are
/// responsible for caching: a fresh syntect theme and `HighlightLines` are
/// built per call, which is fine once per code block but not once per frame.
pub fn highlight_code(source: &str, language: Option<&str>, theme: &Theme) -> Vec<Row> {
    // A block with no language, no syntax, or a failed parse is plain text, and
    // renders as plain text. Inking it with the accent said "this is special" of
    // the one case the highlighter could tell us nothing about.
    let fallback = Style {
        foreground: Some(theme.assistant),
        ..Default::default()
    };
    let source = source.trim_end_matches('\n');
    let lines: Vec<&str> = if source.is_empty() {
        vec![""]
    } else {
        source.split_inclusive('\n').collect()
    };
    let Some(language) = language else {
        return lines
            .into_iter()
            .map(|line| vec![Span::styled(line.trim_end_matches(['\r', '\n']), fallback)])
            .collect();
    };
    let Some(syntax) = syntax_for_language(syntax_set(), language) else {
        return lines
            .into_iter()
            .map(|line| vec![Span::styled(line.trim_end_matches(['\r', '\n']), fallback)])
            .collect();
    };

    let syntax_set = syntax_set();
    let syntax_theme = syntax_theme(theme);
    let mut highlighter = HighlightLines::new(syntax, &syntax_theme);
    lines
        .into_iter()
        .map(|line| {
            let highlighted = highlighter.highlight_line(line, syntax_set);
            match highlighted {
                Ok(ranges) => merge_spans(ranges.into_iter().filter_map(|(style, text)| {
                    let text = text.trim_end_matches(['\r', '\n']);
                    (!text.is_empty()).then(|| Span::styled(text, terminal_style(style)))
                })),
                Err(error) => {
                    tracing::debug!(%error, language, "syntax highlighting failed; using plain code");
                    vec![Span::styled(line.trim_end_matches(['\r', '\n']), fallback)]
                }
            }
        })
        .collect()
}

/// Hard-wrap a highlighted line without flattening its style runs. Display
/// width is computed from terminal cells, not UTF-8 bytes or ANSI escapes.
fn hard_wrap_spans(spans: &[Span], width: usize) -> Vec<Row> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let style = match span {
            Span::Styled { style, .. } => *style,
            _ => Style::default(),
        };
        // Clusters, not characters: see `str_width`.
        for cluster in span.text().graphemes(true) {
            let cell = str_width(cluster);
            if used + cell > width && !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            let character = Span::styled(cluster, style);
            if let Some(Span::Styled { text, style: last }) = row.last_mut()
                && *last == style
            {
                text.push_str(character.text());
            } else {
                row.push(character);
            }
            used += cell;
        }
    }
    if rows.is_empty() || !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// Break `text` into chunks of at most `width` display columns, on character
/// boundaries.
fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for cluster in text.graphemes(true) {
        let cell = str_width(cluster);
        if used + cell > width && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push_str(cluster);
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

/// Display width of a whole string.
///
/// `UnicodeWidthStr`, not a sum of per-character widths: an emoji presentation
/// sequence is two columns while its base and its variation selector measure
/// 1 and 0 apart, so the summed form disagrees with what the frame — and the
/// terminal — will do with the same text.
fn str_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn row_is_blank(row: &Row) -> bool {
    row.iter().all(|span| span.text().trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{Row, render, syntax_for_language, syntax_set};
    use crate::render::{Span, Style};
    use crate::theme::Theme;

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
    fn fenced_language_highlights_code_with_theme_colors() {
        let theme = Theme::dark();
        let rows = render(
            "```rs\nfn main() { let answer = 42; println!(\"ok\"); }\n```",
            80,
            &theme,
        );
        assert_eq!(style_of(&rows, "fn").foreground, Some(theme.status));
        assert_eq!(style_of(&rows, "42").foreground, Some(theme.reasoning));
        assert_eq!(style_of(&rows, "ok").foreground, Some(theme.tool_result));
    }

    #[test]
    fn fenced_highlighting_preserves_multiline_parser_state() {
        let theme = Theme::dark();
        let rows = render(
            "```rust\n/* first line\n   second line */\nlet value = \"first\nsecond\";\n```",
            80,
            &theme,
        );
        assert_eq!(style_of(&rows, "second line").foreground, Some(theme.muted));
        assert!(rows.iter().any(|row| {
            row.iter().any(|span| {
                span.text().contains("second")
                    && matches!(span, Span::Styled { style, .. } if style.foreground == Some(theme.tool_result))
            })
        }));
    }

    #[test]
    fn common_fixture_languages_resolve_to_syntaxes() {
        for language in ["rust", "python", "typescript", "tsx"] {
            assert!(
                syntax_for_language(syntax_set(), language).is_some(),
                "missing syntax definition for {language}"
            );
        }
    }

    /// A block the highlighter cannot parse is plain text and renders as plain
    /// text, in the same ink a parsed block uses for everything it has nothing
    /// to say about.
    #[test]
    fn unknown_fenced_language_keeps_plain_code_fallback() {
        let theme = Theme::dark();
        let rows = render("```not-a-language\nfn main() {}\n```", 80, &theme);
        assert_eq!(style_of(&rows, "fn main").foreground, Some(theme.assistant));
    }

    /// Body ink is a code block's default; only the four scopes that carry
    /// meaning depart from it, and the accent — UI chrome, meaning "a tool ran"
    /// — appears nowhere inside one.
    ///
    /// The default ink is most of the characters in real code, so getting it
    /// wrong colors the whole block and no theme switch can undo it.
    #[test]
    fn code_blocks_are_body_ink_with_only_meaningful_scopes_colored() {
        let theme = Theme::dark();
        let rows = render(
            "```rust\nlet baseUrl: String = compute(x, 1); // note\n```",
            80,
            &theme,
        );
        // Unscoped tokens — an identifier, a type position, a call — are text.
        for plain in ["baseUrl", "String", "compute"] {
            assert_eq!(
                style_of(&rows, plain).foreground,
                Some(theme.assistant),
                "{plain} should be body ink"
            );
        }
        // The scopes that do carry meaning still do.
        assert_eq!(style_of(&rows, "let").foreground, Some(theme.status));
        assert_eq!(style_of(&rows, "1").foreground, Some(theme.reasoning));
        assert_eq!(style_of(&rows, "note").foreground, Some(theme.muted));
        // Weight is confined to keywords, so it still reads as emphasis.
        assert!(style_of(&rows, "let").attributes.bold);
        assert!(!style_of(&rows, "compute").attributes.bold);
        // Nothing in the block wears the accent.
        for row in &rows {
            for span in row {
                assert!(
                    !matches!(span, Span::Styled { style, .. }
                        if style.foreground == Some(theme.tool_call)),
                    "accent leaked into a code block: {:?}",
                    span.text()
                );
            }
        }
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
    fn headings_carry_their_rank_by_color_and_indent() {
        let theme = Theme::dark();
        let rows = render("# Title\n\n## Section\n\n### Deep", 40, &theme);
        let rendered = text(&rows);

        assert!(style_of(&rows, "Title").attributes.bold);
        assert_eq!(style_of(&rows, "Title").foreground, Some(theme.status));
        assert_eq!(rendered[0], "Title");

        assert!(style_of(&rows, "Section").attributes.bold);
        assert_eq!(rendered[2], "Section");

        assert!(style_of(&rows, "Deep").attributes.bold);
        assert_eq!(rendered[4], "  Deep");

        assert!(
            !rendered.iter().any(|row| row.contains('#')),
            "source marks must never survive into the rendered rows: {rendered:?}"
        );
    }

    #[test]
    fn deep_headings_indent_every_row_and_leave_the_stack_balanced() {
        let rows = render(
            "### a heading long enough to wrap across rows\n\nbody",
            14,
            &Theme::dark(),
        );
        let rendered = text(&rows);
        let heading_rows = rendered
            .iter()
            .take_while(|row| !row.is_empty())
            .collect::<Vec<_>>();
        assert!(heading_rows.len() > 1, "{rendered:?}");
        assert!(
            heading_rows.iter().all(|row| row.starts_with("  ")),
            "{rendered:?}"
        );
        assert_eq!(
            rendered.last().map(String::as_str),
            Some("body"),
            "the heading indent must not leak into the block after it: {rendered:?}"
        );
        assert!(widths(&rows).iter().all(|width| *width <= 14));
    }

    #[test]
    fn deep_headings_never_overflow_a_narrow_frame() {
        let rows = render("### Deep heading text", 4, &Theme::dark());
        assert!(widths(&rows).iter().all(|width| *width <= 4), "{rows:?}");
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
