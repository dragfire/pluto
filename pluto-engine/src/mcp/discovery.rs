//! What is kept of the tools that a server lists.

use std::collections::{BTreeSet, HashSet};
use std::fmt;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::secrets::KnownSecrets;
use super::{McpError, McpServerConfig, McpToolError, McpToolFailure, SchemaError};
use crate::tools::NamespaceId;

const MAX_PAGES: usize = 100;
/// Counts every listed tool, also one that is not kept.
const MAX_TOOLS: usize = 10_000;
const MAX_WIRE_NAME_BYTES: usize = 256;
const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
/// For the names, descriptions, and schemas of one server together. Every
/// request to a model repeats them, and this is already more than most context
/// windows hold.
const MAX_DEFINITION_BYTES: usize = 1024 * 1024;

/// A tool that a server offers, within the limits and with a schema that model
/// providers accept.
#[derive(Clone, PartialEq)]
pub struct McpToolSpec {
    wire_name: String,
    description: String,
    input_schema: Value,
}

/// Without the long texts of the server, which can quote a secret it was given.
impl fmt::Debug for McpToolSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpToolSpec")
            .field("wire_name", &self.wire_name)
            .finish_non_exhaustive()
    }
}

impl McpToolSpec {
    /// The name as the server spells it. It can hold any character.
    pub fn wire_name(&self) -> &str {
        &self.wire_name
    }

    /// Written by the server, for the model. It can hold characters that change
    /// how the text around it looks.
    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn input_schema(&self) -> &Value {
        &self.input_schema
    }

