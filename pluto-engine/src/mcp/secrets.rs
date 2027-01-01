//! Keeps the values that a server was given out of the texts it sends back.

use std::fmt;

use crate::credentials::SecretString;

/// A shorter value is left as it is. Replacing one such as `1` or `true` would
/// make every message unreadable, and few secrets are that short.
const MIN_SECRET_BYTES: usize = 8;
const PLACEHOLDER: &str = "<redacted>";

/// The values of one server that may be secret.
///
/// Only a value that comes back unchanged is found, not one that the server
/// has encoded or cut.
#[derive(Default)]
pub(super) struct KnownSecrets(Vec<SecretString>);

impl fmt::Debug for KnownSecrets {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "KnownSecrets({})", self.0.len())
    }
}

impl KnownSecrets {
    pub fn new(values: impl IntoIterator<Item = SecretString>) -> Self {
        let mut known: Vec<SecretString> = Vec::new();
        for value in values {
            if value.expose().len() >= MIN_SECRET_BYTES && !known.contains(&value) {
                known.push(value);
            }
        }
        Self(known)
    }

    /// The text with a placeholder for each secret in it. It has to be whole:
    /// a secret that was cut is no longer found.
    pub fn hide(&self, text: &str) -> String {
        self.replaced(text.as_bytes(), 0)
    }

    /// [`Self::hide`] of the end of a longer text. The first bytes are replaced
    /// too, because they can be the rest of a secret.
    pub fn hide_in_tail(&self, tail: &[u8]) -> String {
        let longest = self.0.iter().map(|secret| secret.expose().len()).max();
        self.replaced(tail, longest.map_or(0, |bytes| bytes - 1))
    }

    fn replaced(&self, text: &[u8], mut hidden_until: usize) -> String {
        let mut shown = Vec::with_capacity(text.len());
        if hidden_until > 0 {
            shown.extend_from_slice(PLACEHOLDER.as_bytes());
        }
        for (at, byte) in text.iter().enumerate() {
            let found = self
                .0
                .iter()
                .map(|secret| secret.expose().as_bytes())
                .filter(|secret| text[at..].starts_with(secret))
                .map(<[u8]>::len)
                .max();
            if let Some(bytes) = found {
                if at >= hidden_until {
                    shown.extend_from_slice(PLACEHOLDER.as_bytes());
                }
                hidden_until = hidden_until.max(at + bytes);
            }
            if at >= hidden_until {
                shown.push(*byte);
            }
        }
        String::from_utf8_lossy(&shown).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(values: &[&str]) -> KnownSecrets {
        KnownSecrets::new(values.iter().map(|value| SecretString::from(*value)))
    }

    #[test]
    fn every_secret_is_replaced_wherever_it_is() {
        for (secrets, text, shown) in [
            (&["SECRET-1"][..], "SECRET-1", "<redacted>"),
            (&["SECRET-1"], "a SECRET-1 b", "a <redacted> b"),
            (&["SECRET-1"], "SECRET-1SECRET-1.", "<redacted><redacted>."),
            (
                &["SECRET-1", "SECRET-1-LONG"],
                "SECRET-1-LONG!",
                "<redacted>!",
            ),
            (
                &["SECRET-1-LONG", "SECRET-1"],
                "SECRET-1-LONG!",
                "<redacted>!",
            ),
            (
                &["SECRET-1-LONG", "CRET-1-L"],
                "SECRET-1-LONG!",
                "<redacted>!",
            ),
            // The two overlap in `-2-`.
            (
                &["AAAAAA-2-", "-2-BBBBBB"],
                "(AAAAAA-2-BBBBBB)",
                "(<redacted>)",
            ),
            (&["abcabcabc"], "abcabcabcabc.", "<redacted>."),
            (&["schlüssel"], "ü schlüssel ü", "ü <redacted> ü"),
            (&["SECRET-1"], "SECRET-", "SECRET-"),
            (&["SECRET-1"], "", ""),
            (&[], "SECRET-1", "SECRET-1"),
        ] {
            assert_eq!(known(secrets).hide(text), shown, "{secrets:?} in {text}");
        }
    }

    #[test]
    fn a_short_value_does_not_shred_a_message() {
        let secrets = known(&["1", "", "1234567", "12345678"]);
        assert_eq!(
            secrets.hide("error 1: 1234567 12345678"),
            "error 1: 1234567 <redacted>"
        );
    }

    #[test]
    fn the_rest_of_a_cut_secret_is_replaced_at_the_start_of_a_tail() {
        let secrets = known(&["SECRET-VALUE", "SECRET-1"]);
        for (tail, shown) in [
            ("ECRET-VALUE then more", "<redacted> then more"),
            ("E then SECRET-1 more", "<redacted> more"),
            ("0123456 SECRET-VALUE.", "<redacted>."),
            ("short", "<redacted>"),
        ] {
            assert_eq!(secrets.hide_in_tail(tail.as_bytes()), shown, "{tail}");
        }
        assert_eq!(known(&[]).hide_in_tail(b"\xffrest"), "\u{fffd}rest");
    }

    #[test]
    fn debug_output_holds_no_value() {
        assert_eq!(format!("{:?}", known(&["SECRET-1"])), "KnownSecrets(1)");
    }
}
