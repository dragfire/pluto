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
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use super::environment::is_inherited;
use super::{EnvVarName, McpServerFailure, McpServerSource, ValueSource};
use crate::credentials::SecretString;
use crate::tools::{NamespaceId, NamespaceIdError};
use crate::visible::visible_excerpt;

const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 120;
const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 15;
const MAX_SHOWN_KEY_BYTES: usize = 128;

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
            tool_timeout_secs: DEFAULT_TOOL_TIMEOUT_SECS,
            startup_timeout_secs: DEFAULT_STARTUP_TIMEOUT_SECS,
            servers: BTreeMap::new(),
        }
    }
}

/// A problem with `[mcp]` itself rather than with one server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum McpSettingsError {
    #[error("{0} must be at least 1")]
    ZeroTimeout(&'static str),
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
    #[error("`{0}` is missing")]
    Missing(&'static str),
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

/// One checked server entry. Its `Debug` output holds no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    key: NamespaceId,
    transport: McpTransport,
    enabled: bool,
    enabled_tools: Option<BTreeSet<String>>,
    startup_timeout: Duration,
    tool_timeout: Duration,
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
}

/// A URL that can hold a key in its user info, path, or query.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerUrl(Url);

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
        let key = name.parse()?;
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
            transport,
            enabled: enabled.unwrap_or(true),
            enabled_tools,
            startup_timeout,
            tool_timeout,
        })
    }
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
}

impl StdioServer {
    fn new(
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) -> Result<Self, McpConfigError> {
        if command.is_empty() {
            return Err(McpConfigError::Empty("command"));
        }
        for (key, has_nul) in [
            ("command", command.contains('\0')),
            ("args", args.iter().any(|arg| arg.contains('\0'))),
            ("env", env.values().any(|value| value.contains('\0'))),
        ] {
            if has_nul {
                return Err(McpConfigError::Nul(key));
            }
        }
        if env
            .keys()
            .any(|name| name.is_empty() || name.contains(['=', '\0']))
        {
            return Err(McpConfigError::InvalidEnvName);
        }
        Ok(Self {
            command,
            args: args.into_iter().map(SecretString::from).collect(),
            env: env
                .into_iter()
                .map(|(name, value)| (name, ValueSource::from_config(value)))
                .collect(),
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
    fn new(url: &str, configured: BTreeMap<String, String>) -> Result<Self, McpConfigError> {
        let url = Url::parse(url).map_err(|_| McpConfigError::InvalidUrl)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(McpConfigError::UnsupportedUrlScheme);
        }
        let mut headers = BTreeMap::new();
        for (name, value) in configured {
            // The name is not shown: it may be a whole `Name: value` line.
            let name = HeaderName::try_from(name)
                .map_err(|_| McpConfigError::InvalidHeaderName)?
                .as_str()
                .to_string();
            if let Some(reserved) = RESERVED_HEADERS.iter().find(|reserved| **reserved == name) {
                return Err(McpConfigError::ReservedHeader(reserved));
            }
            let value = ValueSource::from_header_config(value)
                .ok_or_else(|| McpConfigError::InvalidReference(name.clone()))?;
            if value
                .written_text()
                .any(|text| HeaderValue::from_str(text).is_err())
            {
                return Err(McpConfigError::InvalidHeaderValue(name));
            }
            if headers.insert(name.clone(), value).is_some() {
                return Err(McpConfigError::DuplicateHeader(name));
            }
        }
        let url = ServerUrl(url);
        let has_credentials = !headers.is_empty() || url.has_user_info();
        if has_credentials && url.0.scheme() == "http" && !url.is_loopback() {
            return Err(McpConfigError::Unencrypted);
        }
        Ok(Self { url, headers })
    }

    pub fn url(&self) -> &ServerUrl {
        &self.url
    }

    pub fn headers(&self) -> &BTreeMap<String, ValueSource> {
        &self.headers
    }
}

impl ServerUrl {
    /// The whole URL. Do not put it into an error or a log.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// Whether the server is on this machine.
    pub(super) fn is_loopback(&self) -> bool {
        let Some(host) = self.0.host_str() else {
            return false;
        };
        let address = host.trim_start_matches('[').trim_end_matches(']');
        address == "localhost"
            || address
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }

    fn has_user_info(&self) -> bool {
        !self.0.username().is_empty() || self.0.password().is_some()
    }

    /// The parts that can be a key.
    pub(super) fn secrets(&self) -> impl Iterator<Item = SecretString> {
        let user_info = [Some(self.0.username()), self.0.password()];
        let path = self.0.path_segments().into_iter().flatten();
        let query = self.0.query_pairs().map(|(_, value)| value.into_owned());
        user_info
            .into_iter()
            .flatten()
            .chain(path)
            .map(SecretString::from)
            .chain(query.map(SecretString::from))
    }
}

/// Scheme, host, and port. Hosted servers also put keys into the path.
impl fmt::Display for ServerUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.origin().ascii_serialization())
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
