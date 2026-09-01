//! Codepoints that render identically but do not compare equal.
//!
//! The one anchor failure re-reading cannot fix: the model's `old_text` and the
//! file's bytes look the same on screen. Folding them is how the tool can say
//! so instead of reporting a bare mismatch.

/// Codepoints named in a [`Rejection::Confusable`] before the list is cut.
/// Enough to see the pattern; a model that fixes three of them fixes the rest.
pub(super) const CONFUSABLE_ECHO_LIMIT: usize = 3;

/// Fold a character to the ASCII one it is indistinguishable from on screen.
///
/// Deliberately a small closed table rather than a Unicode confusables crate:
/// these are the ones that actually reach a text-editing tool, because they are
/// what word processors, rendered documentation, and terminal output substitute
/// into text a model then copies into an anchor. Returns `None` for a character
/// that is not a look-alike, which is the overwhelming majority.
pub(super) fn fold_confusable(ch: char) -> Option<char> {
    Some(match ch {
        // Space-like. NBSP is the common one: it survives a copy out of
        // rendered output and is invisible everywhere.
        '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{2000}'..='\u{200A}' | '\u{3000}' => ' ',
        // Zero-width, and the BOM in its zero-width-no-break-space role. These
        // fold to nothing rather than to a character, handled by the caller.
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' => return None,
        '\u{2018}' | '\u{2019}' | '\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201F}' | '\u{2033}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2044}' => '/',
        '\u{037E}' => ';',
        '\u{00B7}' | '\u{2027}' => '.',
        // Cyrillic and Greek letters that are pixel-identical to Latin ones in
        // every monospace font.
        '\u{0410}' => 'A',
        '\u{0412}' => 'B',
        '\u{0415}' | '\u{0395}' => 'E',
        '\u{041A}' | '\u{039A}' => 'K',
        '\u{041C}' | '\u{039C}' => 'M',
        '\u{041D}' | '\u{0397}' => 'H',
        '\u{041E}' | '\u{039F}' => 'O',
        '\u{0420}' | '\u{03A1}' => 'P',
        '\u{0421}' => 'C',
        '\u{0422}' | '\u{03A4}' => 'T',
        '\u{0425}' | '\u{03A7}' => 'X',
        '\u{0430}' => 'a',
        '\u{0435}' => 'e',
        '\u{043E}' => 'o',
        '\u{0440}' => 'p',
        '\u{0441}' => 'c',
        '\u{0443}' => 'y',
        '\u{0445}' => 'x',
        _ => return Some(ch),
    })
}

/// Zero-width characters vanish; look-alikes fold; everything else is itself.
///
/// Returns the folded text alongside a map from each of its byte offsets back
/// to the offset it came from, which is what lets a fold-match be reported
/// against the real span in the file. Folding is per character, so the map is
/// exact — unlike the length of the folded string, which is not the original's.
pub(super) fn fold_confusables(text: &str) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(text.len());
    let mut origins = Vec::with_capacity(text.len());
    for (offset, ch) in text.char_indices() {
        let Some(replacement) = fold_confusable(ch) else {
            continue;
        };
        let before = folded.len();
        folded.push(replacement);
        origins.resize(before + replacement.len_utf8(), offset);
    }
    (folded, origins)
}

/// Describe how two spans that fold alike actually differ, anchor side first.
///
/// Walks both in parallel, skipping the zero-width characters that folding
/// dropped, so each surviving pair is a genuine correspondence. Reports at most
/// [`CONFUSABLE_ECHO_LIMIT`] distinct differences: a model that fixes three
/// fixes the rest.
pub(super) fn describe_confusable_differences(anchor: &str, file_span: &str) -> Vec<String> {
    let zero_width = |ch: &char| fold_confusable(*ch).is_none();
    let mut anchor_chars = anchor.chars().peekable();
    let mut file_chars = file_span.chars().peekable();
    let mut differences: Vec<String> = Vec::new();
    loop {
        // Zero-width characters have no counterpart, so they are reported where
        // they sit rather than paired off against a real character.
        while anchor_chars.peek().is_some_and(zero_width) {
            let ch = anchor_chars.next().expect("peeked");
            push_unique(
                &mut differences,
                format!(
                    "your anchor has U+{:04X}, a zero-width character the file does not have",
                    ch as u32
                ),
            );
        }
        while file_chars.peek().is_some_and(zero_width) {
            let ch = file_chars.next().expect("peeked");
            push_unique(
                &mut differences,
                format!(
                    "the file has U+{:04X}, a zero-width character your anchor does not have",
                    ch as u32
                ),
            );
        }
        match (anchor_chars.next(), file_chars.next()) {
            (Some(from_anchor), Some(from_file)) if from_anchor != from_file => push_unique(
                &mut differences,
                format!(
                    "your anchor has U+{:04X} ('{}') where the file has U+{:04X} ('{}')",
                    from_anchor as u32,
                    from_anchor.escape_debug(),
                    from_file as u32,
                    from_file.escape_debug()
                ),
            ),
            (Some(_), Some(_)) => {}
            _ => break,
        }
    }
    differences.truncate(CONFUSABLE_ECHO_LIMIT);
    differences
}

pub(super) fn push_unique(differences: &mut Vec<String>, described: String) {
    if !differences.contains(&described) {
        differences.push(described);
    }
}
