//! The `[mcp]` section, and what one server entry becomes once it is checked.
//!
//! An error names the key at fault, never what the user wrote as its value.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{HeaderName, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::environment::is_inherited;
use super::value::FingerprintValue;
use super::{EnvVarName, McpServerFailure, McpServerSource, ValueSource};
use crate::credentials::SecretString;
use crate::tools::{NamespaceId, NamespaceIdError};
use crate::visible::visible_excerpt;

const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 120;
const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 15;
const MAX_SHOWN_KEY_BYTES: usize = 128;
const MAX_SHOWN_NAME_BYTES: usize = 128;

/// Headers that the protocol itself sets.
const RESERVED_HEADERS: [&str; 4] = [
    "accept",
    "last-event-id",
    "mcp-protocol-version",
    "mcp-session-id",
];

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    pub enabled: bool,
    pub tool_loading: McpToolLoading,
    pub tool_timeout_secs: u64,
    pub startup_timeout_secs: u64,
    /// Decoded one by one in [`McpConfig::servers`], so that a bad entry leaves
    /// the others usable.
    servers: BTreeMap<String, RawServer>,
}

/// A server entry as written, which can hold secrets anywhere.
#[derive(Clone, Deserialize, PartialEq)]
#[serde(transparent)]
struct RawServer(toml::Value);

impl fmt::Debug for RawServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RawServer(<redacted>)")
    }
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tool_loading: McpToolLoading::Auto,
            tool_timeout_secs: DEFAULT_TOOL_TIMEOUT_SECS,
            startup_timeout_secs: DEFAULT_STARTUP_TIMEOUT_SECS,
            servers: BTreeMap::new(),
        }
    }
}

/// Whether MCP tool definitions are sent with every provider request.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpToolLoading {
    /// Use on-demand definitions when they exceed ten percent of the window.
    #[default]
    Auto,
    /// Send definitions with every request.
    Direct,
    /// Let the model fetch definitions when it needs them.
    OnDemand,
}

/// The request behavior selected once when a session registers MCP tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpToolLoadingDecision {
    #[default]
    Direct,
    OnDemand,
}

/// A problem with `[mcp]` itself rather than with one server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum McpSettingsError {
    #[error("{0} must be at least 1")]
    ZeroTimeout(&'static str),
}

#[derive(Debug, Error)]
#[error("could not serialize MCP trust fingerprint")]
pub enum McpFingerprintError {
    Serialize(#[from] serde_json::Error),
}

/// Which transport an entry asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    StreamHttp,
}

impl FromStr for McpTransportKind {
    type Err = McpConfigError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "stdio" => Ok(Self::Stdio),
            "http" | "streamable-http" => Ok(Self::StreamHttp),
            _ => Err(McpConfigError::UnknownTransport),
        }
    }
}

impl fmt::Display for McpTransportKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Stdio => "stdio",
            Self::StreamHttp => "http",
        })
    }
}

