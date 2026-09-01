//! Delimiter balance, reported and never enforced.
//!
//! Its own module rather than living with the string helpers: this is analysis
//! *about* an edit for the report, not a transformation applied to one, and
//! filing it under text handling is how a catch-all starts.

/// Bracket and quote nesting, counted so an edit can be compared against the
/// file it started from.
///
/// A *delta*, never an absolute judgement: plenty of perfectly good files are
/// unbalanced by this measure — a snippet in a doc comment, a Rust lifetime
/// `'a` read as an open quote, a `<` that is a comparison. Reporting those
/// would be noise on every edit to such a file. Reporting that an edit *made*
/// the count worse is a signal, because the model just wrote the thing that
/// changed it.
///
/// Language-agnostic on purpose: this crate has no parser, and a check that
/// works on every file the tool can edit is worth more here than a precise one
/// that covers a single language in a polyglot repo.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Balance {
    pub(super) round: i64,
    pub(super) square: i64,
    pub(super) curly: i64,
    /// Odd counts, not depths — quotes do not nest.
    pub(super) double_quotes: u64,
    pub(super) backticks: u64,
}

impl Balance {
    pub(super) fn of(text: &str) -> Self {
        let mut balance = Balance::default();
        for ch in text.chars() {
            match ch {
                '(' => balance.round += 1,
                ')' => balance.round -= 1,
                '[' => balance.square += 1,
                ']' => balance.square -= 1,
                '{' => balance.curly += 1,
                '}' => balance.curly -= 1,
                '"' => balance.double_quotes += 1,
                '`' => balance.backticks += 1,
                _ => {}
            }
        }
        balance
    }

    /// Names of the delimiters this edit left *less* balanced than it found
    /// them. Empty is the overwhelmingly common case.
    pub(super) fn regressions_from(&self, before: &Balance) -> Vec<&'static str> {
        let mut worse = Vec::new();
        let mut check = |name, before: i64, after: i64| {
            if after.abs() > before.abs() {
                worse.push(name);
            }
        };
        check("parentheses", before.round, self.round);
        check("square brackets", before.square, self.square);
        check("braces", before.curly, self.curly);
        // Parity, not magnitude: an edit adding two quotes keeps the file
        // balanced, and only a flip from even to odd is evidence of a
        // half-written string.
        if self.double_quotes % 2 != before.double_quotes % 2 {
            worse.push("double quotes");
        }
        if self.backticks % 2 != before.backticks % 2 {
            worse.push("backticks");
        }
        worse
    }
}
