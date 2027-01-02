//! The entries of a `tools = [...]` list.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use thiserror::Error;

use crate::tools::{NAMESPACE_PREFIX, NamespaceId, NamespaceIdError, ToolOrigin};

const NAMESPACE_WILDCARD_SUFFIX: &str = "__*";

/// One parsed entry of a tool list. [`fmt::Display`] writes it as authored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPattern {
    /// The tool exposed under this name, whatever its origin.
    Exact(ExactToolName),
    /// Every tool of one namespace, written `mcp__<namespace>__*`.
    NamespaceAll { namespace: NamespaceId },
}

/// A tool name with no `*` in it, so it cannot be written out and read back as
/// a wildcard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactToolName(Cow<'static, str>);

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolFilterError {
    #[error(
        "tool pattern `{pattern}` is not supported: `*` may only be used as `mcp__<namespace>__*`"
    )]
    UnsupportedWildcard { pattern: String },
    #[error("tool pattern `{pattern}` is invalid: {reason}")]
    InvalidNamespace {
        pattern: String,
        reason: NamespaceIdError,
    },
}

impl ExactToolName {
    /// Call this only in a `const`, where a name with a `*` fails to compile.
    pub(super) const fn literal(name: &'static str) -> Self {
        let bytes = name.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            assert!(
                bytes[index] != b'*',
                "an exact tool name cannot contain `*`"
            );
            index += 1;
        }
        Self(Cow::Borrowed(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ExactToolName {
    type Err = ToolFilterError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if name.contains('*') {
            return Err(ToolFilterError::UnsupportedWildcard {
                pattern: name.to_string(),
            });
        }
        Ok(Self(Cow::Owned(name.to_string())))
    }
}

impl FromStr for ToolPattern {
    type Err = ToolFilterError;

    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        let Some(namespace) = pattern
            .strip_prefix(NAMESPACE_PREFIX)
            .and_then(|rest| rest.strip_suffix(NAMESPACE_WILDCARD_SUFFIX))
        else {
            return ExactToolName::from_str(pattern).map(Self::Exact);
        };
        NamespaceId::from_str(namespace)
            .map(|namespace| Self::NamespaceAll { namespace })
            .map_err(|reason| ToolFilterError::InvalidNamespace {
                pattern: pattern.to_string(),
                reason,
            })
    }
}

impl fmt::Display for ToolPattern {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(name) => formatter.write_str(name.as_str()),
            Self::NamespaceAll { namespace } => write!(
                formatter,
                "{NAMESPACE_PREFIX}{namespace}{NAMESPACE_WILDCARD_SUFFIX}"
            ),
        }
    }
}

impl ToolPattern {
    pub(super) fn matches(&self, name: &str, origin: &ToolOrigin) -> bool {
        match self {
            Self::Exact(exact) => exact.as_str() == name,
            Self::NamespaceAll { namespace } => match origin {
                ToolOrigin::Namespace(owner) => owner == namespace,
                ToolOrigin::Native | ToolOrigin::McpToolLoadingHelper => false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn namespace(id: &str) -> NamespaceId {
        NamespaceId::from_str(id).unwrap()
    }

    #[test]
    fn a_namespace_wildcard_keeps_the_underscores_of_its_namespace() {
        for (pattern, id) in [
            ("mcp__github__*", "github"),
            ("mcp__github__admin__*", "github__admin"),
            ("mcp___a___*", "_a_"),
            ("mcp_____*", "_"),
        ] {
            assert_eq!(
                ToolPattern::from_str(pattern),
                Ok(ToolPattern::NamespaceAll {
                    namespace: namespace(id)
                }),
                "{pattern}"
            );
        }
    }

    #[test]
    fn a_name_without_a_star_is_exact_even_when_it_looks_namespaced() {
        for name in ["read_file", "", "mcp__github__echo", "mcp__github__"] {
            let Ok(ToolPattern::Exact(exact)) = ToolPattern::from_str(name) else {
                panic!("{name} is not exact");
            };
            assert_eq!(exact.as_str(), name);
        }
    }

    #[test]
    fn any_other_star_is_an_error_that_quotes_the_pattern() {
        for pattern in [
            "*",
            "**",
            "read_*",
            "mcp__*",
            "mcp__a*",
            "mcp__a_*",
            "mcp__a__b*",
            "mcp__a__*b",
            "mcp__*__echo",
            "mcp__a__**",
            "MCP__a__*",
            "xmcp__a__*",
            " mcp__a__*",
            "mcp__a__* ",
            "a__*",
        ] {
            let error = ToolPattern::from_str(pattern).unwrap_err();
            assert_eq!(
                error,
                ToolFilterError::UnsupportedWildcard {
                    pattern: pattern.to_string()
                }
            );
            assert!(error.to_string().contains(pattern), "{error}");
        }
    }

    #[test]
    fn a_wildcard_with_a_bad_namespace_says_what_is_wrong_with_it() {
        let overlong = format!("mcp__{}__*", "n".repeat(33));
        for (pattern, reason) in [
            ("mcp____*", NamespaceIdError::Empty),
            ("mcp__a__*__*", NamespaceIdError::InvalidCharacter('*')),
            ("mcp__*__*", NamespaceIdError::InvalidCharacter('*')),
            ("mcp__a b__*", NamespaceIdError::InvalidCharacter(' ')),
            (overlong.as_str(), NamespaceIdError::TooLong(33)),
        ] {
            let error = ToolPattern::from_str(pattern).unwrap_err();
            assert_eq!(
                error,
                ToolFilterError::InvalidNamespace {
                    pattern: pattern.to_string(),
                    reason: reason.clone(),
                }
            );
            let message = error.to_string();
            assert!(message.contains(pattern), "{message}");
            assert!(message.contains(&reason.to_string()), "{message}");
        }
        assert!(ToolPattern::from_str(format!("mcp__{}__*", "n".repeat(32)).as_str()).is_ok());
    }
}