/// Why a server entry cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpConfigError {
    #[error("its name is not usable: {0}")]
    InvalidKey(#[from] NamespaceIdError),
    #[error("it is not a table")]
    NotATable,
    #[error("unknown key `{0}`")]
    UnknownKey(String),
    #[error("`{0}` has the wrong type")]
    WrongType(&'static str),
    #[error("unknown transport; use `stdio` or `http`")]
    UnknownTransport,
    #[error("unsupported transport; use `stdio` or `http`")]
    UnsupportedProjectTransport,
    #[error("`${{` in `{0}` is not expanded; use `${{env:NAME}}` in an env value or header")]
    InvalidProjectReference(&'static str),
    #[error("`{0}` is missing")]
    Missing(&'static str),
    #[error("either `type` or exactly one of `command` and `url` is required")]
    MissingOrAmbiguousTransport,
    #[error("`{0}` must not be empty")]
    Empty(&'static str),
    #[error("`{key}` cannot be used with the `{transport}` transport")]
    NotForTransport {
        key: &'static str,
        transport: McpTransportKind,
    },
    #[error("`{0}` must be at least 1")]
    ZeroTimeout(&'static str),
    #[error("`{0}` contains a NUL character")]
    Nul(&'static str),
    #[error("`env` contains an invalid variable name")]
    InvalidEnvName,
    #[error("`env` contains a duplicate variable name")]
    DuplicateEnvName,
    #[error("a relative command path must not include a path separator")]
    RelativeCommandPath,
    #[error("the command path is not valid UTF-8")]
    NonUtf8Command,
    #[error("`url` is not a valid URL")]
    InvalidUrl,
    #[error("`url` must start with `http://` or `https://`")]
    UnsupportedUrlScheme,
    #[error("`headers` contains an invalid header name")]
    InvalidHeaderName,
    #[error("the header `{0}` is set by the protocol and cannot be configured")]
    ReservedHeader(&'static str),
    #[error("the header `{0}` is given more than once")]
    DuplicateHeader(String),
    #[error("the value of the header `{0}` contains characters that a header cannot hold")]
    InvalidHeaderValue(String),
    #[error(
        "the value of the header `{0}` has a `${{env:` that does not continue as a variable name \
         and `}}`"
    )]
    InvalidReference(String),
    #[error(
        "its headers or password would be sent unencrypted; use `https`, or `http` only for this \
         machine"
    )]
    Unencrypted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpLiteralServerError {
    UnsupportedTransport,
    NonUtf8Command,
}

/// One checked server entry. Its `Debug` output holds no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    key: NamespaceId,
    display_name: String,
    transport: McpTransport,
    enabled: bool,
    enabled_tools: Option<BTreeSet<String>>,
    startup_timeout: Duration,
    tool_timeout: Duration,
}

/// A server whose environment and header values are already literal text.
///
/// The display name is bounded and made visible when the input is created.
#[derive(Clone, PartialEq, Eq)]
pub struct McpLiteralServer {
    name: String,
    key: NamespaceId,
    transport: LiteralTransport,
}

#[derive(Clone, PartialEq, Eq)]
enum LiteralTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    StreamHttp {
        url: String,
        headers: Vec<(String, String)>,
    },
    Unsupported(McpLiteralServerError),
}

impl fmt::Debug for McpLiteralServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let transport = match &self.transport {
            LiteralTransport::Stdio { .. } => "stdio",
            LiteralTransport::StreamHttp { .. } => "http",
            LiteralTransport::Unsupported(_) => "unsupported",
        };
        formatter
            .debug_struct("McpLiteralServer")
            .field("name", &self.name)
            .field("key", &self.key)
            .field("transport", &transport)
            .finish()
    }
}

impl McpLiteralServer {
    /// Creates a stdio candidate with literal environment values.
    pub fn stdio(
        name: impl AsRef<str>,
        command: impl Into<String>,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Self {
        let raw_name = name.as_ref();
        Self {
            name: visible_excerpt(raw_name, MAX_SHOWN_NAME_BYTES),
            key: NamespaceId::for_client_name(raw_name),
            transport: LiteralTransport::Stdio {
                command: command.into(),
                args,
                env,
            },
        }
    }

    /// Creates an HTTP candidate with literal header values.
    pub fn stream_http(
        name: impl AsRef<str>,
        url: impl Into<String>,
        headers: Vec<(String, String)>,
    ) -> Self {
        let raw_name = name.as_ref();
        Self {
            name: visible_excerpt(raw_name, MAX_SHOWN_NAME_BYTES),
            key: NamespaceId::for_client_name(raw_name),
            transport: LiteralTransport::StreamHttp {
                url: url.into(),
                headers,
            },
        }
    }

    /// Creates a client candidate that cannot use a supported transport.
    pub fn unsupported(name: impl AsRef<str>, reason: McpLiteralServerError) -> Self {
        let raw_name = name.as_ref();
        Self {
            name: visible_excerpt(raw_name, MAX_SHOWN_NAME_BYTES),
            key: NamespaceId::for_client_name(raw_name),
            transport: LiteralTransport::Unsupported(reason),
        }
    }

    /// The bounded, visible name used in reports.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The checked namespace under which the tools will be registered.
    pub(crate) fn key(&self) -> &NamespaceId {
        &self.key
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpTransport {
    Stdio(StdioServer),
    StreamHttp(HttpServer),
}

impl McpTransport {
    pub fn kind(&self) -> McpTransportKind {
        match self {
            Self::Stdio(_) => McpTransportKind::Stdio,
            Self::StreamHttp(_) => McpTransportKind::StreamHttp,
        }
    }
}

/// A server that Pluto starts as a child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioServer {
    command: String,
    args: Vec<SecretString>,
    env: BTreeMap<String, ValueSource>,
}

/// A server that is reached over HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpServer {
    url: ServerUrl,
    /// By lowercase name.
    headers: BTreeMap<String, ValueSource>,
    /// With the names exactly as written in the configuration file.
    configured_headers: BTreeMap<String, ValueSource>,
}

/// A URL that can hold a key in its user info, path, or query.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerUrl {
    parsed: Url,
    configured: String,
}

