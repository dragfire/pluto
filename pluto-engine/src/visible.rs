//! Text from a model or a disk, written so that a user can trust what they see.
//!
//! Two different strings never come out the same, and nothing in the result can
//! move the cursor, reorder what is around it, or be invisible.

use std::path::Path;

use crate::tools::canonicalize_json_keys;

/// Each character that is not shown as itself becomes an escape like
/// `\u{202e}`, and a backslash becomes two.
pub fn visible_text(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    push_visible(&mut shown, text);
    shown
}

/// [`visible_text`] of at most `max_bytes`. Text that does not fit ends in `…`,
/// so two long texts can come out the same.
pub(crate) fn visible_excerpt(text: &str, max_bytes: usize) -> String {
    const CUT: &str = "…";

    // Nothing is shown in fewer bytes than it has.
    let read = &text[..text.floor_char_boundary(max_bytes)];
    let mut shown = visible_text(read);
    if read.len() < text.len() || shown.len() > max_bytes {
        shown.truncate(shown.floor_char_boundary(max_bytes.saturating_sub(CUT.len())));
        shown.push_str(CUT);
    }
    shown
}

/// [`visible_text`] of a path as a model wrote it, in quotes if it holds a
/// space or a quote.
pub fn visible_argument(text: &str) -> String {
    quoted(visible_text(text))
}

/// [`visible_argument`] of a path on disk. Bytes that are not UTF-8 become
/// `\xff`.
pub fn visible_path(path: &Path) -> String {
    let mut shown = String::new();
    for chunk in path.as_os_str().as_encoded_bytes().utf8_chunks() {
        push_visible(&mut shown, chunk.valid());
        for byte in chunk.invalid() {
            shown.push_str(&format!("\\x{byte:02x}"));
        }
    }
    quoted(shown)
}

/// JSON over several lines with sorted keys, in which every character that is
/// not shown as itself is a JSON escape.
pub fn visible_json(value: &serde_json::Value) -> String {
    let text = format!("{:#}", canonicalize_json_keys(value));
    let mut shown = String::with_capacity(text.len());
    for character in text.chars() {
        // JSON leaves a line break only between two values.
        if character == '\n' || is_shown_as_itself(character) {
            shown.push(character);
            continue;
        }
        for unit in character.encode_utf16(&mut [0; 2]) {
            shown.push_str(&format!("\\u{unit:04x}"));
        }
    }
    shown
}

/// The characters of `text` outside ASCII, once each. Any of them could be
/// mistaken for another.
pub fn non_ascii_characters(text: &str) -> Vec<char> {
    let mut found = Vec::new();
    for character in text.chars().filter(|character| !character.is_ascii()) {
        if !found.contains(&character) {
            found.push(character);
        }
    }
    found
}

fn quoted(shown: String) -> String {
    if shown.contains([' ', '"']) {
        format!("\"{}\"", shown.replace('"', "\\\""))
    } else {
        shown
    }
}

fn push_visible(shown: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '\\' => shown.push_str("\\\\"),
            // How many there are in a row is easy to miss.
            ' ' if shown.ends_with(' ') => shown.push_str("\\u{20}"),
            _ if is_shown_as_itself(character) => shown.push(character),
            _ if matches!(character, '\n' | '\r' | '\t') => {
                shown.extend(character.escape_default());
            }
            _ => shown.extend(character.escape_unicode()),
        }
    }
}

fn is_shown_as_itself(character: char) -> bool {
    if character.is_ascii() {
        return !character.is_ascii_control();
    }
    // `escape_debug` escapes control, format, unassigned, and private
    // characters, spaces, and combining marks.
    character.escape_debug().len() == 1 && !is_blank(character) && !reads_right_to_left(character)
}

/// Drawn as nothing, though classed as a letter or a symbol.
fn is_blank(character: char) -> bool {
    matches!(
        character,
        '\u{115f}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}'
    )
}

