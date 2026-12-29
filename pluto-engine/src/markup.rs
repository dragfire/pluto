//! Escaping for file text placed inside the tags of a prompt or tool result.

use std::path::Path;

pub(crate) fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Text fit for an attribute or a list line: a file name may hold quotes and
/// newlines.
pub(crate) fn escape_attribute(text: &str) -> String {
    let escaped = escape_xml(text).replace('"', "&quot;");
    let mut out = String::with_capacity(escaped.len());
    for character in escaped.chars() {
        if character.is_control() {
            out.push_str(&format!("&#x{:X};", u32::from(character)));
        } else {
            out.push(character);
        }
    }
    out
}

pub(crate) fn escape_path(path: &Path) -> String {
    escape_attribute(&path.display().to_string())
}