impl McpConfig {
    pub(crate) fn validate(&self) -> Result<(), McpSettingsError> {
        for (key, secs) in [
            ("tool_timeout_secs", self.tool_timeout_secs),
            ("startup_timeout_secs", self.startup_timeout_secs),
        ] {
            if secs == 0 {
                return Err(McpSettingsError::ZeroTimeout(key));
            }
        }
        Ok(())
    }

    /// Every entry in the order of its name, disabled ones included, and a
    /// failure for each entry that cannot be used.
    pub fn servers(&self) -> (Vec<McpServerConfig>, Vec<McpServerFailure>) {
        let mut servers = Vec::new();
        let mut failures = Vec::new();
        for (name, RawServer(entry)) in &self.servers {
            match self.server(name, entry) {
                Ok(server) => servers.push(server),
                Err(reason) => {
                    let transport = entry.get("transport").and_then(toml::Value::as_str);
                    let transport = transport.and_then(|name| name.parse().ok());
                    let source = [McpServerSource::GlobalConfig];
                    failures.push(
                        McpServerFailure::new(name, source, reason).with_transport(transport),
                    );
                }
            }
        }
        (servers, failures)
    }

    /// Every variable that an entry names as `${env:VAR}`. Entries that are
    /// disabled or cannot be used count too, and so does each place in them: a
    /// name in the wrong one most likely still means a secret.
    ///
    /// Left out are the variables that every server gets, such as `PATH`. They
    /// are no secrets, and `bash` needs them.
    pub fn named_variables(&self) -> BTreeSet<EnvVarName> {
        let mut names = BTreeSet::new();
        for RawServer(entry) in self.servers.values() {
            collect_named_variables(entry, &mut names);
        }
        names.retain(|name| !is_inherited(name.as_str()));
        names
    }

    fn server(&self, name: &str, entry: &toml::Value) -> Result<McpServerConfig, McpConfigError> {
        let toml::Value::Table(entry) = entry else {
            return Err(McpConfigError::NotATable);
        };
        let mut entry = Entry(entry.clone());

        let transport: Option<String> = entry.take("transport")?;
        let command: Option<String> = entry.take("command")?;
        let args: Vec<String> = entry.take("args")?.unwrap_or_default();
        let env: BTreeMap<String, String> = entry.take("env")?.unwrap_or_default();
        let url: Option<String> = entry.take("url")?;
        let headers: BTreeMap<String, String> = entry.take("headers")?.unwrap_or_default();
        let enabled: Option<bool> = entry.take("enabled")?;
        let enabled_tools: Option<BTreeSet<String>> = entry.take("enabled_tools")?;
        let startup_timeout = entry.timeout("startup_timeout_secs", self.startup_timeout_secs)?;
        let tool_timeout = entry.timeout("tool_timeout_secs", self.tool_timeout_secs)?;
        entry.finish()?;

        self.checked_server(
            name,
            name.parse()?,
            ServerFields {
                transport,
                command,
                args,
                env: env
                    .into_iter()
                    .map(|(name, value)| (name, ValueInput::Configured(value)))
                    .collect(),
                url,
                headers: headers
                    .into_iter()
                    .map(|(name, value)| (name, ValueInput::Configured(value)))
                    .collect(),
                enabled,
                enabled_tools,
                startup_timeout,
                tool_timeout,
            },
        )
    }

