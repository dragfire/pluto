use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};
use thiserror::Error;

/// What the exposed name of every namespaced tool starts with.
pub(crate) const NAMESPACE_PREFIX: &str = "mcp__";

/// Where a tool comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ToolOrigin {
    /// Compiled into Pluto.
    #[default]
    Native,
    /// A fixed helper that is available only when an agent can use an MCP tool.
    McpToolLoadingHelper,
    /// Supplied by the extension that owns this namespace.
    Namespace(NamespaceId),
}

/// Identifies one source of extension tools.
///
/// The grammar is `[A-Za-z0-9_-]{1,32}`. `__` is allowed inside, so
/// `github__admin` is a namespace of its own and unrelated to `github`.
///
/// Providers limit a tool name to 64 bytes of the same characters. An exposed
/// name is `mcp__<namespace>__<tool>`, so the longest namespace takes 39 bytes
/// with its separators and leaves 25 for the tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NamespaceId(String);

impl NamespaceId {
    pub const MAX_BYTES: usize = 32;

    pub(crate) fn for_client_name(name: &str) -> Self {
        if let Ok(namespace) = name.parse() {
            return namespace;
        }

        let mut normalized: String = name
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                    character
                } else {
                    '_'
                }
            })
            .take(20)
            .collect();
        if normalized.is_empty() {
            normalized.push_str("srv");
        }
        let digest = Sha256::digest(name.as_bytes());
        let digest = format!("{digest:x}");
        normalized.push('-');
        normalized.push_str(&digest[..8]);
        Self(normalized)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NamespaceIdError {
    #[error("a tool namespace cannot be empty")]
    Empty,
    #[error("a tool namespace may contain only ASCII letters, digits, `_`, and `-`, not {0:?}")]
    InvalidCharacter(char),
    #[error("a tool namespace is limited to {max} bytes, not {0}", max = NamespaceId::MAX_BYTES)]
    TooLong(usize),
}

impl FromStr for NamespaceId {
    type Err = NamespaceIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() {
            return Err(NamespaceIdError::Empty);
        }
        if let Some(invalid) = value
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
        {
            return Err(NamespaceIdError::InvalidCharacter(invalid));
        }
        if value.len() > Self::MAX_BYTES {
            return Err(NamespaceIdError::TooLong(value.len()));
        }
        Ok(Self(value.to_string()))
    }
}

impl fmt::Display for NamespaceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_accepts_its_grammar_up_to_its_length() {
        let longest = "n".repeat(32);
        for valid in ["github", "github__admin", "A-1_", "_", longest.as_str()] {
            assert_eq!(NamespaceId::from_str(valid).unwrap().to_string(), valid);
        }
        assert!(format!("mcp__{longest}__t").len() < 64);
    }

    #[test]
    fn a_namespace_outside_its_grammar_says_why() {
        for (invalid, expected) in [
            ("", NamespaceIdError::Empty),
            ("a b", NamespaceIdError::InvalidCharacter(' ')),
            ("a.b", NamespaceIdError::InvalidCharacter('.')),
            ("a*", NamespaceIdError::InvalidCharacter('*')),
            ("é", NamespaceIdError::InvalidCharacter('é')),
        ] {
            assert_eq!(NamespaceId::from_str(invalid), Err(expected), "{invalid}");
        }
        assert_eq!(
            NamespaceId::from_str("n".repeat(33).as_str()),
            Err(NamespaceIdError::TooLong(33))
        );
    }

    #[test]
    fn client_names_keep_valid_names_and_hash_normalized_names() {
        assert_eq!(NamespaceId::for_client_name("docs").as_str(), "docs");
        assert_eq!(
            NamespaceId::for_client_name("two names").as_str(),
            "two_names-88aa5d56"
        );
        assert_eq!(
            NamespaceId::for_client_name("two.names").as_str(),
            "two_names-f915d8e0"
        );
        assert_eq!(NamespaceId::for_client_name("🎨").as_str(), "_-dbb0dbc0");
        assert_eq!(NamespaceId::for_client_name("").as_str(), "srv-e3b0c442");
        let long_name = format!("{}{}", "x".repeat(24), "y".repeat(10));
        let digest = format!("{:x}", Sha256::digest(long_name.as_bytes()));
        assert_eq!(
            NamespaceId::for_client_name(&long_name).as_str(),
            format!("{}-{}", "x".repeat(20), &digest[..8])
        );
    }
}