/// In a script that some terminals and editors draw from right to left, which
/// also moves the `/` and the names beside it.
fn reads_right_to_left(character: char) -> bool {
    matches!(
        character,
        '\u{0590}'..='\u{08ff}'
            | '\u{fb1d}'..='\u{fdff}'
            | '\u{fe70}'..='\u{feff}'
            | '\u{10800}'..='\u{10fff}'
            | '\u{1e800}'..='\u{1efff}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISLEADING: &[(&str, &str)] = &[
        ("a\nb\tc\rd", "a\\nb\\tc\\rd"),
        ("\u{1b}[2J\u{7}\u{0}", "\\u{1b}[2J\\u{7}\\u{0}"),
        ("\u{7f}\u{9b}31m", "\\u{7f}\\u{9b}31m"),
        // Bidirectional overrides, isolates, and marks.
        ("a\u{202e}txt.exe\u{202c}", "a\\u{202e}txt.exe\\u{202c}"),
        (
            "\u{2066}\u{2069}\u{200e}\u{200f}\u{61c}",
            "\\u{2066}\\u{2069}\\u{200e}\\u{200f}\\u{61c}",
        ),
        // Zero-width and other invisible characters.
        (
            "a\u{200b}b\u{200d}\u{feff}\u{ad}\u{2060}",
            "a\\u{200b}b\\u{200d}\\u{feff}\\u{ad}\\u{2060}",
        ),
        (
            "\u{115f}\u{1160}\u{3164}\u{ffa0}\u{2800}",
            "\\u{115f}\\u{1160}\\u{3164}\\u{ffa0}\\u{2800}",
        ),
        (
            "\u{fe0f}\u{e0100}\u{e0041}",
            "\\u{fe0f}\\u{e0100}\\u{e0041}",
        ),
        // Spaces and line breaks that are not ASCII.
        (
            "\u{a0}\u{2003}\u{3000}\u{2028}\u{2029}\u{85}",
            "\\u{a0}\\u{2003}\\u{3000}\\u{2028}\\u{2029}\\u{85}",
        ),
        // The same name in two forms.
        ("e\u{301}", "e\\u{301}"),
        ("\u{e000}\u{fdd0}", "\\u{e000}\\u{fdd0}"),
        ("a/\u{5d0}/\u{627}/b", "a/\\u{5d0}/\\u{627}/b"),
    ];

    #[test]
    fn ordinary_names_are_shown_as_they_are() {
        for name in [
            "/etc/hosts",
            "/data/名前/café/Привет/αβγ.md",
            "~!@#$%^&*()[]{};:,.<>?|`'+=_-",
        ] {
            assert_eq!(visible_text(name), name);
            assert_eq!(visible_argument(name), name);
            assert_eq!(visible_path(Path::new(name)), name);
        }
    }

    #[test]
    fn nothing_that_could_mislead_is_shown_as_itself() {
        for (text, shown) in MISLEADING {
            assert_eq!(visible_text(text), *shown);
        }
    }

    #[test]
    fn different_texts_never_look_the_same() {
        assert_ne!(visible_text("\\u{202e}"), visible_text("\u{202e}"));
        assert_ne!(visible_text("\\n"), visible_text("\n"));
        assert_eq!(visible_text("a\\nb"), "a\\\\nb");
        assert_eq!(visible_text("a  b   c"), "a \\u{20}b \\u{20} c");
        for (name, shown) in [
            ("/a b", "\"/a b\""),
            ("/a ", "\"/a \""),
            ("/\"a\"", "\"/\\\"a\\\"\""),
        ] {
            assert_eq!(visible_argument(name), shown);
            assert_eq!(visible_path(Path::new(name)), shown);
        }
    }

    #[test]
    fn an_excerpt_is_visible_and_never_longer_than_its_limit() {
        assert_eq!(visible_excerpt("abcdef", 6), "abcdef");
        assert_eq!(visible_excerpt("abcdefg", 6), "abc…");
        assert_eq!(visible_excerpt("", 6), "");
        // Fits as it is, but not once it is shown.
        assert_eq!(visible_excerpt("a\u{202e}b", 6), "a\\u…");
        for text in ["é".repeat(50), "\n".repeat(50), "a\u{0}".repeat(50)] {
            for limit in 3..40 {
                let shown = visible_excerpt(&text, limit);
                assert!(shown.len() <= limit, "{limit}: {shown}");
                assert!(shown.ends_with('…'), "{limit}: {shown}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bytes_that_are_not_text_stay_distinct() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let shown = |bytes: &[u8]| visible_path(Path::new(OsStr::from_bytes(bytes)));
        assert_eq!(shown(b"/a/\xff\xfe.txt"), "/a/\\xff\\xfe.txt");
        assert_ne!(shown(b"\xff"), shown(b"\xfe"));
        assert_ne!(shown(b"\xff"), shown(b"\\xff"));
    }

    #[test]
    fn json_has_sorted_keys_and_is_still_the_same_json() {
        for (text, _) in MISLEADING {
            let value = serde_json::json!({"z": text, "a": {"d": [1, text], "b": null}, *text: 1});
            let shown = visible_json(&value);

            let keys: Vec<_> = ["\"a\"", "\"b\"", "\"d\"", "\"z\""]
                .map(|key| shown.find(key).unwrap())
                .to_vec();
            assert!(keys.is_sorted(), "{shown}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&shown).unwrap(),
                value
            );
            let hidden = shown
                .chars()
                .find(|character| *character != '\n' && !is_shown_as_itself(*character));
            assert_eq!(hidden, None, "{shown}");
        }
        assert_eq!(
            visible_json(&serde_json::json!({"b": "é\u{202e}😀\u{e0041}", "a": "x\ny"})),
            "{\n  \"a\": \"x\\ny\",\n  \"b\": \"é\\u202e😀\\udb40\\udc41\"\n}"
        );
    }

    #[test]
    fn each_character_outside_ascii_is_named_once() {
        assert_eq!(non_ascii_characters("/аpple/а/é.txt"), ['а', 'é']);
        assert!(non_ascii_characters("/plain \\u{e9}").is_empty());
    }
}
