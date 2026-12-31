//! Values that may be secret, and where they come from.

use std::ffi::OsString;
use std::fmt;

use thiserror::Error;

use crate::credentials::SecretString;

const REFERENCE_START: &str = "${env:";

/// Where the value of an environment variable or a header comes from.
///
/// A source keeps what it was built as. Only [`Self::from_config`] can make a
/// reference, so text from another source, such as an ACP client, is never
/// expanded into one of the user's variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueSource {
    /// Used as it is, also if it reads `${env:VAR}`.
    Literal(SecretString),
    /// The value that this variable has when the server is connected.
    Env(EnvVarName),
}

/// `[A-Za-z_][A-Za-z0-9_]*`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EnvVarName(String);

/// Names the variable, never its value.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValueError {
    #[error("the environment variable `{var}` is not set")]
    MissingEnv { var: EnvVarName },
    #[error("the environment variable `{var}` is not valid UTF-8")]
    NotUnicode { var: EnvVarName },
}

impl EnvVarName {
    fn parse(name: &str) -> Option<Self> {
        let valid = !name.starts_with(|c: char| c.is_ascii_digit())
            && !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        valid.then(|| Self(name.to_string()))
    }

    /// Every variable that `text` names as `${env:VAR}`, also inside other
    /// text, where the name is not a reference that gets resolved.
    pub(super) fn named_in(text: &str) -> impl Iterator<Item = Self> {
        text.split(REFERENCE_START)
            .skip(1)
            .filter_map(|rest| Self::parse(rest.split_once('}')?.0))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EnvVarName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl ValueSource {
    /// Reads a value that the user wrote in a configuration file. It is a
    /// reference only if the whole text is `${env:VAR}`.
    pub fn from_config(text: String) -> Self {
        let reference = text
            .strip_prefix(REFERENCE_START)
            .and_then(|rest| rest.strip_suffix('}'))
            .and_then(EnvVarName::parse);
        match reference {
            Some(var) => Self::Env(var),
            None => Self::Literal(text.into()),
        }
    }

    /// The value itself. `read_env` is [`std::env::var_os`], except in tests.
    pub fn resolve(
        &self,
        read_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<SecretString, ValueError> {
        match self {
            Self::Literal(value) => Ok(value.clone()),
            Self::Env(var) => read_env(var.as_str())
                .ok_or_else(|| ValueError::MissingEnv { var: var.clone() })?
                .into_string()
                .map(SecretString::from)
                // The rejected `OsString` is the value.
                .map_err(|_| ValueError::NotUnicode { var: var.clone() }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "SENTINEL-SECRET";

    fn environment(name: &str) -> Option<OsString> {
        (name == "TOKEN").then(|| SENTINEL.into())
    }

    #[test]
    fn only_a_whole_reference_is_a_reference() {
        for (text, var) in [
            ("${env:TOKEN}", "TOKEN"),
            ("${env:_a1}", "_a1"),
            ("${env:x}", "x"),
        ] {
            assert_eq!(
                ValueSource::from_config(text.into()),
                ValueSource::Env(EnvVarName(var.into())),
                "{text}"
            );
        }
        for text in [
            "",
            "TOKEN",
            "$TOKEN",
            "${TOKEN}",
            "${env:}",
            "${env:1A}",
            "${env:A-B}",
            "${env:A B}",
            "${env:É}",
            "${env:A}}",
            "${env:${env:A}}",
            "${ENV:A}",
            " ${env:A}",
            "${env:A} ",
            "${env:A}\n",
            "Bearer ${env:TOKEN}",
            "${env:TOKEN}${env:TOKEN}",
        ] {
            assert_eq!(
                ValueSource::from_config(text.into()),
                ValueSource::Literal(text.into()),
                "{text}"
            );
        }
    }

    #[test]
    fn a_name_is_found_also_where_it_is_no_reference() {
        for (text, names) in [
            ("${env:TOKEN}", &["TOKEN"][..]),
            ("Bearer ${env:TOKEN}", &["TOKEN"]),
            ("${env:A}:${env:B} ${env:_c}", &["A", "B", "_c"]),
            ("${env:${env:A}}", &["A"]),
            ("${env:A", &[]),
            ("${env:}${env:1A}${env:A-B}", &[]),
            ("TOKEN $TOKEN ${TOKEN}", &[]),
        ] {
            let found: Vec<_> = EnvVarName::named_in(text).collect();
            let found: Vec<_> = found.iter().map(EnvVarName::as_str).collect();
            assert_eq!(found, names, "{text}");
        }
    }

    #[test]
    fn a_reference_resolves_and_a_literal_never_expands() {
        let reference = ValueSource::from_config("${env:TOKEN}".into());
        assert_eq!(reference.resolve(environment).unwrap().expose(), SENTINEL);

        let literal = ValueSource::Literal("${env:TOKEN}".into());
        let resolved = literal
            .resolve(|_| panic!("a literal reads no variable"))
            .unwrap();
        assert_eq!(resolved.expose(), "${env:TOKEN}");
    }

    #[test]
    fn an_unusable_variable_is_named_without_its_value() {
        let missing = ValueSource::from_config("${env:ABSENT}".into())
            .resolve(environment)
            .unwrap_err();
        assert_eq!(
            missing.to_string(),
            "the environment variable `ABSENT` is not set"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_value_that_is_not_text_does_not_reach_the_error() {
        use std::os::unix::ffi::OsStringExt;

        let bytes = [SENTINEL.as_bytes(), b"\xff"].concat();
        let error = ValueSource::from_config("${env:TOKEN}".into())
            .resolve(|_| Some(OsString::from_vec(bytes.clone())))
            .unwrap_err();
        let shown = format!("{error} {error:?}");
        assert!(shown.contains("TOKEN"), "{shown}");
        assert!(!shown.contains(SENTINEL), "{shown}");
    }

    #[test]
    fn a_literal_is_not_in_debug_output() {
        let shown = format!("{:?}", ValueSource::from_config(SENTINEL.into()));
        assert!(!shown.contains(SENTINEL), "{shown}");
    }
}