    #[cfg(test)]
    pub(crate) fn named(wire_name: &str, description: &str) -> Self {
        Self {
            wire_name: wire_name.into(),
            description: description.into(),
            input_schema: serde_json::json!({ "type": "object", "properties": {} }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_schema(self, input_schema: serde_json::Value) -> Self {
        Self {
            input_schema,
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolList {
    /// In the order of the server.
    pub tools: Vec<McpToolSpec>,
    pub failures: Vec<McpToolFailure>,
    /// Set if the server may offer tools that are in neither list.
    pub partial: Option<PartialList>,
}

/// Why reading a tool list ended early.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PartialList {
    #[error("the list has more than {max} pages")]
    TooManyPages { max: usize },
    #[error("the list has more than {max} tools")]
    TooManyTools { max: usize },
    #[error("the tool definitions take more than {max_bytes} bytes together")]
    TooLarge { max_bytes: usize },
    #[error("the server lists the same page again")]
    RepeatedCursor,
    #[error("the next page could not be read: {0}")]
    Interrupted(McpError),
}

/// One entry of a page as the adapter read it.
pub(super) struct OfferedTool {
    pub name: String,
    /// `None` if the entry is not a tool definition.
    pub definition: Option<OfferedDefinition>,
}

pub(super) struct OfferedDefinition {
    pub description: Option<String>,
    pub input_schema: Value,
}

/// Reads a list page by page and stops at the first limit.
pub(super) struct ToolCollector<'a> {
    server: &'a NamespaceId,
    secrets: &'a KnownSecrets,
    enabled: Option<&'a BTreeSet<String>>,
    not_offered: BTreeSet<&'a str>,
    list: McpToolList,
    pages: usize,
    offered: usize,
    definition_bytes: usize,
    /// Digests, because a cursor can be as long as a whole message.
    cursors: HashSet<[u8; 32]>,
}

impl<'a> ToolCollector<'a> {
    pub fn new(server: &'a McpServerConfig, secrets: &'a KnownSecrets) -> Self {
        let enabled = server.enabled_tools();
        Self {
            server: server.key(),
            secrets,
            enabled,
            not_offered: enabled.into_iter().flatten().map(String::as_str).collect(),
            list: McpToolList {
                tools: Vec::new(),
                failures: Vec::new(),
                partial: None,
            },
            pages: 0,
            offered: 0,
            definition_bytes: 0,
            cursors: HashSet::new(),
        }
    }

    /// Returns the cursor of the next page to request, if there is one.
    pub fn add_page(
        &mut self,
        tools: impl IntoIterator<Item = OfferedTool>,
        next_cursor: Option<String>,
    ) -> Option<String> {
        self.pages += 1;
        for tool in tools {
            if self.offered == MAX_TOOLS {
                return self.stop(PartialList::TooManyTools { max: MAX_TOOLS });
            }
            self.offered += 1;
            self.not_offered.remove(tool.name.as_str());
            if self
                .enabled
                .is_some_and(|enabled| !enabled.contains(&tool.name))
            {
                continue;
            }
            match checked_spec(tool.name, tool.definition) {
                Ok((spec, bytes)) => {
                    if self.definition_bytes + bytes > MAX_DEFINITION_BYTES {
                        return self.stop(PartialList::TooLarge {
                            max_bytes: MAX_DEFINITION_BYTES,
                        });
                    }
                    self.definition_bytes += bytes;
                    self.list.tools.push(spec);
                }
                Err((name, reason)) => {
                    let name = self.secrets.hide(&name);
                    self.list
                        .failures
                        .push(McpToolFailure::new(self.server.clone(), &name, reason))
                }
            }
        }
        let cursor = next_cursor?;
        if self.pages == MAX_PAGES {
            return self.stop(PartialList::TooManyPages { max: MAX_PAGES });
        }
        if !self.cursors.insert(Sha256::digest(&cursor).into()) {
            return self.stop(PartialList::RepeatedCursor);
        }
        Some(cursor)
    }

    fn stop(&mut self, reason: PartialList) -> Option<String> {
        self.list.partial = Some(reason);
        None
    }

    /// Ends the list because its next page could not be read.
    pub fn interrupted(mut self, error: McpError) -> McpToolList {
        self.list.partial = Some(PartialList::Interrupted(error));
        self.finish()
    }

    pub fn finish(mut self) -> McpToolList {
        if self.list.partial.is_none() {
            for name in self.not_offered {
                self.list.failures.push(McpToolFailure::new(
                    self.server.clone(),
                    name,
                    McpToolError::NotOffered,
                ));
            }
        }
        self.list
    }
}

/// The spec with its size, or the name of the tool with the reason against it.
fn checked_spec(
    name: String,
    definition: Option<OfferedDefinition>,
) -> Result<(McpToolSpec, usize), (String, McpToolError)> {
    if name.len() > MAX_WIRE_NAME_BYTES {
        let max = MAX_WIRE_NAME_BYTES;
        return Err((name, McpToolError::NameTooLong { max }));
    }
    let Some(definition) = definition else {
        return Err((name, McpToolError::Malformed));
    };
    let (input_schema, schema_bytes) = match checked_schema(definition.input_schema) {
        Ok(checked) => checked,
        Err(reason) => return Err((name, reason.into())),
    };
    let description = shortened_description(definition.description.as_deref().unwrap_or_default());
    let bytes = name.len() + description.len() + schema_bytes;
    let spec = McpToolSpec {
        wire_name: name,
        description,
        input_schema,
    };
    Ok((spec, bytes))
}

/// Providers refuse a whole request if one of its tools has a top level that is
/// not a plain object, so such a schema must not be offered.
fn checked_schema(schema: Value) -> Result<(Value, usize), SchemaError> {
    let Value::Object(mut schema) = schema else {
        return Err(SchemaError::NotAnObject);
    };
    match schema.get("type") {
        Some(Value::String(name)) if name == "object" => {}
        Some(_) => return Err(SchemaError::NotAnObject),
        None if schema.contains_key("$ref") => {
            return Err(SchemaError::TopLevelKeyword("$ref"));
        }
        None => {
            schema.insert("type".into(), "object".into());
        }
    }
    for keyword in ["allOf", "anyOf", "enum", "not", "oneOf"] {
        if schema.contains_key(keyword) {
            return Err(SchemaError::TopLevelKeyword(keyword));
        }
    }
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    if !properties.is_object() {
        return Err(SchemaError::InvalidProperties);
    }
    let schema = Value::Object(schema);
    let bytes = schema.to_string().len();
    if bytes > MAX_SCHEMA_BYTES {
        return Err(SchemaError::TooLarge {
            max: MAX_SCHEMA_BYTES,
        });
    }
    Ok((schema, bytes))
}

/// Without control characters other than line breaks, and with `...` at the end
/// if it was too long.
fn shortened_description(text: &str) -> String {
    const CUT: &str = "...";

    let mut description = String::new();
    for character in text.chars() {
        let character = match character {
            '\t' => ' ',
            '\n' => '\n',
            _ if character.is_control() => continue,
            _ => character,
        };
        if description.len() + character.len_utf8() > MAX_DESCRIPTION_BYTES {
            let end = description.floor_char_boundary(MAX_DESCRIPTION_BYTES - CUT.len());
            description.truncate(end);
            description.push_str(CUT);
            break;
        }
        description.push(character);
    }
    description
}

#[cfg(test)]
mod tests;
