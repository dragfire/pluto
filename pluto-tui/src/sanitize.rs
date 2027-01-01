//! Removing terminal control sequences from text the renderer does not own.
//!
//! A tool result, a filename, a provider response and a displayed command are
//! all bytes someone else chose. Passed through as text they are not text: a
//! `\x1b[2J` erases the screen, a `\x1b[H` re-homes the cursor, and an OSC
//! sequence can reach the clipboard or the window title. None of that is
//! visible to the layout, so the frame's model of the screen and the screen
//! itself stop agreeing — this is a geometry bug as much as a trust one.
//!
//! Two contracts, because the layout and the wire want different things:
//!
//! - [`for_layout`] runs before wrapping and truncation. It keeps `\n`, which
//!   the wrapper splits rows on, and expands `\t`, which the wrapper cannot
//!   measure.
//! - [`for_emission`] runs at the encoder, on text that is already one row.
//!   Nothing that moves the cursor survives it.
//!
//! Both are idempotent, and sanitizing before measurement is what makes the
//! measurement true. `UnicodeWidthStr::width` counts the *parameters* of an
//! escape sequence as ordinary text — `\x1b[2J` measures three columns and
//! draws none — so text measured before sanitizing is measured wrong in
//! either direction. Layout therefore sanitizes first, and the encoder
//! sanitizes again as a floor: a path that skipped [`for_layout`] can only
//! produce a row narrower than the frame planned, never one that overruns it.
//!
//! `Span::RawAnsi` is deliberately exempt. It is the one place styled bytes
//! are meant to pass through, and keeping it means "emit raw control bytes" is
//! an explicit decision at the call site rather than an accident of which
//! string happened to hold an escape.

use std::borrow::Cow;

/// Columns a tab becomes.
///
/// A real terminal advances to the next multiple-of-8 tab stop, which depends
/// on the column the tab lands in — a number the wrapper does not have while
/// it is deciding where rows break. A fixed expansion is an approximation, but
/// it is one the geometry can measure; the alternative, passing the tab
/// through, is a column advance nothing accounted for.
const TAB_INDENT: &str = "    ";

/// Sanitize text that is about to be wrapped, truncated, or measured.
///
/// Keeps `\n`: callers split rows on it, and removing it here would join two
/// source lines into one.
pub fn for_layout(text: &str) -> Cow<'_, str> {
    sanitize(text, Contract::Layout)
}

/// Sanitize text that is about to be written to the terminal.
///
/// A `\n` reaching this point is a bug in the layout above it — a
/// `RenderLine` is one row — so it is removed rather than allowed to scroll
/// the screen under a frame that thinks it did not.
pub fn for_emission(text: &str) -> Cow<'_, str> {
    sanitize(text, Contract::Emission)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Contract {
    Layout,
    Emission,
}

impl Contract {
    /// What a character that is not part of an escape sequence becomes.
    /// `None` removes it.
    fn keep(self, character: char) -> Option<&'static str> {
        match character {
            '\t' => match self {
                Self::Layout => Some(TAB_INDENT),
                Self::Emission => Some(""),
            },
            '\n' => match self {
                Self::Layout => Some("\n"),
                Self::Emission => Some(""),
            },
            // C0, DEL, and C1. C1 is included even though a UTF-8 terminal
            // does not read U+0085 as NEL: the same bytes reach logs, pipes,
            // and terminals that are not in UTF-8 mode.
            character if is_control(character) => Some(""),
            _ => None,
        }
    }
}

fn is_control(character: char) -> bool {
    matches!(character, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

fn sanitize(text: &str, contract: Contract) -> Cow<'_, str> {
    // The overwhelmingly common case is text with nothing to remove, and it
    // is measured on every span of every frame. Scan first, allocate only on
    // a hit.
    let first = text
        .char_indices()
        .find(|(_, character)| is_control(*character) && contract.keep(*character) != Some("\n"));
    let Some((first, _)) = first else {
        return Cow::Borrowed(text);
    };

    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    let mut characters = text[first..].chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            consume_escape(&mut characters);
            continue;
        }
        match contract.keep(character) {
            Some(replacement) => out.push_str(replacement),
            None => out.push(character),
        }
    }
    Cow::Owned(out)
}

