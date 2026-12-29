//! The `---` block of a `SKILL.md`. Unknown keys are skipped without being
//! expanded, and known ones are type-checked without building a YAML tree.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::{MAX_DESCRIPTION_BYTES, MAX_FRONTMATTER_BYTES, SkillFailureKind, SkillName};

#[derive(Debug)]
pub(super) enum Parsed {
    /// The author reserves the skill for a person to start. Its name, if it has
    /// a usable one, is still taken.
    Hidden(Option<SkillName>),
    Skill {
        name: SkillName,
        description: String,
        body: String,
        /// The line of the file, counted from 1, on which `body` starts.
        body_line: usize,
    },
}

/// `directory_name` names a skill that does not name itself.
pub(super) fn parse(text: &str, directory_name: Option<&str>) -> Result<Parsed, SkillFailureKind> {
    let (yaml, body) = split(text)?;
    if yaml.len() > MAX_FRONTMATTER_BYTES {
        return Err(SkillFailureKind::FrontmatterTooLarge {
            limit: MAX_FRONTMATTER_BYTES,
        });
    }
    // The parser's message can quote the file, so only its position is kept.
    let header: Header =
        yaml_serde::from_str(yaml).map_err(|error| SkillFailureKind::InvalidYaml {
            // The block starts on the file's second line.
            line: error.location().map(|location| location.line() + 1),
        })?;

    let hidden = match header.disable_model_invocation {
        None => false,
        Some(Scalar::Flag(flag)) => flag,
        Some(Scalar::Text(_) | Scalar::Other) => {
            return Err(SkillFailureKind::WrongType {
                key: "disable-model-invocation",
            });
        }
    };
    let name = text_of("name", header.name).and_then(|declared| {
        let name = declared.as_deref().or(directory_name).unwrap_or_default();
        Ok(name.parse::<SkillName>()?)
    });
    if hidden {
        return Ok(Parsed::Hidden(name.ok()));
    }
    let name = name?;
    if header.allowed_tools.is_some_and(|tools| !tools.0) {
        return Err(SkillFailureKind::WrongType {
            key: "allowed-tools",
        });
    }
    let description = text_of("description", header.description)?.unwrap_or_default();
    let description = description.trim();
    if description.is_empty() {
        return Err(SkillFailureKind::MissingDescription);
    }
    if description.len() > MAX_DESCRIPTION_BYTES {
        return Err(SkillFailureKind::DescriptionTooLong {
            limit: MAX_DESCRIPTION_BYTES,
        });
    }
    // `body` is a suffix of `text`, so this is where its first shown byte is.
    let body_start = text.len() - body.trim_start().len();
    let body = body.trim();
    if body.is_empty() {
        return Err(SkillFailureKind::EmptyBody);
    }
    Ok(Parsed::Skill {
        name,
        description: description.to_string(),
        body: body.to_string(),
        body_line: text[..body_start].matches('\n').count() + 1,
    })
}

/// The YAML between the two `---` lines, and everything after them.
fn split(text: &str) -> Result<(&str, &str), SkillFailureKind> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let is_fence = |line: &str| line.trim_end() == "---";
    let mut lines = text.split_inclusive('\n');
    let opening = lines
        .next()
        .filter(|line| is_fence(line))
        .ok_or(SkillFailureKind::NoFrontmatter)?;
    let start = opening.len();
    let mut end = start;
    for line in lines {
        if is_fence(line) {
            return Ok((&text[start..end], &text[end + line.len()..]));
        }
        end += line.len();
    }
    Err(SkillFailureKind::UnterminatedFrontmatter)
}

fn text_of(key: &'static str, value: Option<Scalar>) -> Result<Option<String>, SkillFailureKind> {
    match value {
        None => Ok(None),
        Some(Scalar::Text(text)) => Ok(Some(text)),
        Some(Scalar::Flag(_) | Scalar::Other) => Err(SkillFailureKind::WrongType { key }),
    }
}

