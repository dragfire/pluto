//! Values that may be secret, and where they come from.

use std::ffi::OsString;
use std::fmt;

use serde::Serialize;
use thiserror::Error;

use crate::credentials::SecretString;

const REFERENCE_START: &str = "${env:";

/// Where the value of an environment variable or a header comes from.
///
/// A source keeps what it was built as. Only the readers of configuration text
/// can make a reference, so text from another source, such as an ACP client, is
/// never expanded into one of the user's variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueSource {
    /// Used as it is, also if it reads `${env:VAR}`.
    Literal(SecretString),
    /// The value that this variable has when the server is connected.
    Env(EnvVarName),
    /// Text with such values in it.
    Template(ValueTemplate),
}

/// Text that names variables. Only the reader of a configured header makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueTemplate(Vec<Part>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(SecretString),
    Env(EnvVarName),
}

/// What a source stands for.
pub(super) struct Resolved {
    pub value: SecretString,
    /// The values of variables that are in it.
    pub inserted: Vec<SecretString>,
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

    fn read(
        &self,
        read_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<SecretString, ValueError> {
        read_env(self.as_str())
            .ok_or_else(|| ValueError::MissingEnv { var: self.clone() })?
            .into_string()
            .map(SecretString::from)
            // The rejected `OsString` is the value.
            .map_err(|_| ValueError::NotUnicode { var: self.clone() })
    }
}

impl fmt::Display for EnvVarName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl ValueSource {
    /// Variables this configured value reads, if any.
    pub fn referenced_variables(&self) -> Vec<&EnvVarName> {
        match self {
            Self::Literal(_) => Vec::new(),
            Self::Env(variable) => vec![variable],
            Self::Template(ValueTemplate(parts)) => parts
                .iter()
                .filter_map(|part| match part {
                    Part::Text(_) => None,
                    Part::Env(variable) => Some(variable),
                })
                .collect(),
        }
    }

    /// Whether part of the configured value is text from the file.
    pub fn has_written_text(&self) -> bool {
        match self {
            Self::Literal(_) => true,
            Self::Env(_) => false,
            Self::Template(ValueTemplate(parts)) => {
                parts.iter().any(|part| matches!(part, Part::Text(_)))
            }
        }
    }

