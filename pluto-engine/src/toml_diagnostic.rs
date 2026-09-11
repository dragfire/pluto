//! TOML failures rendered without the document that produced them.
//!
//! `credentials.toml` is nothing but keys and `config.toml` still supports an
//! inline `api_key`, so the pinned `toml` error `Display` — which prints the
//! offending source line under a caret — turns one stray quote into a warning
//! containing a live credential. Dropping the excerpt is not enough on its
//! own: `serde`'s own messages carry the rejected value (`invalid type:
//! string "sk-…", expected integer`), and those arrive through the same
//! `toml::de::Error`.
//!
//! So nothing that came out of the file is retained here. What survives is
//! what a person needs to find the mistake themselves: which kind of failure
//! it was, and where in the file it is.

use std::ops::Range;

/// What kind of TOML failure occurred.
///
/// Deliberately coarse. A finer category would have to be recovered from the
/// parser's message, and that message is the thing that cannot be trusted to
/// exclude the document; the caller knows which decoding step failed and says
/// so instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TomlErrorKind {
    /// The bytes are not TOML at all.
    Syntax,
    /// The document is TOML, but a value does not fit the target type.
    Shape,
}

impl TomlErrorKind {
    fn describe(self) -> &'static str {
        match self {
            Self::Syntax => "invalid TOML syntax",
            Self::Shape => "a value has the wrong type",
        }
    }
}

/// A 1-based position in a source document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    line: usize,
    column: usize,
}

impl Location {
    pub fn line(&self) -> usize {
        self.line
    }

    pub fn column(&self) -> usize {
        self.column
    }
}

/// A TOML decoding failure stripped of the input it was decoding.
///
/// `Debug` is derived rather than hand-written because there is no field to
/// redact: the type holds a category and a position, and never borrows or
/// copies the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedactedTomlError {
    kind: TomlErrorKind,
    location: Option<Location>,
}

impl RedactedTomlError {
    /// Build from a byte span into `input`.
    ///
    /// Takes the span rather than an error because the CLI decodes the same
    /// user-facing `config.toml` through a different `toml` major version;
    /// both expose `span()`, neither exposes a message this type could trust.
    pub fn new(kind: TomlErrorKind, input: &str, span: Option<Range<usize>>) -> Self {
        Self {
            kind,
            location: span.map(|span| translate_position(input, span.start)),
        }
    }

    /// The document is not TOML.
    pub fn syntax(input: &str, error: &toml::de::Error) -> Self {
        Self::new(TomlErrorKind::Syntax, input, error.span())
    }

    /// The document is TOML but does not fit the requested type.
    pub fn shape(input: &str, error: &toml::de::Error) -> Self {
        Self::new(TomlErrorKind::Shape, input, error.span())
    }

    pub fn kind(&self) -> TomlErrorKind {
        self.kind
    }

    pub fn location(&self) -> Option<Location> {
        self.location
    }
}

impl std::fmt::Display for RedactedTomlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.kind.describe())?;
        match self.location {
            Some(location) => write!(
                formatter,
                " at line {}, column {}",
                location.line, location.column
            ),
            // A `serde` error raised away from any recorded span still has to
            // say the position is unknown rather than silently imply line 1.
            None => formatter.write_str(" at an unrecorded position"),
        }
    }
}

impl std::error::Error for RedactedTomlError {}

/// Byte offset to 1-based line and column.
///
/// The column counts characters, not bytes, so a position after non-ASCII
/// text matches what an editor shows. An offset past the end reports the
/// position just past the last character, which is where an unterminated
/// value ends.
fn translate_position(input: &str, offset: usize) -> Location {
    let offset = offset.min(input.len());
    let consumed = &input[..floor_char_boundary(input, offset)];
    let line_start = consumed.rfind('\n').map_or(0, |index| index + 1);
    Location {
        line: consumed.bytes().filter(|byte| *byte == b'\n').count() + 1,
        column: consumed[line_start..].chars().count() + 1,
    }
}

/// `str::floor_char_boundary` is still unstable; a span from a parser is
/// already on a boundary, but this type must not panic on a malformed one.
fn floor_char_boundary(input: &str, offset: usize) -> usize {
    let mut offset = offset;
    while offset > 0 && !input.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "REVIEW_SENTINEL_SECRET";

    /// The defect this type exists for: `toml`'s own `Display` quotes the
    /// source line, so the credential ends up in the warning.
    #[test]
    fn the_parser_rendering_this_replaces_does_leak_the_document() {
        let document = format!("[providers]\nopenrouter = \"{SENTINEL}\" trailing\n");

        let error = toml::from_str::<toml::Table>(&document).expect_err("malformed");

        assert!(
            error.to_string().contains(SENTINEL),
            "upstream stopped quoting the source line; this type's premise needs rechecking"
        );
    }

    #[test]
    fn a_syntax_failure_keeps_the_position_and_drops_the_line() {
        let document = format!("[providers]\nopenrouter = \"{SENTINEL}\" trailing\n");
        let error = toml::from_str::<toml::Table>(&document).expect_err("malformed");

        let redacted = RedactedTomlError::syntax(&document, &error);

        assert_eq!(redacted.kind(), TomlErrorKind::Syntax);
        assert_eq!(redacted.location().expect("span").line(), 2);
        let rendered = format!("{redacted} {redacted:?}");
        assert!(!rendered.contains(SENTINEL), "{rendered}");
        assert!(rendered.contains("line 2"), "{rendered}");
    }

    /// `serde` puts the rejected value in its own message, with no source
    /// excerpt involved, so the shape path needs its own guard.
    #[test]
    fn a_shape_failure_drops_the_rejected_value() {
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code, reason = "deserialized only to provoke the type error")]
        struct Target {
            width: u32,
        }
        let document = format!("width = \"{SENTINEL}\"\n");
        let error = toml::from_str::<Target>(&document).expect_err("wrong type");
        assert!(
            error.to_string().contains(SENTINEL),
            "premise: serde embeds the value"
        );

        let redacted = RedactedTomlError::shape(&document, &error);

        assert_eq!(redacted.kind(), TomlErrorKind::Shape);
        let rendered = format!("{redacted} {redacted:?}");
        assert!(!rendered.contains(SENTINEL), "{rendered}");
    }

    /// The column is measured from the *last* newline before the offset, and
    /// in characters rather than bytes, so it matches what an editor shows.
    /// Three lines, because with two the first and last newline coincide.
    #[test]
    fn a_position_counts_characters_from_the_enclosing_line() {
        let input = "# héllo\n[table]\nkey = 1\n";
        let offset = input.find("= 1").expect("value");

        let location = translate_position(input, offset);

        assert_eq!((location.line(), location.column()), (3, 5));
        assert_eq!(
            translate_position(input, 3),
            Location { line: 1, column: 4 }
        );
    }

    #[test]
    fn an_absent_span_says_so_rather_than_implying_the_first_line() {
        let redacted = RedactedTomlError::new(TomlErrorKind::Shape, "key = 1\n", None);

        assert!(redacted.location().is_none());
        assert!(redacted.to_string().contains("unrecorded"));
    }

    /// A span that is not on a character boundary must not panic.
    #[test]
    fn an_offset_inside_a_character_does_not_panic() {
        let location = translate_position("é", 1);

        assert_eq!((location.line(), location.column()), (1, 1));
        assert_eq!(translate_position("é", 99).column(), 2);
    }
}