    pub(super) fn project_server(
        &self,
        name: &str,
        fields: &BTreeMap<String, serde_json::Value>,
    ) -> Result<McpServerConfig, McpConfigError> {
        const ALLOWED: [&str; 10] = [
            "type",
            "command",
            "args",
            "env",
            "url",
            "headers",
            "enabled",
            "enabled_tools",
            "startup_timeout_secs",
            "tool_timeout_secs",
        ];
        if let Some(unknown) = fields.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
            return Err(McpConfigError::UnknownKey(visible_excerpt(
                unknown,
                MAX_SHOWN_KEY_BYTES,
            )));
        }

        let explicit_type = project_string(fields, "type")?;
        let command_present = fields.contains_key("command");
        let url_present = fields.contains_key("url");
        let transport = match explicit_type {
            Some(name) => name
                .parse::<McpTransportKind>()
                .map_err(|error| match error {
                    McpConfigError::UnknownTransport => McpConfigError::UnsupportedProjectTransport,
                    other => other,
                })?,
            None => match (command_present, url_present) {
                (true, false) => McpTransportKind::Stdio,
                (false, true) => McpTransportKind::StreamHttp,
                _ => return Err(McpConfigError::MissingOrAmbiguousTransport),
            },
        };

        let command = project_string(fields, "command")?.map(ToOwned::to_owned);
        let args = project_strings(fields, "args")?.unwrap_or_default();
        let env = project_string_map(fields, "env")?.unwrap_or_default();
        let url = project_string(fields, "url")?.map(ToOwned::to_owned);
        let headers = project_string_map(fields, "headers")?.unwrap_or_default();
        let enabled = project_bool(fields, "enabled")?;
        let enabled_tools =
            project_strings(fields, "enabled_tools")?.map(|names| names.into_iter().collect());
        let startup_timeout =
            project_timeout(fields, "startup_timeout_secs", self.startup_timeout_secs)?;
        let tool_timeout = project_timeout(fields, "tool_timeout_secs", self.tool_timeout_secs)?;

        if let Some(command) = command.as_deref() {
            reject_project_reference("command", command)?;
        }
        for argument in &args {
            reject_project_reference("args", argument)?;
        }
        for value in env.values() {
            if value.contains("${")
                && !matches!(ValueSource::from_config(value.clone()), ValueSource::Env(_))
            {
                return Err(McpConfigError::InvalidProjectReference("env"));
            }
        }
        if let Some(url) = url.as_deref() {
            reject_project_reference("url", url)?;
        }
        for value in headers.values() {
            if contains_non_env_expansion(value)
                || (value.contains("${")
                    && ValueSource::from_header_config(value.clone()).is_none())
            {
                return Err(McpConfigError::InvalidProjectReference("headers"));
            }
        }

