//! Test-only helpers for the new-pipeline renderer tests. Everything here is
//! `#[cfg(test)]`, so it never ships.

/// Whitespace + wide-char-copy normalization. Rows are space-padded and
/// wrapping inserts whitespace; keep wide chars' content so duplicates are not
/// masked.
pub fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}