    pub(super) fn fingerprint_input(&self) -> FingerprintValue<'_> {
        match self {
            Self::Literal(value) => FingerprintValue::Literal(value.expose()),
            Self::Env(variable) => FingerprintValue::Env(variable.as_str()),
            Self::Template(ValueTemplate(parts)) => FingerprintValue::Template(
                parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => TemplatePart::Text(text.expose()),
                        Part::Env(variable) => TemplatePart::Env(variable.as_str()),
                    })
                    .collect(),
            ),
        }
    }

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

    /// Reads the value of a header that the user wrote in a configuration file.
    /// Each `${env:VAR}` in it is a reference. `None` if a `${env:` begins none.
    pub(super) fn from_header_config(text: String) -> Option<Self> {
        if !text.contains(REFERENCE_START) {
            return Some(Self::Literal(text.into()));
        }
        let mut parts = Vec::new();
        let mut rest = text.as_str();
        while let Some((before, after)) = rest.split_once(REFERENCE_START) {
            let (name, after) = after.split_once('}')?;
            if !before.is_empty() {
                parts.push(Part::Text(before.into()));
            }
            parts.push(Part::Env(EnvVarName::parse(name)?));
            rest = after;
        }
        if !rest.is_empty() {
            parts.push(Part::Text(rest.into()));
        }
        Some(match parts.as_slice() {
            [Part::Env(var)] => Self::Env(var.clone()),
            _ => Self::Template(ValueTemplate(parts)),
        })
    }

    /// The text in it that is not the value of a variable.
    pub(super) fn written_text(&self) -> impl Iterator<Item = &str> {
        let (literal, parts) = match self {
            Self::Literal(value) => (Some(value), None),
            Self::Env(_) => (None, None),
            Self::Template(ValueTemplate(parts)) => (None, Some(parts)),
        };
        let between = parts.into_iter().flatten().filter_map(|part| match part {
            Part::Text(text) => Some(text),
            Part::Env(_) => None,
        });
        literal.into_iter().chain(between).map(SecretString::expose)
    }

    /// The value itself. `read_env` is [`std::env::var_os`], except in tests.
    pub fn resolve(
        &self,
        read_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<SecretString, ValueError> {
        self.resolve_parts(read_env).map(|resolved| resolved.value)
    }

    /// [`Self::resolve`], and what the variables put in. A value that comes from
    /// a variable is not read again.
    pub(super) fn resolve_parts(
        &self,
        read_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Resolved, ValueError> {
        match self {
            Self::Literal(value) => Ok(Resolved {
                value: value.clone(),
                inserted: Vec::new(),
            }),
            Self::Env(var) => {
                let value = var.read(read_env)?;
                Ok(Resolved {
                    inserted: vec![value.clone()],
                    value,
                })
            }
            Self::Template(ValueTemplate(parts)) => {
                let mut value = String::new();
                let mut inserted = Vec::new();
                for part in parts {
                    match part {
                        Part::Text(text) => value.push_str(text.expose()),
                        Part::Env(var) => {
                            let found = var.read(&read_env)?;
                            value.push_str(found.expose());
                            inserted.push(found);
                        }
                    }
                }
                Ok(Resolved {
                    value: value.into(),
                    inserted,
                })
            }
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FingerprintValue<'a> {
    Literal(&'a str),
    Env(&'a str),
    Template(Vec<TemplatePart<'a>>),
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TemplatePart<'a> {
    Text(&'a str),
    Env(&'a str),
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

    fn header(text: &str) -> ValueSource {
        ValueSource::from_header_config(text.into()).expect(text)
    }

    fn variables(name: &str) -> Option<OsString> {
        match name {
            "TOKEN" => Some(SENTINEL.into()),
            "USER_ID" => Some("7".into()),
            // Reads like a reference, and is a value.
            "NESTED" => Some("${env:TOKEN}".into()),
            _ => None,
        }
    }

    #[test]
    fn a_header_value_takes_each_variable_that_it_names() {
        for (text, value, inserted) in [
            ("Bearer ${env:TOKEN}", "Bearer SENTINEL-SECRET", 1),
            (
                "${env:USER_ID}:${env:TOKEN};v=1",
                "7:SENTINEL-SECRET;v=1",
                2,
            ),
            ("${env:USER_ID}${env:USER_ID}", "77", 2),
            ("a${env:USER_ID}}", "a7}", 1),
            ("${env:NESTED}", "${env:TOKEN}", 1),
            ("x ${env:NESTED} y", "x ${env:TOKEN} y", 1),
            (
                "$TOKEN ${TOKEN} ${ENV:TOKEN}",
                "$TOKEN ${TOKEN} ${ENV:TOKEN}",
                0,
            ),
            ("", "", 0),
        ] {
            let resolved = header(text).resolve_parts(variables).unwrap();
            assert_eq!(resolved.value.expose(), value, "{text}");
            assert_eq!(resolved.inserted.len(), inserted, "{text}");
        }
    }

    #[test]
    fn a_header_with_a_broken_reference_is_refused() {
        for text in [
            "${env:",
            "Bearer ${env:TOKEN",
            "${env:}",
            "${env:1A}",
            "${env:A-B}",
            "${env:A B}",
            "${env:${env:TOKEN}}",
            "${env:TOKEN} ${env:",
        ] {
            assert_eq!(ValueSource::from_header_config(text.into()), None, "{text}");
        }
    }

    #[test]
    fn a_missing_variable_among_text_is_named_alone() {
        let error = header("SENTINEL-SECRET ${env:ABSENT}")
            .resolve(variables)
            .unwrap_err();
        assert_eq!(
            format!("{error} {error:?}"),
            "the environment variable `ABSENT` is not set \
             MissingEnv { var: EnvVarName(\"ABSENT\") }"
        );
    }

    #[test]
    fn a_reference_resolves_and_a_literal_never_expands() {
        let reference = ValueSource::from_config("${env:TOKEN}".into());
        assert_eq!(reference.resolve(environment).unwrap().expose(), SENTINEL);

        // What a client of another program sends can only become a literal.
        for text in ["${env:TOKEN}", "Bearer ${env:TOKEN}", "${env:A}${env:B}"] {
            let literal = ValueSource::Literal(text.into());
            let resolved = literal
                .resolve_parts(|_| panic!("a literal reads no variable"))
                .unwrap();
            assert_eq!(resolved.value.expose(), text);
            assert!(resolved.inserted.is_empty());
        }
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