        self.checked_server(
            name,
            name.parse()?,
            ServerFields {
                transport: Some(transport.to_string()),
                command,
                args,
                env: env
                    .into_iter()
                    .map(|(name, value)| (name, ValueInput::Configured(value)))
                    .collect(),
                url,
                headers: headers
                    .into_iter()
                    .map(|(name, value)| (name, ValueInput::Configured(value)))
                    .collect(),
                enabled,
                enabled_tools,
                startup_timeout,
                tool_timeout,
            },
        )
    }

    fn checked_server(
        &self,
        name: &str,
        key: NamespaceId,
        fields: ServerFields,
    ) -> Result<McpServerConfig, McpConfigError> {
        let ServerFields {
            transport,
            command,
            args,
            env,
            url,
            headers,
            enabled,
            enabled_tools,
            startup_timeout,
            tool_timeout,
        } = fields;
        let kind: McpTransportKind = transport
            .ok_or(McpConfigError::Missing("transport"))?
            .parse()?;
        let unused = |key: &'static str, is_unused: bool| {
            is_unused
                .then_some(())
                .ok_or(McpConfigError::NotForTransport {
                    key,
                    transport: kind,
                })
        };
        let transport = match kind {
            McpTransportKind::Stdio => {
                unused("url", url.is_none())?;
                unused("headers", headers.is_empty())?;
                let command = command.ok_or(McpConfigError::Missing("command"))?;
                McpTransport::Stdio(StdioServer::new(command, args, env)?)
            }
            McpTransportKind::StreamHttp => {
                unused("command", command.is_none())?;
                unused("args", args.is_empty())?;
                unused("env", env.is_empty())?;
                let url = url.ok_or(McpConfigError::Missing("url"))?;
                McpTransport::StreamHttp(HttpServer::new(&url, headers)?)
            }
        };
        Ok(McpServerConfig {
            key,
            display_name: visible_excerpt(name, MAX_SHOWN_NAME_BYTES),
            transport,
            enabled: enabled.unwrap_or(true),
            enabled_tools,
            startup_timeout,
            tool_timeout,
        })
    }

    /// Checks one server whose environment and header values are literal text.
    pub(crate) fn server_from_literal(
        &self,
        server: McpLiteralServer,
    ) -> Result<McpServerConfig, McpConfigError> {
        self.validate().map_err(|error| match error {
            McpSettingsError::ZeroTimeout(name) => McpConfigError::ZeroTimeout(name),
        })?;
        let McpLiteralServer {
            name,
            key,
            transport,
        } = server;
        let (kind, command, args, env, url, headers) = match transport {
            LiteralTransport::Stdio { command, args, env } => {
                if !std::path::Path::new(&command).is_absolute() && command.contains(['/', '\\']) {
                    return Err(McpConfigError::RelativeCommandPath);
                }
                (
                    McpTransportKind::Stdio,
                    Some(command),
                    args,
                    env.into_iter()
                        .map(|(name, value)| (name, ValueInput::Literal(value)))
                        .collect(),
                    None,
                    Vec::new(),
                )
            }
            LiteralTransport::StreamHttp { url, headers } => (
                McpTransportKind::StreamHttp,
                None,
                Vec::new(),
                Vec::new(),
                Some(url),
                headers
                    .into_iter()
                    .map(|(name, value)| (name, ValueInput::Literal(value)))
                    .collect(),
            ),
            LiteralTransport::Unsupported(reason) => {
                return Err(match reason {
                    McpLiteralServerError::UnsupportedTransport => {
                        McpConfigError::UnsupportedProjectTransport
                    }
                    McpLiteralServerError::NonUtf8Command => McpConfigError::NonUtf8Command,
                });
            }
        };
        self.checked_server(
            &name,
            key,
            ServerFields {
                transport: Some(kind.to_string()),
                command,
                args,
                env,
                url,
                headers,
                enabled: Some(true),
                enabled_tools: None,
                startup_timeout: Duration::from_secs(self.startup_timeout_secs),
                tool_timeout: Duration::from_secs(self.tool_timeout_secs),
            },
        )
    }
}

fn project_string<'a>(
    fields: &'a BTreeMap<String, serde_json::Value>,
    key: &'static str,
) -> Result<Option<&'a str>, McpConfigError> {
    fields
        .get(key)
        .map(|value| value.as_str().ok_or(McpConfigError::WrongType(key)))
        .transpose()
}