/// Consume the remainder of an escape sequence, leaving the iterator on the
/// first character after it.
///
/// The introducer has already been taken. A truncated sequence — output cut
/// mid-escape by a bounded reader, or split across two stream chunks — ends
/// the iterator, which is the correct place to stop: nothing is emitted
/// either way.
fn consume_escape<I: Iterator<Item = char>>(characters: &mut std::iter::Peekable<I>) {
    match characters.next() {
        // CSI: parameters and intermediates, then one final byte.
        Some('[') => {
            for character in characters.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&character) {
                    break;
                }
            }
        }
        // OSC and the string-argument sequences, terminated by BEL or ST
        // (`ESC \`). Both terminators are checked for all of them: a terminal
        // that accepts BEL for OSC is the reason OSC is exploitable at all.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(character) = characters.next() {
                match character {
                    '\u{7}' => break,
                    '\u{1b}' => {
                        // `ESC \` ends the string; any other `ESC` starts a
                        // new sequence, so hand it back to the caller's loop
                        // by consuming it here.
                        if characters.peek() == Some(&'\\') {
                            characters.next();
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        // Two-character sequences (`ESC c` full reset, `ESC ( B` charset
        // selection, `ESC 7` save cursor). The intermediates of the
        // three-character forms are consumed by the same rule that ends a
        // CSI: everything up to and including the first final byte.
        Some(character) if ('\u{20}'..='\u{2f}').contains(&character) => {
            for character in characters.by_ref() {
                if ('\u{30}'..='\u{7e}').contains(&character) {
                    break;
                }
            }
        }
        // A lone `ESC` at the end of the text, or one followed by a single
        // final byte: both are already consumed.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_text_is_returned_without_allocating() {
        assert!(matches!(for_layout("plain text"), Cow::Borrowed(_)));
        assert!(matches!(for_emission("plain text"), Cow::Borrowed(_)));
        assert!(
            matches!(for_layout("two\nlines"), Cow::Borrowed(_)),
            "a newline is not a reason to copy the string in the layout contract"
        );
    }

    #[test]
    fn screen_control_does_not_survive_either_contract() {
        let hostile = "safe\u{1b}[2J\u{1b}[HFORGED";

        assert_eq!(for_layout(hostile), "safeFORGED");
        assert_eq!(for_emission(hostile), "safeFORGED");
    }

    #[test]
    fn an_operating_system_command_is_removed_with_either_terminator() {
        assert_eq!(
            for_emission("a\u{1b}]0;window title\u{7}b"),
            "ab",
            "BEL-terminated"
        );
        assert_eq!(
            for_emission("a\u{1b}]52;c;cGFzdGU=\u{1b}\\b"),
            "ab",
            "ST-terminated"
        );
    }

    #[test]
    fn a_device_control_string_is_removed() {
        assert_eq!(for_emission("a\u{1b}Pq#0;2;0;0;0\u{1b}\\b"), "ab");
    }

    #[test]
    fn a_two_character_escape_is_removed() {
        assert_eq!(for_emission("a\u{1b}cb"), "ab", "full reset");
        assert_eq!(for_emission("a\u{1b}(Bb"), "ab", "charset selection");
        assert_eq!(for_emission("a\u{1b}7b"), "ab", "save cursor");
    }

    /// Output cut mid-escape by a bounded reader, or split across two stream
    /// chunks, must not leave the tail behind for the terminal.
    #[test]
    fn a_truncated_escape_leaves_nothing() {
        assert_eq!(for_emission("safe\u{1b}"), "safe");
        assert_eq!(for_emission("safe\u{1b}["), "safe");
        assert_eq!(for_emission("safe\u{1b}[2"), "safe");
        assert_eq!(for_emission("safe\u{1b}]0;titl"), "safe");
    }

    /// Two chunks reassembled: whichever half arrives, neither is a sequence
    /// the terminal acts on.
    #[test]
    fn an_escape_split_across_chunks_is_inert_in_both_halves() {
        let (head, tail) = "before\u{1b}[2Jafter".split_at(8);

        let rendered = format!("{}{}", for_emission(head), for_emission(tail));

        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        assert!(!rendered.contains("[2J"), "{rendered:?}");
    }

    #[test]
    fn c0_c1_and_delete_are_removed() {
        assert_eq!(for_emission("a\u{7}\u{8}\u{d}\u{7f}\u{9b}[2Jb"), "a[2Jb");
        assert_eq!(for_layout("a\u{7}b"), "ab");
    }

    #[test]
    fn the_layout_contract_keeps_newlines_and_the_wire_contract_does_not() {
        assert_eq!(for_layout("two\nlines"), "two\nlines");
        assert_eq!(for_emission("two\nlines"), "twolines");
    }

    #[test]
    fn program_status_from_content_cannot_reach_the_terminal() {
        for terminator in ["\x07", "\x1b\\"] {
            let input = format!("before\x1b]7501;state=done:app=pluto{terminator}after");
            assert_eq!(for_layout(&input), "beforeafter");
            assert_eq!(for_emission(&input), "beforeafter");
        }
    }

    #[test]
    fn a_tab_becomes_measurable_columns_for_layout_and_nothing_on_the_wire() {
        assert_eq!(for_layout("a\tb"), "a    b");
        assert_eq!(for_emission("a\tb"), "ab");
    }

    /// Sanitizing twice must not differ from sanitizing once: layout runs
    /// before the encoder, and the encoder runs on its output.
    #[test]
    fn both_contracts_are_idempotent() {
        for input in [
            "safe\u{1b}[2J\u{1b}[HFORGED",
            "a\tb\nc",
            "\u{1b}]0;t\u{7}",
            "plain",
        ] {
            let once = for_layout(input).into_owned();
            assert_eq!(for_layout(&once), once, "layout: {input:?}");
            let emitted = for_emission(input).into_owned();
            assert_eq!(for_emission(&emitted), emitted, "emission: {input:?}");
        }
    }

    /// Removal never widens a row.
    ///
    /// Equality would be the stronger claim and it is false: `width("\x1b[2J")`
    /// is three, because the parameters are ordinary printable characters as
    /// far as `unicode_width` is concerned, while the terminal draws none of
    /// them. That is precisely why layout sanitizes before it measures. What
    /// the encoder guarantees on top of that is only a floor — a row that
    /// skipped the layout contract comes out narrower than planned rather
    /// than overrunning the frame.
    #[test]
    fn removal_never_widens_a_row() {
        use unicode_width::UnicodeWidthStr;

        for input in [
            "safe\u{1b}[2J\u{1b}[HFORGED",
            "a\u{7}b",
            "\u{1b}]0;title\u{7}text",
            "wide 界 text",
        ] {
            assert!(
                UnicodeWidthStr::width(for_emission(input).as_ref())
                    <= UnicodeWidthStr::width(input),
                "{input:?}"
            );
        }
        assert_eq!(
            UnicodeWidthStr::width(for_emission("wide 界 text").as_ref()),
            UnicodeWidthStr::width("wide 界 text"),
            "ordinary text must measure identically"
        );
    }
}