/// The known keys. A null value reads as an absent key.
#[derive(Default)]
struct Header {
    name: Option<Scalar>,
    description: Option<Scalar>,
    allowed_tools: Option<ToolList>,
    disable_model_invocation: Option<Scalar>,
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "kebab-case")]
enum Key {
    Name,
    Description,
    AllowedTools,
    DisableModelInvocation,
    #[serde(other)]
    Unknown,
}

impl<'de> Deserialize<'de> for Header {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HeaderVisitor;

        impl<'de> Visitor<'de> for HeaderVisitor {
            type Value = Header;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a mapping")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Header, A::Error> {
                fn set<'de, T: Deserialize<'de>, A: MapAccess<'de>>(
                    slot: &mut Option<Option<T>>,
                    map: &mut A,
                ) -> Result<(), A::Error> {
                    if slot.replace(map.next_value()?).is_some() {
                        return Err(de::Error::custom("duplicate key"));
                    }
                    Ok(())
                }

                let (mut name, mut description, mut tools, mut hidden) = (None, None, None, None);
                while let Some(key) = map.next_key()? {
                    match key {
                        Key::Name => set(&mut name, &mut map)?,
                        Key::Description => set(&mut description, &mut map)?,
                        Key::AllowedTools => set(&mut tools, &mut map)?,
                        Key::DisableModelInvocation => set(&mut hidden, &mut map)?,
                        Key::Unknown => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(Header {
                    name: name.flatten(),
                    description: description.flatten(),
                    allowed_tools: tools.flatten(),
                    disable_model_invocation: hidden.flatten(),
                })
            }
        }

        deserializer.deserialize_map(HeaderVisitor)
    }
}

enum Scalar {
    Text(String),
    Flag(bool),
    Other,
}

/// Visits any YAML value, keeping `$string` or `$boolean` of the scalar ones and
/// draining collections into `$sequence`.
macro_rules! any_value {
    ($target:ty, $string:expr, $boolean:expr, $other:expr, $sequence:expr) => {
        impl<'de> Deserialize<'de> for $target {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct AnyVisitor;

                impl<'de> Visitor<'de> for AnyVisitor {
                    type Value = $target;

                    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                        f.write_str("a value")
                    }

                    fn visit_str<E>(self, value: &str) -> Result<$target, E> {
                        Ok($string(value))
                    }

                    fn visit_bool<E>(self, value: bool) -> Result<$target, E> {
                        Ok($boolean(value))
                    }

                    fn visit_i64<E>(self, _: i64) -> Result<$target, E> {
                        Ok($other)
                    }

                    fn visit_u64<E>(self, _: u64) -> Result<$target, E> {
                        Ok($other)
                    }

                    fn visit_i128<E>(self, _: i128) -> Result<$target, E> {
                        Ok($other)
                    }

                    fn visit_u128<E>(self, _: u128) -> Result<$target, E> {
                        Ok($other)
                    }

                    fn visit_f64<E>(self, _: f64) -> Result<$target, E> {
                        Ok($other)
                    }

                    fn visit_unit<E>(self) -> Result<$target, E> {
                        Ok($other)
                    }

                    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<$target, A::Error> {
                        $sequence(seq)
                    }

                    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<$target, A::Error> {
                        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                        Ok($other)
                    }
                }

                deserializer.deserialize_any(AnyVisitor)
            }
        }
    };
}

fn drain<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

any_value!(
    Scalar,
    |value: &str| Scalar::Text(value.to_string()),
    Scalar::Flag,
    Scalar::Other,
    |seq| drain(seq).map(|()| Scalar::Other)
);

/// Whether one `allowed-tools` item is a string.
struct IsText(bool);

any_value!(
    IsText,
    |_| IsText(true),
    |_| IsText(false),
    IsText(false),
    |seq| drain(seq).map(|()| IsText(false))
);

/// Whether `allowed-tools` is a string or a list of them. Nothing is kept: the
/// key grants nothing.
struct ToolList(bool);

any_value!(
    ToolList,
    |_| ToolList(true),
    |_| ToolList(false),
    ToolList(false),
    |mut seq: A| {
        let mut all_text = true;
        while let Some(item) = seq.next_element::<IsText>()? {
            all_text &= item.0;
        }
        Ok(ToolList(all_text))
    }
);