fn project_strings(
    fields: &BTreeMap<String, serde_json::Value>,
    key: &'static str,
) -> Result<Option<Vec<String>>, McpConfigError> {
    let Some(value) = fields.get(key) else {
        return Ok(None);
    };
    let Some(items) = value.as_array() else {
        return Err(McpConfigError::WrongType(key));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(ToOwned::to_owned)
                .ok_or(McpConfigError::WrongType(key))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn project_string_map(
    fields: &BTreeMap<String, serde_json::Value>,
    key: &'static str,
) -> Result<Option<BTreeMap<String, String>>, McpConfigError> {
    let Some(value) = fields.get(key) else {
        return Ok(None);
    };
    let Some(entries) = value.as_object() else {
        return Err(McpConfigError::WrongType(key));
    };
    entries
        .iter()
        .map(|(name, value)| {
            value
                .as_str()
                .map(|value| (name.clone(), value.to_string()))
                .ok_or(McpConfigError::WrongType(key))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()
        .map(Some)
}

fn project_bool(
    fields: &BTreeMap<String, serde_json::Value>,
    key: &'static str,
) -> Result<Option<bool>, McpConfigError> {
    fields
        .get(key)
        .map(|value| value.as_bool().ok_or(McpConfigError::WrongType(key)))
        .transpose()
}

fn project_timeout(
    fields: &BTreeMap<String, serde_json::Value>,
    key: &'static str,
    default: u64,
) -> Result<Duration, McpConfigError> {
    let Some(value) = fields.get(key) else {
        return Ok(Duration::from_secs(default));
    };
    let secs = value.as_u64().ok_or(McpConfigError::WrongType(key))?;
    if secs == 0 {
        Err(McpConfigError::ZeroTimeout(key))
    } else {
        Ok(Duration::from_secs(secs))
    }
}

fn reject_project_reference(key: &'static str, text: &str) -> Result<(), McpConfigError> {
    if text.contains("${") {
        Err(McpConfigError::InvalidProjectReference(key))
    } else {
        Ok(())
    }
}

fn contains_non_env_expansion(text: &str) -> bool {
    text.split("${")
        .skip(1)
        .any(|reference| !reference.starts_with("env:"))
}

fn collect_named_variables(value: &toml::Value, names: &mut BTreeSet<EnvVarName>) {
    match value {
        toml::Value::String(text) => names.extend(EnvVarName::named_in(text)),
        toml::Value::Array(items) => {
            for item in items {
                collect_named_variables(item, names);
            }
        }
        toml::Value::Table(table) => {
            for (key, item) in table {
                names.extend(EnvVarName::named_in(key));
                collect_named_variables(item, names);
            }
        }
        toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_) => {}
    }
}

/// The keys of a server entry that have not been read yet.
struct Entry(toml::Table);

struct ServerFields {
    transport: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    env: Vec<(String, ValueInput)>,
    url: Option<String>,
    headers: Vec<(String, ValueInput)>,
    enabled: Option<bool>,
    enabled_tools: Option<BTreeSet<String>>,
    startup_timeout: Duration,
    tool_timeout: Duration,
}

enum ValueInput {
    Configured(String),
    Literal(String),
}

impl ValueInput {
    fn env_source(self) -> ValueSource {
        match self {
            Self::Configured(value) => ValueSource::from_config(value),
            Self::Literal(value) => ValueSource::Literal(value.into()),
        }
    }

    fn header_source(self, name: &str) -> Result<ValueSource, McpConfigError> {
        match self {
            Self::Configured(value) => ValueSource::from_header_config(value)
                .ok_or_else(|| McpConfigError::InvalidReference(name.to_string())),
            Self::Literal(value) => Ok(ValueSource::Literal(value.into())),
        }
    }
}

impl Entry {
    fn take<T: DeserializeOwned>(
        &mut self,
        key: &'static str,
    ) -> Result<Option<T>, McpConfigError> {
        self.0
            .remove(key)
            .map(T::deserialize)
            .transpose()
            // The message of the original error quotes the value.
            .map_err(|_| McpConfigError::WrongType(key))
    }

    fn timeout(&mut self, key: &'static str, default: u64) -> Result<Duration, McpConfigError> {
        match self.take(key)?.unwrap_or(default) {
            0 => Err(McpConfigError::ZeroTimeout(key)),
            secs => Ok(Duration::from_secs(secs)),
        }
    }

    fn finish(self) -> Result<(), McpConfigError> {
        match self.0.keys().min() {
            Some(unknown) => Err(McpConfigError::UnknownKey(visible_excerpt(
                unknown,
                MAX_SHOWN_KEY_BYTES,
            ))),
            None => Ok(()),
        }
    }
}

impl McpServerConfig {
    pub(super) fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn trust_fingerprint(&self) -> Result<String, McpFingerprintError> {
        let McpServerConfig {
            key,
            display_name: _,
            transport,
            enabled: _,
            enabled_tools,
            startup_timeout,
            tool_timeout,
        } = self;
        let (transport_name, command, args, env, url, headers) = match transport {
            McpTransport::Stdio(stdio) => {
                let StdioServer { command, args, env } = stdio;
                (
                    "stdio",
                    Some(command.as_str()),
                    args.iter().map(SecretString::expose).collect(),
                    fingerprint_values(env),
                    None,
                    BTreeMap::new(),
                )
            }
            McpTransport::StreamHttp(http) => {
                let HttpServer {
                    url,
                    headers: _,
                    configured_headers,
                } = http;
                let ServerUrl {
                    parsed: _,
                    configured,
                } = url;
                (
                    "http",
                    None,
                    Vec::new(),
                    BTreeMap::new(),
                    Some(configured.as_str()),
                    fingerprint_values(configured_headers),
                )
            }
        };
        let input = TrustFingerprintInput {
            version: 1,
            name: key.as_str(),
            transport: transport_name,
            command,
            args,
            env,
            url,
            headers,
            enabled_tools: enabled_tools.as_ref(),
            startup_timeout_secs: startup_timeout.as_secs(),
            tool_timeout_secs: tool_timeout.as_secs(),
        };
        fingerprint_input(&input)
    }

    pub fn key(&self) -> &NamespaceId {
        &self.key
    }

    pub fn transport(&self) -> &McpTransport {
        &self.transport
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The wire names of the only tools to offer, or `None` for all of them.
    pub fn enabled_tools(&self) -> Option<&BTreeSet<String>> {
        self.enabled_tools.as_ref()
    }

    /// For the handshake and the tool list together.
    pub fn startup_timeout(&self) -> Duration {
        self.startup_timeout
    }

    /// For one tool call.
    pub fn tool_timeout(&self) -> Duration {
        self.tool_timeout
    }

    pub(super) fn named_variables(&self) -> BTreeSet<EnvVarName> {
        let sources = match &self.transport {
            McpTransport::Stdio(server) => server.env.values().collect::<Vec<_>>(),
            McpTransport::StreamHttp(server) => server.headers.values().collect::<Vec<_>>(),
        };
        sources
            .into_iter()
            .flat_map(ValueSource::referenced_variables)
            .filter(|name| !is_inherited(name.as_str()))
            .cloned()
            .collect()
    }
}

fn fingerprint_input(input: &TrustFingerprintInput<'_>) -> Result<String, McpFingerprintError> {
    let bytes = serde_json::to_vec(input)?;
    let digest = Sha256::digest(bytes);
    let mut fingerprint = String::with_capacity(64);
    for byte in digest {
        fingerprint.push_str(&format!("{byte:02x}"));
    }
    Ok(fingerprint)
}

fn fingerprint_values<'a>(
    values: &'a BTreeMap<String, ValueSource>,
) -> BTreeMap<&'a str, FingerprintValue<'a>> {
    values
        .iter()
        .map(|(name, value)| (name.as_str(), value.fingerprint_input()))
        .collect()
}

#[derive(Clone, Serialize)]
struct TrustFingerprintInput<'a> {
    version: u8,
    name: &'a str,
    transport: &'static str,
    command: Option<&'a str>,
    args: Vec<&'a str>,
    env: BTreeMap<&'a str, FingerprintValue<'a>>,
    url: Option<&'a str>,
    headers: BTreeMap<&'a str, FingerprintValue<'a>>,
    enabled_tools: Option<&'a BTreeSet<String>>,
    startup_timeout_secs: u64,
    tool_timeout_secs: u64,
}

impl StdioServer {
    fn new(
        command: String,
        args: Vec<String>,
        env: Vec<(String, ValueInput)>,
    ) -> Result<Self, McpConfigError> {
        if command.is_empty() {
            return Err(McpConfigError::Empty("command"));
        }
        for (key, has_nul) in [
            ("command", command.contains('\0')),
            ("args", args.iter().any(|arg| arg.contains('\0'))),
            (
                "env",
                env.iter().any(|(_, value)| {
                    matches!(value, ValueInput::Configured(value) | ValueInput::Literal(value) if value.contains('\0'))
                }),
            ),
        ] {
            if has_nul {
                return Err(McpConfigError::Nul(key));
            }
        }
        let mut checked_env = BTreeMap::new();
        for (name, value) in env {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(McpConfigError::InvalidEnvName);
            }
            if checked_env.insert(name, value.env_source()).is_some() {
                return Err(McpConfigError::DuplicateEnvName);
            }
        }
        Ok(Self {
            command,
            args: args.into_iter().map(SecretString::from).collect(),
            env: checked_env,
        })
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn args(&self) -> &[SecretString] {
        &self.args
    }

    pub fn env(&self) -> &BTreeMap<String, ValueSource> {
        &self.env
    }
}

impl HttpServer {
    fn new(url: &str, configured: Vec<(String, ValueInput)>) -> Result<Self, McpConfigError> {
        if url.contains('\0') {
            return Err(McpConfigError::Nul("url"));
        }
        let configured_url = url.to_string();
        let parsed = Url::parse(url).map_err(|_| McpConfigError::InvalidUrl)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(McpConfigError::UnsupportedUrlScheme);
        }
        let mut headers = BTreeMap::new();
        let mut configured_headers = BTreeMap::new();
        for (configured_name, value) in configured {
            // The name is not shown: it may be a whole `Name: value` line.
            let name = HeaderName::try_from(configured_name.as_str())
                .map_err(|_| McpConfigError::InvalidHeaderName)?
                .as_str()
                .to_string();
            if let Some(reserved) = RESERVED_HEADERS.iter().find(|reserved| **reserved == name) {
                return Err(McpConfigError::ReservedHeader(reserved));
            }
            let value = value.header_source(&name)?;
            if value
                .written_text()
                .any(|text| HeaderValue::from_str(text).is_err())
            {
                return Err(McpConfigError::InvalidHeaderValue(name));
            }
            if headers.insert(name.clone(), value.clone()).is_some() {
                return Err(McpConfigError::DuplicateHeader(name));
            }
            configured_headers.insert(configured_name, value);
        }
        let url = ServerUrl {
            parsed,
            configured: configured_url,
        };
        let has_credentials = !headers.is_empty() || url.has_user_info();
        if has_credentials && url.parsed.scheme() == "http" && !url.is_loopback() {
            return Err(McpConfigError::Unencrypted);
        }
        Ok(Self {
            url,
            headers,
            configured_headers,
        })
    }

    pub fn url(&self) -> &ServerUrl {
        &self.url
    }

    pub fn headers(&self) -> &BTreeMap<String, ValueSource> {
        &self.headers
    }

    pub fn configured_headers(&self) -> &BTreeMap<String, ValueSource> {
        &self.configured_headers
    }
}

impl ServerUrl {
    /// The whole URL. Do not put it into an error or a log.
    pub fn expose(&self) -> &str {
        self.parsed.as_str()
    }

    /// The origin and path, without user info, query, or fragment.
    pub fn approval_display(&self) -> String {
        format!(
            "{}{}",
            self.parsed.origin().ascii_serialization(),
            self.parsed.path()
        )
    }

    pub fn has_user_info(&self) -> bool {
        !self.parsed.username().is_empty() || self.parsed.password().is_some()
    }

    pub fn has_query(&self) -> bool {
        self.parsed.query().is_some()
    }

    /// Whether the server is on this machine.
    pub(super) fn is_loopback(&self) -> bool {
        let Some(host) = self.parsed.host_str() else {
            return false;
        };
        let address = host.trim_start_matches('[').trim_end_matches(']');
        address == "localhost"
            || address
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }

    /// The parts that can be a key.
    pub(super) fn secrets(&self) -> impl Iterator<Item = SecretString> {
        let user_info = [Some(self.parsed.username()), self.parsed.password()];
        let path = self.parsed.path_segments().into_iter().flatten();
        let query = self
            .parsed
            .query_pairs()
            .map(|(_, value)| value.into_owned());
        user_info
            .into_iter()
            .flatten()
            .chain(path)
            .map(SecretString::from)
            .chain(query.map(SecretString::from))
    }
}

/// A URL that may contain credentials or other client-supplied data.
impl fmt::Display for ServerUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.parsed.origin().ascii_serialization())
    }
}

impl fmt::Debug for ServerUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ServerUrl({self})")
    }
}

/// A stdio server `s` with these further lines in its entry.
#[cfg(test)]
pub(super) fn server_for_test(extra: &str) -> McpServerConfig {
    let config: McpConfig = toml::from_str(&format!(
        "[servers.s]\ntransport = \"stdio\"\ncommand = \"run\"\n{extra}"
    ))
    .unwrap();
    config.servers().0.remove(0)
}

#[cfg(test)]
mod tests;
