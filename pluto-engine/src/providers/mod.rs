/// Re-exported because it appears in [`SseStreamParser::parse_event`]'s
/// signature. Without it no other crate can call or implement that trait
/// without independently depending on the same version of the crate, which is
/// a version conflict waiting to happen.
///
/// Behind `wire-types` with everything else protocol-shaped: see the feature's
/// note in `Cargo.toml`.
#[cfg(feature = "wire-types")]
pub use eventsource_stream;

pub mod openai;
pub mod openrouter;

#[cfg(feature = "wire-types")]
pub mod openai_types;
#[cfg(not(feature = "wire-types"))]
pub(crate) mod openai_types;

#[cfg(feature = "wire-types")]
pub mod utils;
#[cfg(not(feature = "wire-types"))]
pub(crate) mod utils;

use std::pin::Pin;
use std::sync::Arc;
use std::{fmt, time::Duration};

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{EndpointConfig, ModelDescriptor, ProvidersConfig, ReasoningEffort};
use crate::credentials::{Credentials, SecretString};
use crate::history::Message;
use crate::registry::{Named, Registry};
use std::collections::BTreeMap;

/// Stable failure categories at the provider boundary.
///
/// Provider implementations may have very different HTTP and streaming
/// details, but callers need to distinguish credentials, transport, protocol,
/// rate-limit, and unsupported-model failures without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderTimeoutPhase {
    /// The request was accepted locally but the provider produced no stream.
    InitialResponse,
    /// A stream had begun, then stopped yielding provider events.
    StreamInactivity,
}

impl fmt::Display for ProviderTimeoutPhase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitialResponse => formatter.write_str("start responding"),
            Self::StreamInactivity => formatter.write_str("continue responding"),
        }
    }
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider {provider:?} needs credential {credential}")]
    Authentication {
        provider: String,
        credential: String,
    },
    #[error("transport failure from provider {provider:?}: {source}")]
    Transport {
        provider: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("transport failure from provider {provider:?}: {message}")]
    TransportMessage { provider: String, message: String },
    /// The provider is reachable enough for a request to be attempted, but it
    /// did not produce a stream or a later event within the configured
    /// liveness interval. This is separate from `Transport`: a proxy can keep
    /// a TCP connection open forever without producing a transport error.
    #[error(
        "provider {provider:?} did not {phase} within {} seconds",
        timeout.as_secs()
    )]
    TimedOut {
        provider: String,
        phase: ProviderTimeoutPhase,
        timeout: Duration,
    },
    #[error("provider {provider:?} rejected the request with HTTP {status}: {body}")]
    Http {
        provider: String,
        status: u16,
        body: String,
    },
    /// A rejection whose body has been read for the part a person can act on.
    ///
    /// Separate from [`Self::Http`] because this string reaches the transcript
    /// verbatim (`AgentEvent::Error`). A raw provider JSON body wrapped onto
    /// four terminal lines tells the user that something failed and nothing
    /// about what to do. A rejection the user can only stare at is a dead end;
    /// this message must be a fixable mistake instead.
    #[error("{provider} rejected the request (HTTP {status}): {message}{hint}")]
    Rejected {
        provider: String,
        status: u16,
        message: String,
        /// Pre-formatted with its own leading separator, or empty. Renders
        /// inline in the message above, so it must carry its own punctuation.
        hint: String,
    },
    #[error("provider {provider:?} rate limited the request{retry_after}")]
    RateLimited {
        provider: String,
        retry_after: String,
    },
    #[error("provider {provider:?} returned an invalid response: {message}")]
    Protocol { provider: String, message: String },
    #[error("provider configuration for {provider:?} is invalid: {message}")]
    Configuration { provider: String, message: String },
    /// A `[providers.<name>.extra_body]` that names fields Pluto computes.
    /// Reported per provider: the section beside it still builds. The field is
    /// `reason`, not `source`, because the message already carries the cause and
    /// a chain walker would print it twice.
    #[error("provider configuration for {provider:?} is invalid: {reason}")]
    ExtraBody {
        provider: String,
        reason: openai::ExtraBodyError,
    },
    #[error("provider {provider:?} does not support this request: {message}")]
    Unsupported { provider: String, message: String },
}

impl ProviderError {
    /// Whether sending the same request again can plausibly succeed.
    ///
    /// Matched exhaustively, with no catch-all: a new variant must say which
    /// side of this line it is on. The line is "fixable mistake" against
    /// "transient fault". Retrying a missing credential or a bad request shape
    /// only delays the message the user needs to act on.
    ///
    /// Only meaningful before any of the response has been used; the runner
    /// owns that condition.
    pub fn is_retryable(&self) -> bool {
        match self {
            // A missing key stays missing.
            Self::Authentication { .. } => false,
            // Connection resets, DNS and TLS failures come and go. A request
            // that could not even be built (bad URL, invalid header) is local
            // and permanent.
            Self::Transport { source, .. } => !source.is_builder(),
            // Includes a stream that closed before the model finished.
            Self::TransportMessage { .. } => true,
            // Waiting for a first byte is a retry worth making: the upstream
            // may have been stuck. A stream that opened and then went silent is
            // indistinguishable from a model still reasoning, and a retry would
            // just repeat the whole wait.
            Self::TimedOut { phase, .. } => match phase {
                ProviderTimeoutPhase::InitialResponse => true,
                ProviderTimeoutPhase::StreamInactivity => false,
            },
            Self::Http { status, .. } | Self::Rejected { status, .. } => {
                is_retryable_status(*status)
            }
            Self::RateLimited { .. } => true,
            // An upstream error frame mid-stream (a routed provider's own 500,
            // arriving inside a 200). Coarse: this variant also carries a
            // wrong-content-type response, which a retry will not fix and
            // which costs one backoff before it is reported.
            Self::Protocol { .. } => true,
            Self::Configuration { .. } | Self::Unsupported { .. } | Self::ExtraBody { .. } => false,
        }
    }
}

/// Server faults, a request timeout and a rate limit are transient; every
/// other status says the request itself is wrong.
fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..600).contains(&status)
}

impl ProviderError {
    /// A stable slug for the variant, safe to log and to aggregate on.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Authentication { .. } => "authentication",
            Self::Transport { .. } => "transport",
            Self::TransportMessage { .. } => "transport_message",
            Self::TimedOut { .. } => "timed_out",
            Self::Http { .. } => "http",
            Self::Rejected { .. } => "rejected",
            Self::RateLimited { .. } => "rate_limited",
            Self::Protocol { .. } => "protocol",
            Self::Configuration { .. } => "configuration",
            Self::Unsupported { .. } => "unsupported",
            Self::ExtraBody { .. } => "extra_body",
        }
    }

    /// What may go in a default log line about this error: lifecycle
    /// metadata only (provider, status, phase, durations, byte counts).
    ///
    /// Never a free-text field, and never `Display` of a wrapped error. A
    /// rejection's message is read from the response body and a protocol
    /// message is the provider's error frame, so both are provider-controlled
    /// text; `reqwest`'s own `Display` ends with the request URL, which can
    /// carry a credential. The full text belongs behind
    /// [`payload_logging_enabled`], via `Display`.
    pub fn safe_detail(&self) -> String {
        match self {
            Self::Authentication {
                provider,
                credential,
            } => format!("provider={provider} credential={credential}"),
            Self::Transport { provider, source } => {
                format!("provider={provider} class={}", transport_class(source))
            }
            Self::TransportMessage { provider, .. }
            | Self::RateLimited { provider, .. }
            | Self::Configuration { provider, .. }
            | Self::Unsupported { provider, .. }
            | Self::ExtraBody { provider, .. } => format!("provider={provider}"),
            Self::TimedOut {
                provider,
                phase,
                timeout,
            } => format!(
                "provider={provider} phase={} timeout_secs={}",
                match phase {
                    ProviderTimeoutPhase::InitialResponse => "initial_response",
                    ProviderTimeoutPhase::StreamInactivity => "stream_inactivity",
                },
                timeout.as_secs()
            ),
            Self::Http {
                provider,
                status,
                body,
            } => format!(
                "provider={provider} status={status} body_bytes={}",
                body.len()
            ),
            Self::Rejected {
                provider,
                status,
                message,
                ..
            } => format!(
                "provider={provider} status={status} message_bytes={}",
                message.len()
            ),
            Self::Protocol { provider, message } => {
                format!("provider={provider} message_bytes={}", message.len())
            }
        }
    }
}

/// What kind of transport failure this was, from `reqwest`'s predicates rather
/// than its `Display`, which carries the request URL.
pub(crate) fn transport_class(error: &reqwest::Error) -> &'static str {
    if error.is_builder() {
        "builder"
    } else if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_decode() {
        "decode"
    } else if error.is_request() {
        "request"
    } else {
        "other"
    }
}

pub type Result<T> = std::result::Result<T, ProviderError>;

/// Whether conversation payloads may be written to the log.
///
/// Off unless `PLUTO_LOG_PAYLOADS` is set. Tool arguments, reasoning, assembled
/// calls, response chunks and the free text of a provider's error are the
/// conversation or provider-controlled content; a log holding them is a second
/// copy with different access rules from the workspace and a good chance of
/// being attached to a bug report. What stays on by default is lifecycle
/// metadata — which provider, which model, how many bytes, which finish
/// reason. For errors that is [`ProviderError::kind`] and
/// [`ProviderError::safe_detail`].
///
/// Read once: this is consulted per chunk.
pub fn payload_logging_enabled() -> bool {
    #[cfg(test)]
    if let Some(forced) = forced_payload_logging::get() {
        return forced;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PLUTO_LOG_PAYLOADS").is_some())
}

/// Lets a test choose the answer, since the real one is cached for the process
/// and a test that sets the variable after the first read proves nothing.
///
/// Process-wide, so a caller must hold it only inside
/// `log_capture::capture`, which serializes captures against each other.
#[cfg(test)]
pub(crate) mod forced_payload_logging {
    use std::sync::atomic::{AtomicU8, Ordering};

    static FORCED: AtomicU8 = AtomicU8::new(0);

    pub(super) fn get() -> Option<bool> {
        match FORCED.load(Ordering::SeqCst) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    pub(crate) struct Guard;

    pub(crate) fn force(enabled: bool) -> Guard {
        FORCED.store(if enabled { 2 } else { 1 }, Ordering::SeqCst);
        Guard
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            FORCED.store(0, Ordering::SeqCst);
        }
    }
}

/// Byte limits at the provider boundary.
///
/// Timeouts and token accounting do not cap memory: a malfunctioning or
/// hostile endpoint can send one enormous event, one enormous argument
/// string, or an enormous error page long before either control notices.
/// Backpressure bounds the number of queued events, not the size of one.
///
/// The numbers are chosen to be far above any legitimate traffic — a tool
/// call that writes a whole file is normal, an 8 MiB one is not — so hitting
/// one is evidence of a fault rather than of a large request.
pub mod limits {
    /// Whole streamed response, across every event.
    pub const RESPONSE_BYTES: usize = 64 * 1024 * 1024;
    /// Accumulated argument JSON for one tool call.
    pub const TOOL_CALL_ARGS_BYTES: usize = 8 * 1024 * 1024;
    /// Error body read for its message.
    pub const ERROR_BODY_BYTES: usize = 64 * 1024;
    /// Model catalog or metadata document.
    pub const CATALOG_BYTES: usize = 32 * 1024 * 1024;
}

// --------- Streaming ------------
#[derive(Debug)]
pub enum StreamEvent {
    // A chunk of text content
    TextChunk(String),

    // A chunk of Reasoning (CoT) text
    ReasoningChunk(String),

    /// A non-executable tool call while the provider is still assembling it.
    ///
    /// `name` is the complete name seen so far and can therefore be partial.
    /// Arguments deliberately do not cross this boundary: they can be large,
    /// secret-bearing, and are not valid until the completed [`ToolCalls`]
    /// event arrives. Consumers may use this only as a liveness signal.
    ToolCallDraft(ToolCallDraft),

    ToolCalls(Vec<ToolCall>),

    // Terminal event: stream is complete
    Done {
        stop_reason: StopReason,
        usage: Option<TokenUsage>,
    },

    // An error occurred mid-stream. It remains typed until the agent converts
    // it into a frontend-facing `AgentEvent::Error` string.
    Error(ProviderError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolCalls,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Every input token the request was billed for, cached ones included.
    /// Cache reads are a discount on these, not a separate pool, so summing
    /// `input_tokens` and `cached_input_tokens` would double-count.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The share of `input_tokens` served from cache, when the provider says.
    /// Zero means "no cache activity reported", which a provider that does not
    /// report caching at all is indistinguishable from — deliberately, since
    /// neither case gives us anything to act on.
    pub cached_input_tokens: u64,
    /// Input tokens written to cache on this request. Separate from
    /// `cached_input_tokens` because a run that writes the cache on every
    /// request and reads it on none is paying a premium for nothing, and that
    /// is invisible if the two are added together.
    pub cache_write_tokens: u64,
}

/// Per-request controls that are intentionally separate from a provider's
/// identity. A model picker may change reasoning effort without rebuilding the
/// endpoint or losing the active conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LlmRequestOptions {
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Stable identity for the conversation issuing this request, when the
    /// runner can provide one.
    pub conversation_id: Option<String>,
    /// Hard ceiling on the completion, in tokens, or `None` to leave it to the
    /// provider.
    ///
    /// Deliberately `None` for a turn request. Pluto's history budget reserves
    /// window space for the completion but declares no limit, and starting to
    /// declare one on user-facing turns would truncate long edits for every
    /// endpoint at once. The engine's own summarization prompt is the one
    /// caller that sets it: there the reservation is real, the output is prose
    /// of a known shape, and an unbounded summary defeats the purpose.
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct ToolCallId(String);

impl ToolCallId {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ToolCallId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for ToolCallId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub args: ToolCallArgs,
}

/// A tool call's argument string, classified once at the provider boundary.
///
/// A model can stop mid-argument and still report `finish_reason:
/// "tool_calls"`; one session was lost to a `write_file` call cut off at 1766
/// bytes. The tool layer rejected it correctly, but the string went into
/// durable history and was replayed on every later request, which the provider
/// then refused ("tool arguments must be a stringified JSON object") for good.
/// The type makes that replay unrepresentable: the only way to put arguments
/// on the wire is [`Self::wire`], and it never returns a malformed string.
///
/// Serde keeps the on-disk shape a bare string, so rows written before this
/// type existed load through the classifying `From<String>` and are repaired
/// without a migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallArgs {
    /// Parsed as a JSON object at the provider boundary.
    Object(String),
    /// Truncated or not an object. Never executed; encodes as `{}`.
    Malformed(String),
}

impl ToolCallArgs {
    /// The text a request payload carries for these arguments.
    pub fn wire(&self) -> &str {
        match self {
            Self::Object(text) => text,
            Self::Malformed(_) => "{}",
        }
    }

    /// What the model actually sent, for display and diagnostics.
    ///
    /// Not for a request payload: use [`Self::wire`]. An empty or
    /// whitespace-only original is reported as `{}`, since it is classified as
    /// the empty object.
    pub fn raw(&self) -> &str {
        match self {
            Self::Object(text) | Self::Malformed(text) => text,
        }
    }

    pub fn is_malformed(&self) -> bool {
        match self {
            Self::Object(_) => false,
            Self::Malformed(_) => true,
        }
    }
}

impl Default for ToolCallArgs {
    fn default() -> Self {
        Self::Object("{}".to_string())
    }
}

impl From<String> for ToolCallArgs {
    fn from(text: String) -> Self {
        // Providers send `""` for a tool that takes no arguments, and no
        // registered tool can parse it, so it is the empty object rather than
        // a malformed call.
        if text.trim().is_empty() {
            return Self::Object("{}".to_string());
        }
        match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) {
            Ok(_) => Self::Object(text),
            Err(_) => Self::Malformed(text),
        }
    }
}

impl From<&str> for ToolCallArgs {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

impl fmt::Display for ToolCallArgs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.raw())
    }
}

impl Serialize for ToolCallArgs {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.raw())
    }
}

impl<'de> Deserialize<'de> for ToolCallArgs {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// The provider-neutral, safe-to-display portion of an incrementally decoded
/// tool call.
///
/// This is deliberately not a [`ToolCall`]: a draft has no execution meaning,
/// may have only a partial name, and never carries arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallDraft {
    /// Provider-local position in the current response's tool-call list.
    pub index: u32,
    /// The tool name accumulated so far. May be partial.
    pub name: String,
    /// Bytes of argument JSON received so far — a size, never the content.
    ///
    /// The arguments themselves stay private until a complete `ToolCalls`
    /// event reaches the execution boundary; this is the one thing about them
    /// that crosses early, so a frontend can show progress on a call carrying
    /// a whole generated file instead of an unmoving spinner. It reveals the
    /// approximate size of a file the user is about to be shown in full
    /// anyway, which is why it is an acceptable exception and not a leak.
    pub args_bytes: usize,
}

pub type TokenStream = Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>;

/// The adapter's own SSE plumbing. `pub` because `openai` implements it and
/// that module is public for construction; it is not part of the
/// provider-neutral contract, which is [`LlmProvider`] and [`StreamEvent`].
pub trait SseStreamParser: Send + 'static {
    fn parse_event(&mut self, event: eventsource_stream::Event) -> Result<Vec<StreamEvent>>;

    /// What a closed connection means, when the stream ended without a
    /// terminal event.
    ///
    /// Transport EOF is not model completion, and treating it as one turned a
    /// dropped connection into an empty successful answer. Each adapter
    /// decides: an endpoint that legitimately omits `[DONE]` but did report a
    /// finish reason can answer with a terminal event; anything else is an
    /// interrupted stream and must say so.
    fn on_eof(&mut self) -> Result<Vec<StreamEvent>>;
}

#[async_trait]
pub trait LlmProvider: Named + Send + Sync + std::fmt::Debug {
    /// Lowest reasoning effort to use for an engine-owned summary request.
    ///
    /// Providers return an effort only when their model supports a reasoning
    /// parameter. The default keeps custom and non-reasoning providers out of
    /// that request shape.
    fn summary_reasoning_effort(&self) -> Option<ReasoningEffort> {
        None
    }

    // Returns a token stream
    async fn stream(
        &self,
        history: &[Message],
        tools: &[serde_json::Value],
        options: LlmRequestOptions,
    ) -> Result<TokenStream>;
}

pub type LlmProviderRegistry = Registry<dyn LlmProvider>;

/// The closed set of built-in, constructible providers.
///
/// Closed deliberately: this is the "which OpenAI-compatible endpoint" axis,
/// not an open plugin ABI. Adding a new built-in provider means adding one
/// variant and one arm in each of the `impl` blocks below — the compiler
/// finds every site through the exhaustive matches, rather than a stringly
/// typed comparison that can silently miss one.
///
/// `google` is deliberately absent: it was removed as a provider, and a
/// variant here would make it constructible again. Its bare-vs-catalog
/// handling stays hand-written in [`build_registry`] and [`register_catalog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Openrouter,
    Opencode,
    #[serde(rename = "opencode-go")]
    OpencodeGo,
    Lmstudio,
}

/// Every constructible built-in provider, in the order the unknown-provider
/// error lists them.
const PROVIDER_KINDS: [ProviderKind; 4] = [
    ProviderKind::Openrouter,
    ProviderKind::Opencode,
    ProviderKind::OpencodeGo,
    ProviderKind::Lmstudio,
];

/// A provider name that is not one of the closed [`ProviderKind`] variants.
///
/// The valid-kinds list is generated from [`ProviderKind::as_str`] rather
/// than hand-typed into the message, so it cannot drift the way the old
/// hard-coded error text once did — it named `google` after `google` had
/// already been removed as a provider.
#[derive(Debug, thiserror::Error)]
#[error(
    "unknown provider {found:?}; expected one of: {}",
    ProviderKind::joined_names()
)]
pub struct UnknownProviderKind {
    found: String,
}

impl ProviderKind {
    /// Every closed variant, for callers that need to check "does this
    /// config configure kind X" across all of them rather than one at a
    /// time — see `credential_environment`'s exhaustiveness test.
    pub fn all() -> [ProviderKind; PROVIDER_KINDS.len()] {
        PROVIDER_KINDS
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Openrouter => "openrouter",
            ProviderKind::Opencode => "opencode",
            ProviderKind::OpencodeGo => "opencode-go",
            ProviderKind::Lmstudio => "lmstudio",
        }
    }

    /// The valid provider names, comma-joined, for error messages.
    fn joined_names() -> String {
        PROVIDER_KINDS
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Environment variable this provider's credential is read from.
    ///
    /// Named once and used both to read the key and to hide it, so a provider
    /// cannot start reading a secret without that secret also becoming
    /// something tools are denied.
    pub(crate) fn credential_env(self) -> &'static str {
        match self {
            ProviderKind::Openrouter => "OPENROUTER_API_KEY",
            ProviderKind::Opencode => "OPENCODE_API_KEY",
            ProviderKind::OpencodeGo => "OPENCODE_GO_API_KEY",
            ProviderKind::Lmstudio => "DUMMY_KEY",
        }
    }

    /// Default API root, normalized by [`chat_completions_url`] at
    /// construction — never the completions URL itself, so there is one form
    /// to reason about and one place that appends the path.
    pub(crate) fn default_base_url(self) -> &'static str {
        match self {
            ProviderKind::Openrouter => "https://openrouter.ai/api/v1",
            ProviderKind::Opencode => "https://opencode.ai/zen/v1",
            ProviderKind::OpencodeGo => "https://opencode.ai/inference/go/v1",
            ProviderKind::Lmstudio => "http://localhost:1234/v1",
        }
    }

    /// Credential to use when [`Self::credential_env`] is unset, if any.
    ///
    /// Only `lmstudio` has one: a local server authenticates with anything,
    /// so a missing `DUMMY_KEY` is not an error the way a missing
    /// `OPENROUTER_API_KEY` is.
    fn anonymous_fallback(self) -> Option<&'static str> {
        match self {
            ProviderKind::Lmstudio => Some("lm-studio"),
            ProviderKind::Openrouter | ProviderKind::Opencode | ProviderKind::OpencodeGo => None,
        }
    }

    /// Build the provider instance for this kind from a bare
    /// `[providers.<kind>]` section: its endpoint override, its model, and the
    /// key it declared inline, if any.
    ///
    /// The single factory both the catalog path and the bare-section path go
    /// through, so credential lookup and endpoint normalization cannot drift
    /// between two independently built providers.
    pub(crate) fn build_with_key(
        self,
        client: &reqwest::Client,
        endpoint: &EndpointConfig,
        credentials: &Credentials,
    ) -> Result<Arc<dyn LlmProvider>> {
        let descriptor = ModelDescriptor {
            wire_model: endpoint.model.clone(),
            // A model in a bare provider section is an explicit configured
            // agent target. It has no catalog response to classify, so retain
            // the historical runtime behavior for this path; discovered
            // catalog entries are gated separately before registration.
            tool_support: crate::config::CapabilityEvidence::Supported,
            ..ModelDescriptor::default()
        };
        self.build_for_model(client, Some(endpoint), &descriptor, credentials)
    }

    /// `endpoint` is this kind's `[providers.<kind>]` section, if it has one:
    /// its base URL, credential and `extra_body` all come from there.
    pub(crate) fn build_for_model(
        self,
        client: &reqwest::Client,
        endpoint: Option<&EndpointConfig>,
        descriptor: &ModelDescriptor,
        credentials: &Credentials,
    ) -> Result<Arc<dyn LlmProvider>> {
        let key = endpoint
            .and_then(|endpoint| endpoint.api_key.clone())
            .map(Ok)
            .unwrap_or_else(|| {
                resolve_credential(
                    self.as_str(),
                    endpoint
                        .and_then(|endpoint| endpoint.api_key_env.as_deref())
                        .unwrap_or_else(|| self.credential_env()),
                    credentials,
                    self.anonymous_fallback(),
                )
            })?;
        let base_url = endpoint
            .and_then(|endpoint| endpoint.base_url.as_deref())
            .unwrap_or_else(|| self.default_base_url());
        let provider =
            openai_compatible_for_model(client.clone(), base_url, key, self.as_str(), descriptor);
        let provider = match self {
            ProviderKind::OpencodeGo => provider.with_opencode_session_header(),
            ProviderKind::Openrouter | ProviderKind::Opencode | ProviderKind::Lmstudio => provider,
        };
        Ok(Arc::new(with_extra_body(
            provider,
            validated_extra_body(self.as_str(), endpoint)?.as_ref(),
        )))
    }
}

impl std::str::FromStr for ProviderKind {
    type Err = UnknownProviderKind;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        PROVIDER_KINDS
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| UnknownProviderKind {
                found: value.to_string(),
            })
    }
}

impl TryFrom<&str> for ProviderKind {
    type Error = UnknownProviderKind;

    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        <Self as std::str::FromStr>::from_str(value)
    }
}

/// Whether `kind` can actually be constructed by this config — either
/// through its bare `[providers.<kind>]` section or through a `[models.*]`
/// catalog entry naming it.
///
/// This is the single place that has to know about both ways a provider
/// becomes live. [`credential_environment`] and [`build_registry`] /
/// [`register_catalog`] must never independently decide "is this provider
/// configured" — if the two disagree, a credential is read by the process
/// without being excluded from tool environments.
fn provider_kind_is_configured(
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelDescriptor>,
    kind: ProviderKind,
) -> bool {
    endpoint_config(config, kind).is_some()
        || models.values().any(|entry| entry.provider == kind.as_str())
}

/// The credential variables the configured providers read — from a bare
/// `[providers.x]` section *or* from a `[models.*]` catalog entry naming the
/// provider, since [`register_catalog`] builds a provider from either.
///
/// Tools run with these removed from their environment, so a shell command
/// cannot echo back the key this process authenticates with. Derived by
/// filtering the closed [`PROVIDER_KINDS`] list through
/// [`provider_kind_is_configured`] rather than building two separate
/// "configured" lists (bare vs. catalog) and unioning them — iterating the
/// exhaustive kind list once means a new `ProviderKind` variant is
/// automatically covered here the moment `provider_kind_is_configured`
/// handles it.
///
/// A built-in kind contributes *both* its default variable and any
/// `api_key_env` override its section declares. Authentication reads only one
/// of the two — [`ProviderKind::build_for_model`] takes the override when it
/// is present — but which one it reads depends on config that can be edited
/// and reloaded mid-session, and hiding a credential variable the process
/// does not currently read costs nothing. Hiding only the default is what let
/// `api_key_env = "MY_TOKEN"` authenticate the engine while leaving `MY_TOKEN`
/// readable by `bash`.
///
/// The result is sorted and deduplicated: two configured routes may name the
/// same variable, and `bash` removes each name once regardless of order.
pub fn credential_environment(
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelDescriptor>,
) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for kind in PROVIDER_KINDS
        .into_iter()
        .filter(|kind| provider_kind_is_configured(config, models, *kind))
    {
        names.insert(kind.credential_env().to_string());
        if let Some(endpoint) = endpoint_config(config, kind)
            && let Some(override_env) = &endpoint.api_key_env
        {
            names.insert(override_env.clone());
        }
    }
    // Custom endpoints only. A retired section's variable is deliberately not
    // hidden: this list exists so a tool cannot echo back a key *this process
    // authenticates with*, and nothing dials a retired provider. Stated
    // because the omission is otherwise indistinguishable from an oversight.
    names.extend(custom_endpoints(config).map(|(name, provider)| provider_key_env(name, provider)));
    names.into_iter().collect()
}

/// Point an OpenAI-compatible base URL at its chat-completions endpoint, so a
/// config may give either form.
///
/// Public because every entry point has to agree on it. `pluto run` built its
/// provider from the raw value instead, so the same `base_url` that worked in
/// the TUI produced a 404 from a bare API root — and the 404 arrived as an HTML
/// page, which is not a diagnosis.
pub fn chat_completions_url(base_url: &str) -> String {
    if base_url.ends_with("/chat/completions") {
        base_url.to_string()
    } else {
        format!("{}/chat/completions", base_url.trim_end_matches('/'))
    }
}

/// Provider-neutral routing selected from the shared model catalog.
///
/// The TUI and headless entry points both need this small answer — which
/// configured endpoint serves a model, what wire model it expects, and which
/// environment variable names its credential. Keeping the selection here
/// prevents the CLI from re-implementing built-in defaults, custom endpoint
/// validation, and retired-provider handling beside the provider factory.
/// Credentials are deliberately not part of this DTO; resolution happens at
/// the process boundary through [`resolve_credential_for_endpoint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredEndpoint {
    pub provider_id: String,
    pub model: String,
    pub base_url: String,
    pub api_key_env: String,
    /// The endpoint's validated `extra_body`. Carried here so headless runs,
    /// which build their provider from this DTO, send the same request body as
    /// the interactive runtime.
    pub extra_body: Option<openai::ExtraBody>,
}

/// Resolve one model id through the same catalog and endpoint rules used by
/// the interactive runtime.
///
/// `models` is supplied by the host because the merged catalog may include a
/// disk cache; the provider layer owns how a selected descriptor maps to an
/// endpoint, not where that cache came from.
pub fn resolve_configured_endpoint(
    config: &crate::config::EngineConfig,
    models: &BTreeMap<String, ModelDescriptor>,
    model_id: &str,
) -> Result<ConfiguredEndpoint> {
    let descriptor = models
        .get(model_id)
        .ok_or_else(|| ProviderError::Configuration {
            provider: model_id.to_string(),
            message: "model is not present in the configured catalog".to_string(),
        })?;
    if !descriptor.is_agent_eligible() {
        return Err(ProviderError::Configuration {
            provider: model_id.to_string(),
            message: format!(
                "{}; agent tool calls require [models.{model_id:?}] supports_tools = true after verifying the endpoint",
                descriptor.tool_support_label()
            ),
        });
    }
    if descriptor.wire_model.is_empty() {
        return Err(ProviderError::Configuration {
            provider: model_id.to_string(),
            message: "model has no wire identifier".to_string(),
        });
    }

    match classify_endpoint(&descriptor.provider) {
        EndpointKind::BuiltIn(kind) => {
            let endpoint = config.providers.get(kind.as_str());
            Ok(ConfiguredEndpoint {
                provider_id: descriptor.provider.clone(),
                model: descriptor.wire_model.clone(),
                base_url: endpoint
                    .and_then(|config| config.base_url.clone())
                    .unwrap_or_else(|| kind.default_base_url().to_string()),
                api_key_env: endpoint
                    .and_then(|config| config.api_key_env.clone())
                    .unwrap_or_else(|| kind.credential_env().to_string()),
                extra_body: validated_extra_body(kind.as_str(), endpoint)?,
            })
        }
        EndpointKind::Retired(provider) => Err(ProviderError::Unsupported {
            provider: provider.to_string(),
            message: format!(
                "model {model_id:?} names a provider that is not implemented; point it at a supported provider"
            ),
        }),
        EndpointKind::Custom(provider) => {
            let endpoint =
                config
                    .providers
                    .get(provider)
                    .ok_or_else(|| ProviderError::Configuration {
                        provider: provider.to_string(),
                        message: "model names an endpoint that is not configured".to_string(),
                    })?;
            if endpoint.provider_type != "openai" {
                return Err(ProviderError::Unsupported {
                    provider: provider.to_string(),
                    message: format!(
                        "type {:?}; only \"openai\" is implemented",
                        endpoint.provider_type
                    ),
                });
            }
            let base_url =
                endpoint
                    .base_url
                    .clone()
                    .ok_or_else(|| ProviderError::Configuration {
                        provider: provider.to_string(),
                        message: "missing base_url".to_string(),
                    })?;
            Ok(ConfiguredEndpoint {
                provider_id: provider.to_string(),
                model: descriptor.wire_model.clone(),
                base_url,
                api_key_env: provider_key_env(provider, endpoint),
                extra_body: validated_extra_body(provider, Some(endpoint))?,
            })
        }
    }
}

/// Resolve a configured endpoint's credential without exposing the lookup
/// policy to frontends. Inline configuration wins, then the environment, then
/// the credentials file; only the built-in provider with an anonymous local
/// endpoint gets a final fallback.
pub fn resolve_credential_for_endpoint(
    provider: &str,
    api_key_env: &str,
    configured: Option<&SecretString>,
    credentials: &Credentials,
) -> Result<SecretString> {
    if let Some(key) = configured {
        return Ok(key.clone());
    }
    let anonymous_fallback = ProviderKind::try_from(provider)
        .ok()
        .and_then(ProviderKind::anonymous_fallback);
    resolve_credential(provider, api_key_env, credentials, anonymous_fallback)
}

/// Build an OpenAI-compatible provider from an already-resolved base URL,
/// model, and credential.
///
/// The one place that pairs [`chat_completions_url`] normalization with
/// `OpenAiCompatibleProvider` construction. [`ProviderKind::build`] calls it
/// for the three built-in kinds; `pluto run`'s `--base-url`/`--api-key-env`
/// runtime calls it directly, since that endpoint is arbitrary and does not
/// name one of the closed [`ProviderKind`] variants.
pub fn openai_compatible(
    client: reqwest::Client,
    base_url: &str,
    model: String,
    api_key: SecretString,
    name: &'static str,
) -> openai::OpenAiCompatibleProvider {
    openai::OpenAiCompatibleProvider::new(
        client,
        chat_completions_url(base_url),
        model,
        api_key,
        name,
    )
}

/// Build a provider bound to one catalog entry, carrying that entry's
/// capabilities.
///
/// The capabilities travel with the provider instance rather than being
/// re-derived at request time. One instance serves exactly one model (see
/// [`register_catalog`]), so "what this model accepts" is a property of the
/// instance, and there is no request-time branch left to get wrong.
pub fn openai_compatible_for_model(
    client: reqwest::Client,
    base_url: &str,
    api_key: SecretString,
    name: &'static str,
    descriptor: &ModelDescriptor,
) -> openai::OpenAiCompatibleProvider {
    openai::OpenAiCompatibleProvider::new(
        client,
        chat_completions_url(base_url),
        descriptor.wire_model.clone(),
        api_key,
        name,
    )
    .with_reasoning_key(descriptor.reasoning_key.clone())
    .with_reasoning_style(descriptor.reasoning_style)
    .with_summary_reasoning_effort(&descriptor.support_efforts)
    .with_tool_support(descriptor.is_agent_eligible())
}

/// An endpoint's `extra_body`, validated against the fields the adapter
/// computes. The one place a configured table becomes an [`openai::ExtraBody`],
/// so no construction path can skip the check.
fn validated_extra_body(
    provider: &str,
    endpoint: Option<&EndpointConfig>,
) -> Result<Option<openai::ExtraBody>> {
    endpoint
        .and_then(|endpoint| endpoint.extra_body.as_ref())
        .map(|table| {
            openai::ExtraBody::try_from(table).map_err(|reason| ProviderError::ExtraBody {
                provider: provider.to_string(),
                reason,
            })
        })
        .transpose()
}

fn with_extra_body(
    provider: openai::OpenAiCompatibleProvider,
    extra_body: Option<&openai::ExtraBody>,
) -> openai::OpenAiCompatibleProvider {
    match extra_body {
        Some(extra_body) => provider.with_extra_body(extra_body.clone()),
        None => provider,
    }
}

/// The `[providers.<kind>]` section matching a [`ProviderKind`], if the
/// config has one — the source of a base URL override for the bare path.
fn endpoint_config(config: &ProvidersConfig, kind: ProviderKind) -> Option<&EndpointConfig> {
    config.get(kind.as_str())
}

/// What a provider name means, decided once.
///
/// Three consumers need this answer — the registry builder, the catalog
/// registrar, and the credential-hiding list — and before this they each
/// answered it themselves, two of them with a bare `== "google"`. The enum is
/// matched exhaustively (no `_` arm), so retiring another provider is a
/// compile error at every site that has an opinion about it, rather than a
/// string comparison someone forgets to add in one of three places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndpointKind<'a> {
    /// A closed built-in: base URL, credential variable and anonymous
    /// fallback all come from the kind.
    BuiltIn(ProviderKind),
    /// A provider Pluto implemented once and does not any more. The section
    /// still parses — people have them in configs written years ago — but it
    /// is neither constructible nor a generic endpoint: dialing whatever a
    /// stale `[providers.google]` contains is not what its author asked for.
    Retired(&'a str),
    /// Anything else: an OpenAI-compatible endpoint that carries its own base
    /// URL and credential variable.
    Custom(&'a str),
}

/// The single place a `[providers.<name>]` key becomes a typed thing.
///
/// The retired list lives here and nowhere else.
pub(crate) fn classify_endpoint(name: &str) -> EndpointKind<'_> {
    if let Ok(kind) = ProviderKind::try_from(name) {
        return EndpointKind::BuiltIn(kind);
    }
    match name {
        "google" => EndpointKind::Retired(name),
        other => EndpointKind::Custom(other),
    }
}

/// The declared sections that carry their own base URL and credential
/// variable, rather than inheriting defaults from a [`ProviderKind`].
fn custom_endpoints(config: &ProvidersConfig) -> impl Iterator<Item = (&str, &EndpointConfig)> {
    config
        .iter()
        .filter(|(name, _)| matches!(classify_endpoint(name), EndpointKind::Custom(_)))
}

fn provider_key(
    name: &str,
    config: &EndpointConfig,
    credentials: &Credentials,
) -> Result<SecretString> {
    if let Some(key) = &config.api_key {
        return Ok(key.clone());
    }
    resolve_credential(name, &provider_key_env(name, config), credentials, None)
}

/// Where a provider's API key comes from, in order:
///
/// 1. the environment variable — a shell export is how a person overrides a
///    stored key for one run, or points at a second account, and an override
///    that loses to a file on disk is not an override;
/// 2. `~/.pluto/credentials.toml` — what `/provider add` wrote;
/// 3. the provider's anonymous fallback, where it has one (only `lmstudio`:
///    a local server authenticates with anything).
///
/// A `[providers.x] api_key` in the config outranks all three, and is handled
/// by the callers that have the config — it is the most explicit statement
/// available, even though it is the one place a key should not be.
fn resolve_credential(
    provider: &str,
    env_name: &str,
    credentials: &Credentials,
    anonymous_fallback: Option<&str>,
) -> Result<SecretString> {
    if let Ok(key) = std::env::var(env_name) {
        return Ok(SecretString::from(key));
    }
    if let Some(key) = credentials.get(provider) {
        return Ok(SecretString::from(key));
    }
    anonymous_fallback
        .map(SecretString::from)
        .ok_or_else(|| ProviderError::Authentication {
            provider: provider.to_string(),
            credential: env_name.to_string(),
        })
}

fn provider_key_env(name: &str, config: &EndpointConfig) -> String {
    config
        .api_key_env
        .clone()
        .unwrap_or_else(|| format!("{}_API_KEY", name.to_ascii_uppercase()))
}

/// One provider that was declared and is not in the registry, and why.
///
/// A failure is reported rather than returned because a config may declare
/// several providers and they fail independently: one `[providers.x]` missing
/// its `base_url` must not discard the working endpoints beside it. Running on
/// the providers that *are* usable and saying which one was left out is a
/// strictly better answer than aborting the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    /// The `[providers.*]` section or `[models.*]` id that could not be built.
    pub name: String,
    /// The reason, already rendered — it names the section and what is missing,
    /// which is the whole remedy.
    pub reason: String,
}

impl ProviderFailure {
    fn new(name: impl Into<String>, error: &ProviderError) -> Self {
        Self {
            name: name.into(),
            reason: error.to_string(),
        }
    }
}

/// Everything [`build_registry`] could construct, and everything it could not.
///
/// Deliberately not a `Result`: "some providers work and some do not" is the
/// ordinary state of a config that has been edited over time, not an error.
/// The caller decides what an empty registry means — for the TUI it means
/// onboarding, for `pluto run` it means the run cannot proceed.
#[derive(Debug)]
pub struct RegistryBuild {
    pub registry: LlmProviderRegistry,
    pub failures: Vec<ProviderFailure>,
}

impl RegistryBuild {
    /// Whether nothing at all can be talked to.
    pub fn is_empty(&self) -> bool {
        self.registry.is_empty()
    }

    /// The failure reasons, one per line, for a caller that has one message to
    /// spend on them.
    pub fn reasons(&self) -> impl Iterator<Item = &str> {
        self.failures.iter().map(|failure| failure.reason.as_str())
    }
}

fn register_additional_catalog(
    registry: &mut LlmProviderRegistry,
    client: &reqwest::Client,
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelDescriptor>,
    credentials: &Credentials,
    failures: &mut Vec<ProviderFailure>,
) {
    for (provider_name, provider_config) in custom_endpoints(config) {
        if provider_config.provider_type != "openai" {
            failures.push(ProviderFailure::new(
                provider_name,
                &ProviderError::Unsupported {
                    provider: provider_name.to_string(),
                    message: format!(
                        "type {:?}; only \"openai\" is implemented",
                        provider_config.provider_type
                    ),
                },
            ));
            continue;
        }
        let key = match provider_key(provider_name, provider_config, credentials) {
            Ok(key) => key,
            Err(error) => {
                failures.push(ProviderFailure::new(provider_name, &error));
                continue;
            }
        };
        let Some(base_url) = provider_config.base_url.as_deref() else {
            failures.push(ProviderFailure::new(
                provider_name,
                &ProviderError::Configuration {
                    provider: provider_name.to_string(),
                    message: "missing base_url".to_string(),
                },
            ));
            continue;
        };
        // Validated once per endpoint, before any of its models are built: a
        // bad table makes this endpoint unusable, and only this one.
        let extra_body = match validated_extra_body(provider_name, Some(provider_config)) {
            Ok(extra_body) => extra_body,
            Err(error) => {
                failures.push(ProviderFailure::new(provider_name, &error));
                continue;
            }
        };
        let entries = models
            .iter()
            .filter(|(_, entry)| entry.provider == *provider_name)
            .collect::<Vec<_>>();
        if entries.is_empty() && !provider_config.model.is_empty() {
            let descriptor = ModelDescriptor {
                wire_model: provider_config.model.clone(),
                ..ModelDescriptor::default()
            };
            let provider = openai_compatible_for_model(
                client.clone(),
                base_url,
                key.clone(),
                "openai-compatible",
                &descriptor,
            );
            registry.register(
                provider_name.to_string(),
                Arc::new(with_extra_body(provider, extra_body.as_ref())),
            );
            continue;
        }
        for (id, descriptor) in entries {
            // Unknown and explicitly unsupported entries stay visible in the
            // catalog, but cannot become a runtime agent provider until an
            // adapter or an explicit `[models.*] supports_tools = true`
            // override proves that the request shape is accepted.
            if !descriptor.is_agent_eligible() {
                continue;
            }
            let provider = openai_compatible_for_model(
                client.clone(),
                base_url,
                key.clone(),
                "openai-compatible",
                descriptor,
            );
            registry.register(
                id.clone(),
                Arc::new(with_extra_body(provider, extra_body.as_ref())),
            );
        }
    }
}

/// Build one provider instance per catalog entry and register it under the
/// entry's id.
///
/// Registering by id rather than by `Named::name` is what lets one endpoint
/// serve several models: a provider instance is bound to a single model, so
/// "three OpenRouter models" is three instances that differ only in the model
/// they ask for. The id is the name a person writes in `default_model`.
///
/// A catalog entry's base URL comes from the matching `[providers.<kind>]`
/// section if one exists, so an entry naming `provider = "opencode"` reuses a
/// configured `[providers.opencode]` endpoint override rather than always
/// falling back to the public default.
fn register_catalog(
    registry: &mut LlmProviderRegistry,
    client: &reqwest::Client,
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelDescriptor>,
    credentials: &Credentials,
    failures: &mut Vec<ProviderFailure>,
) {
    for (id, entry) in models {
        // Eligibility is shared with completion and picker selection. Keeping
        // this guard at the registry boundary prevents a direct command from
        // bypassing the UI's disabled state.
        if !entry.is_agent_eligible() {
            continue;
        }
        let kind = match classify_endpoint(&entry.provider) {
            EndpointKind::BuiltIn(kind) => kind,
            // Reported with its own message rather than through the generic
            // unknown-provider branch, whose list of valid names no longer
            // mentions a retired provider and would therefore be misleading.
            EndpointKind::Retired(provider) => {
                failures.push(ProviderFailure::new(
                    id,
                    &ProviderError::Unsupported {
                        provider: provider.to_string(),
                        message: format!(
                            "model {id:?} names a provider that is not implemented; point it at a supported provider"
                        ),
                    },
                ));
                continue;
            }
            // A declared custom section owns its own name: it is registered by
            // `register_additional_catalog`, which knows its base URL. One
            // that is *not* declared has no endpoint to dial, and falls
            // through to the unknown-provider report below.
            EndpointKind::Custom(provider) if config.has_endpoint(provider) => continue,
            EndpointKind::Custom(provider) => {
                failures.push(ProviderFailure::new(
                    id,
                    &ProviderError::Unsupported {
                        provider: provider.to_string(),
                        message: format!(
                            "model {id:?} names {}",
                            UnknownProviderKind {
                                found: provider.to_string()
                            }
                        ),
                    },
                ));
                continue;
            }
        };
        match kind.build_for_model(client, endpoint_config(config, kind), entry, credentials) {
            Ok(provider) => registry.register(id.clone(), provider),
            Err(error) => failures.push(ProviderFailure::new(id, &error)),
        }
    }
}

/// Build every provider the config declares.
///
/// Infallible by construction: each declared endpoint and each catalog entry
/// is built independently, and one that cannot be built is recorded in
/// [`RegistryBuild::failures`] rather than discarding the ones that can. A
/// caller that needs a provider checks [`RegistryBuild::is_empty`].
pub async fn build_registry(
    config: &ProvidersConfig,
    models: &BTreeMap<String, ModelDescriptor>,
    credentials: &Credentials,
) -> RegistryBuild {
    let mut registry: LlmProviderRegistry = Registry::new();
    let mut failures = Vec::new();
    let client = reqwest::Client::new();

    for (name, endpoint) in config.iter() {
        let kind = match classify_endpoint(name) {
            EndpointKind::BuiltIn(kind) => kind,
            // A warning, not a failure: an unreferenced retired section is
            // dead configuration, and refusing to start over it breaks
            // sessions that never asked for that provider. The case that *is*
            // reported — a catalog entry naming it, i.e. someone actually
            // trying to use it — is handled in `register_catalog`, at the
            // point of use.
            EndpointKind::Retired(name) => {
                tracing::warn!(
                    provider = %name,
                    "[providers.{name}] is configured but that provider is not implemented; \
                     the section is ignored. Remove it from your config to silence this."
                );
                continue;
            }
            // Registered by `register_additional_catalog`, which knows to
            // require its base URL.
            EndpointKind::Custom(_) => continue,
        };
        // A section without a model is an endpoint override for the catalog,
        // not a selectable provider of its own: there is nothing to ask for.
        // Built before the emptiness check so a credential error still
        // surfaces on a section that names a model.
        if endpoint.model.is_empty() {
            continue;
        }
        match kind.build_with_key(&client, endpoint, credentials) {
            Ok(provider) => registry.add(provider),
            Err(error) => failures.push(ProviderFailure::new(name, &error)),
        }
    }

    // Registered last so a catalog id always wins over a bare provider name
    // that happens to collide with it.
    register_catalog(
        &mut registry,
        &client,
        config,
        models,
        credentials,
        &mut failures,
    );
    register_additional_catalog(
        &mut registry,
        &client,
        config,
        models,
        credentials,
        &mut failures,
    );

    RegistryBuild { registry, failures }
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    /// A unique variable name per assertion. These tests read the process
    /// environment, which the whole test binary shares, so a fixed name would
    /// make them depend on each other's ordering.
    fn env_name(suffix: &str) -> String {
        format!("PLUTO_CREDENTIAL_TEST_{suffix}")
    }

    fn stored(provider: &str, key: &str) -> Credentials {
        let mut credentials = Credentials::default();
        credentials.set(provider, key);
        credentials
    }

    /// A shell export is how a person points one run at a second account. An
    /// override that loses to a file on disk is not an override.
    #[test]
    fn the_environment_outranks_a_stored_key() {
        let name = env_name("ENV_WINS");
        // SAFETY: single-threaded within this test, and the variable name is
        // unique to it, so no concurrently running test reads it.
        unsafe { std::env::set_var(&name, "from-env") };

        let resolved = resolve_credential(
            "openrouter",
            &name,
            &stored("openrouter", "from-file"),
            None,
        );

        unsafe { std::env::remove_var(&name) };
        assert_eq!(resolved.unwrap().expose(), "from-env");
    }

    #[test]
    fn a_stored_key_is_used_when_the_environment_is_unset() {
        let resolved = resolve_credential(
            "openrouter",
            &env_name("UNSET"),
            &stored("openrouter", "from-file"),
            None,
        );

        assert_eq!(resolved.unwrap().expose(), "from-file");
    }

    /// A stored key for a *different* provider must not satisfy this one.
    #[test]
    fn a_stored_key_is_matched_by_provider() {
        let resolved = resolve_credential(
            "openrouter",
            &env_name("WRONG_PROVIDER"),
            &stored("opencode", "from-file"),
            None,
        );

        assert!(matches!(
            resolved,
            Err(ProviderError::Authentication { .. })
        ));
    }

    #[test]
    fn the_anonymous_fallback_applies_last() {
        let resolved = resolve_credential(
            "lmstudio",
            &env_name("ANONYMOUS"),
            &Credentials::default(),
            Some("lm-studio"),
        );

        assert_eq!(resolved.unwrap().expose(), "lm-studio");
    }

    /// The error names the variable to export, which is the only actionable
    /// thing about a missing credential.
    #[test]
    fn a_missing_credential_names_the_variable() {
        let name = env_name("MISSING");

        let error = resolve_credential("openrouter", &name, &Credentials::default(), None)
            .expect_err("no credential is available");

        assert!(error.to_string().contains(&name), "{error}");
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    fn catalog(entries: &[(&str, &str, &str)]) -> BTreeMap<String, ModelDescriptor> {
        entries
            .iter()
            .map(|(id, provider, model)| {
                (
                    (*id).to_string(),
                    ModelDescriptor {
                        id: (*id).to_string(),
                        provider: (*provider).to_string(),
                        wire_model: (*model).to_string(),
                        tool_support: crate::config::CapabilityEvidence::Supported,
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    /// One endpoint, several models: each catalog entry becomes its own
    /// provider instance registered under the entry's id, since an instance is
    /// bound to a single model.
    ///
    /// Uses lmstudio because a local server authenticates with anything, so the
    /// registration is exercised without a test mutating process environment
    /// that its neighbours read.
    #[test]
    fn catalog_registers_one_instance_per_model_id() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "lmstudio",
            EndpointConfig {
                model: "local-model".to_string(),
                base_url: Some("http://localhost:1234/v1".to_string()),
                ..Default::default()
            },
        );
        let models = catalog(&[
            ("local/small", "lmstudio", "qwen-small"),
            ("local/large", "lmstudio", "qwen-large"),
        ]);

        let mut registry: LlmProviderRegistry = Registry::new();
        let mut failures = Vec::new();
        register_catalog(
            &mut registry,
            &reqwest::Client::new(),
            &config,
            &models,
            &Credentials::default(),
            &mut failures,
        );

        assert!(failures.is_empty(), "{failures:?}");
        assert!(registry.get("local/small").is_some());
        assert!(registry.get("local/large").is_some());
        assert_eq!(registry.values().count(), 2);
    }

    #[test]
    fn opencode_go_catalog_entry_uses_its_subscription_credential_and_route() {
        let models = catalog(&[("opencode-go/gpt-5.6-luna", "opencode-go", "gpt-5.6-luna")]);
        let mut credentials = Credentials::default();
        credentials.set("opencode-go", "go-key");
        let mut registry: LlmProviderRegistry = Registry::new();
        let mut failures = Vec::new();

        register_catalog(
            &mut registry,
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
            &credentials,
            &mut failures,
        );

        assert!(failures.is_empty(), "{failures:?}");
        assert!(registry.get("opencode-go/gpt-5.6-luna").is_some());
        assert_eq!(
            ProviderKind::try_from("opencode-go")
                .expect("OpenCode Go is a built-in")
                .default_base_url(),
            "https://opencode.ai/inference/go/v1"
        );
    }

    /// An endpoint with no anonymous fallback is reported with the name of the
    /// variable to set, rather than building a provider that 401s on the first
    /// turn — and rather than taking the rest of the registry down with it.
    #[test]
    fn a_catalog_entry_without_its_credential_names_the_variable() {
        // Only meaningful when the ambient environment has no key; a developer
        // machine with one configured is not a failing test.
        if std::env::var(ProviderKind::Opencode.credential_env()).is_ok() {
            return;
        }
        let models = catalog(&[(
            "opencode/deepseek-v4-flash-free",
            "opencode",
            "deepseek-v4-flash-free",
        )]);
        let mut failures = Vec::new();
        register_catalog(
            &mut Registry::new(),
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
            &Credentials::default(),
            &mut failures,
        );
        let reason = failures
            .first()
            .map(|failure| failure.reason.clone())
            .unwrap_or_default();
        assert!(
            reason.contains(ProviderKind::Opencode.credential_env()),
            "{reason}"
        );
    }

    /// A typo in `provider` is reported against the entry that carries it, and
    /// the entry is left out of the registry — it must not silently produce an
    /// id the session cannot dial.
    #[test]
    fn catalog_reports_an_unknown_provider_against_its_entry() {
        let models = catalog(&[("some/model", "openai", "gpt-4")]);
        let mut registry: LlmProviderRegistry = Registry::new();
        let mut failures = Vec::new();
        register_catalog(
            &mut registry,
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
            &Credentials::default(),
            &mut failures,
        );
        assert!(registry.get("some/model").is_none());
        let failure = failures.first().expect("the bad entry is reported");
        assert_eq!(failure.name, "some/model");
        assert!(failure.reason.contains("some/model"), "{failure:?}");
        assert!(failure.reason.contains("openrouter"), "{failure:?}");
    }

    #[test]
    fn base_url_reaches_chat_completions_from_either_form() {
        assert_eq!(
            chat_completions_url("https://opencode.ai/zen/v1"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://opencode.ai/zen/v1/"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://opencode.ai/zen/v1/chat/completions"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
    }

    #[test]
    fn configured_endpoint_resolution_uses_custom_endpoint_details() {
        let mut config = crate::config::EngineConfig::default();
        config.providers.insert(
            "proxy",
            EndpointConfig {
                base_url: Some("https://proxy.example/v1".to_string()),
                api_key_env: Some("PROXY_TOKEN".to_string()),
                ..Default::default()
            },
        );
        let models = catalog(&[("proxy/model", "proxy", "wire-model")]);

        let endpoint = resolve_configured_endpoint(&config, &models, "proxy/model")
            .expect("the configured custom endpoint resolves");

        assert_eq!(endpoint.provider_id, "proxy");
        assert_eq!(endpoint.model, "wire-model");
        assert_eq!(endpoint.base_url, "https://proxy.example/v1");
        assert_eq!(endpoint.api_key_env, "PROXY_TOKEN");
    }

    #[test]
    fn configured_endpoint_resolution_reports_a_missing_catalog_entry() {
        let error = resolve_configured_endpoint(
            &crate::config::EngineConfig::default(),
            &BTreeMap::new(),
            "missing/model",
        )
        .expect_err("an unlisted model must not fall back to runtime defaults");

        assert!(
            matches!(error, ProviderError::Configuration { .. }),
            "unexpected error: {error}"
        );
        assert!(error.to_string().contains("missing/model"));
    }

    #[test]
    fn configured_endpoint_resolution_rejects_unknown_tool_support() {
        let mut config = crate::config::EngineConfig::default();
        config.providers.insert(
            "proxy",
            EndpointConfig {
                base_url: Some("https://proxy.example/v1".to_string()),
                api_key_env: Some("PROXY_TOKEN".to_string()),
                ..Default::default()
            },
        );
        let models = BTreeMap::from([(
            "proxy/model".to_string(),
            ModelDescriptor {
                id: "proxy/model".to_string(),
                provider: "proxy".to_string(),
                wire_model: "wire-model".to_string(),
                ..Default::default()
            },
        )]);

        let error = resolve_configured_endpoint(&config, &models, "proxy/model")
            .expect_err("unknown tool support must not enter an agent runtime");

        assert!(error.to_string().contains("supports_tools = true"));
    }

    /// One classification, three consumers. Before this, the registry
    /// builder, the catalog registrar and the credential list each decided
    /// what a name meant on their own, two of them with a bare `== "google"`.
    #[test]
    fn a_section_name_classifies_the_same_way_everywhere() {
        for kind in PROVIDER_KINDS {
            assert_eq!(
                classify_endpoint(kind.as_str()),
                EndpointKind::BuiltIn(kind)
            );
        }
        assert_eq!(classify_endpoint("google"), EndpointKind::Retired("google"));
        assert_eq!(
            classify_endpoint("dragfire"),
            EndpointKind::Custom("dragfire")
        );

        // A retired section is not a custom endpoint, so nothing tries to
        // build it from whatever it still contains.
        let mut config = ProvidersConfig::default();
        config.insert("google", EndpointConfig::default());
        config.insert("dragfire", EndpointConfig::default());
        assert_eq!(
            custom_endpoints(&config)
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["dragfire"]
        );
    }

    /// Every closed `ProviderKind` variant has to survive the round trip
    /// through its config spelling: `as_str()` is exactly what a person
    /// writes as `provider = "..."`, and both parsing APIs recover it.
    #[test]
    fn every_provider_kind_round_trips_through_its_config_spelling() {
        for kind in PROVIDER_KINDS {
            assert_eq!(ProviderKind::try_from(kind.as_str()).unwrap(), kind);
            assert_eq!(kind.as_str().parse::<ProviderKind>().unwrap(), kind);
        }
    }

    /// An unrecognized provider name has to name the offender and every valid
    /// kind, generated from `ProviderKind` itself rather than a hand-typed
    /// list that can drift out from under the enum — which is exactly what
    /// happened to the old error text after `google` was removed.
    #[test]
    fn an_unknown_provider_name_is_rejected_naming_the_offender_and_every_valid_kind() {
        let error = ProviderKind::try_from("bogus").unwrap_err().to_string();
        assert!(error.contains("bogus"), "{error}");
        for kind in PROVIDER_KINDS {
            assert!(error.contains(kind.as_str()), "{error}: missing {kind:?}");
        }
    }

    /// Regression for the defect this module exists to prevent: `google` was
    /// accepted by `[providers.google]`, registered as a usable provider, and
    /// its `stream` was `unimplemented!()` — selecting it panicked the process
    /// on the first message.
    ///
    /// The section must not produce a registered provider. It must also not
    /// stop the registry building: a stale, unreferenced `[providers.google]`
    /// is dead configuration, and a real config in the wild had one while
    /// using an entirely different default model. Refusing to start over it
    /// would break sessions that never asked for google — the fatal case is a
    /// catalog entry naming it, covered below.
    #[tokio::test]
    async fn a_stray_google_section_is_ignored_rather_than_registered_or_fatal() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "google",
            EndpointConfig {
                model: "gemini-2.0-flash".to_string(),
                ..Default::default()
            },
        );

        let build = build_registry(&config, &BTreeMap::new(), &Credentials::default()).await;
        assert!(
            build.failures.is_empty(),
            "a stray [providers.google] is skipped, not reported: {:?}",
            build.failures
        );
        assert!(
            build.registry.get("google").is_none(),
            "google must not be registered; registering it is what panicked"
        );
    }

    /// A catalog entry naming `provider = "google"` is reported with its own
    /// message rather than falling into the generic "unknown provider" branch,
    /// whose list no longer mentions google as a valid option and would
    /// therefore be actively misleading.
    #[test]
    fn a_catalog_entry_naming_google_is_reported_with_a_clear_reason() {
        let models = catalog(&[("some/model", "google", "gemini-2.0-flash")]);
        let mut failures = Vec::new();
        register_catalog(
            &mut Registry::new(),
            &reqwest::Client::new(),
            &ProvidersConfig::default(),
            &models,
            &Credentials::default(),
            &mut failures,
        );
        let failure = failures.first().expect("the entry is reported");
        assert!(failure.reason.contains("some/model"), "{failure:?}");
        assert!(failure.reason.contains("not implemented"), "{failure:?}");
    }
}

/// Guards against the class of bug the `google` incident was: a provider
/// registered by configuration whose `stream` panics instead of returning an
/// `Err`. Every provider config can actually build has to survive a real
/// request/response cycle without panicking, exercised against a local
/// `wiremock` endpoint so the test needs no network and no credentials.
#[cfg(test)]
mod usable_registry_tests {
    use std::panic::AssertUnwindSafe;

    use futures::{FutureExt, StreamExt};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::store::{Message, Role};

    /// Drive a real HTTP response through the real provider and collect the
    /// stream's outcome.
    async fn stream_outcome(
        content_type: &str,
        body: &str,
    ) -> (Vec<String>, std::result::Result<(), String>) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                // `set_body_raw`, not `set_body_string`: the latter sets its
                // own `text/plain` content type and would silently discard the
                // one under test.
                ResponseTemplate::new(200).set_body_raw(body, content_type),
            )
            .mount(&server)
            .await;
        let provider = openai_compatible(
            reqwest::Client::new(),
            &format!("{}/chat/completions", server.uri()),
            "model".to_string(),
            SecretString::from("key"),
            "test",
        );

        let mut text = Vec::new();
        let stream = provider
            .stream(&[], &[], LlmRequestOptions::default())
            .await;
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(error) => return (text, Err(error.to_string())),
        };
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::TextChunk(chunk)) => text.push(chunk),
                Ok(_) => {}
                Err(error) => return (text, Err(error.to_string())),
            }
        }
        (text, Ok(()))
    }

    /// R15. Debug logging recorded assembled tool arguments, reasoning and
    /// every response chunk by default, so an ordinary install kept a second
    /// copy of the conversation and the user's source in a file with
    /// different access rules and no retention bound.
    ///
    /// Driven through the real parser at TRACE with a capturing subscriber:
    /// the question is what reaches a log, not what a predicate returns.
    #[test]
    fn stream_payloads_stay_out_of_the_default_log() {
        use crate::providers::openai::OpenAiParser;

        let sentinel = "REVIEW_PAYLOAD_SENTINEL";
        let chunks = [
            format!("{{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{sentinel}\"}}}}]}}"),
            format!("{{\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning\":\"{sentinel}\"}}}}]}}"),
            format!(
                "{{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c1\",\
                 \"function\":{{\"name\":\"write_file\",\"arguments\":\"{sentinel}\"}}}}]}},\
                 \"finish_reason\":\"tool_calls\"}}]}}"
            ),
        ];

        let captured = crate::log_capture::capture(|| {
            let mut parser = OpenAiParser::new();
            for data in &chunks {
                let _ = parser.parse_event(eventsource_stream::Event {
                    event: "message".to_string(),
                    data: data.clone(),
                    id: String::new(),
                    retry: None,
                });
            }
            let _ = parser.parse_event(eventsource_stream::Event {
                event: "message".to_string(),
                data: "[DONE]".to_string(),
                id: String::new(),
                retry: None,
            });
        });

        assert!(
            !captured.contains(sentinel),
            "the conversation reached the default log: {captured}"
        );
        // Still diagnosable: the lifecycle metadata a report needs survives.
        assert!(captured.contains("write_file"), "{captured}");
        assert!(captured.contains("assembled tool calls"), "{captured}");
    }

    /// R11. Every field of `StreamChunk` defaults, so an upstream error frame
    /// decoded as an empty chunk and the turn ended as a successful empty
    /// answer.
    #[tokio::test]
    async fn a_midstream_error_frame_fails_the_turn() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n\
             data: {\"error\":{\"message\":\"REVIEW_UPSTREAM_FAILURE\",\"code\":500}}\n\n",
        )
        .await;

        let error = outcome.expect_err("an upstream error is not a completed turn");
        assert!(error.contains("REVIEW_UPSTREAM_FAILURE"), "{error}");
        // The text that did arrive is still delivered; the runner persists it
        // on the error path.
        assert_eq!(text, vec!["partial".to_string()]);
    }

    /// F02/R11. OpenRouter's documented mid-stream error carries a top-level
    /// `error` *and* `choices`, with `finish_reason: "error"`. The envelope
    /// check exempted every frame containing `choices`, so the production
    /// shape of a supported provider's failure — the one the docs describe —
    /// was the shape that got through, and `on_eof` then accepted the recorded
    /// finish reason as proof of success.
    #[tokio::test]
    async fn the_documented_openrouter_midstream_error_shape_fails_the_turn() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n\
             data: {\"error\":{\"code\":\"server_error\",\"message\":\"REVIEW_PROVIDER_DISCONNECTED\"},\
             \"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n",
        )
        .await;

        let error = outcome.expect_err("a committed-stream failure is not a completed turn");
        assert!(error.contains("REVIEW_PROVIDER_DISCONNECTED"), "{error}");
        assert_eq!(text, vec!["partial".to_string()]);
    }

    /// The same frame as the very first event, before any text: there is no
    /// partial answer to lend it plausibility, and it must still fail rather
    /// than complete empty.
    #[tokio::test]
    async fn the_documented_error_shape_fails_even_as_the_first_event() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"error\":{\"code\":\"server_error\",\"message\":\"REVIEW_PROVIDER_DISCONNECTED\"},\
             \"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n",
        )
        .await;

        let error = outcome.expect_err("a committed-stream failure is not a completed turn");
        assert!(error.contains("REVIEW_PROVIDER_DISCONNECTED"), "{error}");
        assert!(text.is_empty(), "{text:?}");
    }

    /// A trailing `[DONE]` must not launder the failure either. The error
    /// frame is what decides the turn; the sentinel arrives after it.
    #[tokio::test]
    async fn the_documented_error_shape_fails_despite_a_trailing_done() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n\
             data: {\"error\":{\"code\":\"server_error\",\"message\":\"REVIEW_PROVIDER_DISCONNECTED\"},\
             \"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;

        let error = outcome.expect_err("a committed-stream failure is not a completed turn");
        assert!(error.contains("REVIEW_PROVIDER_DISCONNECTED"), "{error}");
        assert_eq!(text, vec!["partial".to_string()]);
    }

    /// `finish_reason: "error"` on its own, with no error envelope to catch.
    /// The reason mapping's catch-all turned it into `EndTurn`, which is a
    /// claim that the model finished. Text from the frames before it is still
    /// delivered; the failing frame itself is not half-processed, exactly as
    /// with an error envelope.
    #[tokio::test]
    async fn an_error_finish_reason_alone_fails_the_turn() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n\
             data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\"}]}\n\n",
        )
        .await;

        let error = outcome.expect_err("an error finish reason is not a completed turn");
        assert!(error.contains("finish_reason"), "{error}");
        assert_eq!(text, vec!["partial".to_string()]);
    }

    /// The compatibility half of dropping the `choices` exemption: an endpoint
    /// that stamps `"error": null` on every chunk is reporting nothing, and a
    /// present-but-null envelope must not fail a working stream.
    #[tokio::test]
    async fn a_null_error_member_is_not_a_failure() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"fine\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;

        outcome.expect("a null error envelope is not an error");
        assert_eq!(text, vec!["fine".to_string()]);
    }

    /// The other compatibility half: an ordinary tool-call finish, with usage
    /// arriving in a later chunk, still completes. Dropping the exemption must
    /// not disturb the successful shapes that carry `choices`.
    #[tokio::test]
    async fn a_tool_call_finish_and_a_usage_chunk_still_complete() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\
             \"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
             data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n\
             data: [DONE]\n\n",
        )
        .await;

        outcome.expect("a tool-call turn is a completion");
        assert!(text.is_empty(), "{text:?}");
    }

    /// EOF is transport, not completion. Without a finish reason the stream
    /// was interrupted and must say so.
    #[tokio::test]
    async fn a_stream_that_ends_without_finishing_is_not_a_completed_turn() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half an ans\"}}]}\n\n",
        )
        .await;

        let error = outcome.expect_err("a truncated stream is not a completed turn");
        assert!(error.contains("ended before the model finished"), "{error}");
        assert_eq!(text, vec!["half an ans".to_string()]);
    }

    /// The compatibility half: an endpoint that reports `finish_reason` and
    /// then closes without `[DONE]` has said why it stopped, so that is a
    /// completion rather than an interruption.
    #[tokio::test]
    async fn a_finish_reason_without_the_done_sentinel_still_completes() {
        let (text, outcome) = stream_outcome(
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .await;

        outcome.expect("a reported finish reason is a completion");
        assert_eq!(text, vec!["done".to_string()]);
    }

    /// A misdirected base URL answers 200 with HTML, which the SSE parser
    /// reads as no events at all.
    #[tokio::test]
    async fn an_html_page_is_rejected_rather_than_read_as_an_empty_answer() {
        let (_, outcome) = stream_outcome("text/html; charset=utf-8", "<html>hello</html>").await;

        let error = outcome.expect_err("HTML is not a stream");
        assert!(error.contains("check base_url"), "{error}");
    }

    /// Asserted on the captured HTTP body, not on the registry's output: the
    /// bound is only worth anything if it survives every transform between the
    /// tool and the wire, and a registry-level check passes even when the
    /// adapter drops it.
    #[tokio::test]
    async fn declared_field_bounds_reach_the_wire() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;

        let tools =
            crate::tools::build_registry().schemas_matching(|name| name == "list_directory");
        let provider = openai_compatible(
            reqwest::Client::new(),
            &format!("{}/chat/completions", server.uri()),
            "model".to_string(),
            SecretString::from("key"),
            "test",
        );
        let _ = provider
            .stream(&[], &tools, LlmRequestOptions::default())
            .await
            .expect("the mock answers");

        let requests = server.received_requests().await.expect("recorded requests");
        let payload: serde_json::Value = requests[0].body_json().expect("a JSON body");
        let max_depth = payload["tools"]
            .as_array()
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| tool["function"]["name"] == serde_json::json!("list_directory"))
            })
            .map(|tool| &tool["function"]["parameters"]["properties"]["max_depth"])
            .expect("list_directory is among the sent tools");

        assert_eq!(max_depth["minimum"], serde_json::json!(1), "{payload}");
        assert_eq!(max_depth["maximum"], serde_json::json!(8), "{payload}");
    }

    #[tokio::test]
    async fn every_provider_config_can_build_streams_without_panicking() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let endpoint = format!("{}/chat/completions", server.uri());

        // Every provider the catalog currently accepts (`openrouter`,
        // `opencode`, `lmstudio`) is an `OpenAiCompatibleProvider` under a
        // different name; `google` is deliberately absent — it is no longer
        // something config accepts (see `catalog_tests`).
        let providers: Vec<Arc<dyn LlmProvider>> = vec![
            Arc::new(openai::OpenAiCompatibleProvider::new(
                client.clone(),
                endpoint.clone(),
                "local-model".to_string(),
                SecretString::from("key"),
                "lmstudio",
            )),
            Arc::new(openai::OpenAiCompatibleProvider::new(
                client.clone(),
                endpoint.clone(),
                "deepseek-v4-flash-free".to_string(),
                SecretString::from("key"),
                "opencode",
            )),
            Arc::new(openrouter::new_openrouter(
                client.clone(),
                "some/model".to_string(),
                SecretString::from("key"),
                Some(endpoint.clone()),
            )),
        ];

        let history = vec![Message {
            role: Role::User,
            content: "hi".to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }];

        for provider in providers {
            let name = provider.name();
            // `catch_unwind` turns a stray `unimplemented!()`/`panic!()` deep
            // in a provider into a normal test failure that names the
            // provider, instead of aborting the whole test binary the way an
            // unwound async panic otherwise would.
            let outcome = AssertUnwindSafe(async {
                let mut stream = provider
                    .stream(&history, &[], LlmRequestOptions::default())
                    .await?;
                while let Some(event) = stream.next().await {
                    event?;
                }
                Ok::<(), ProviderError>(())
            })
            .catch_unwind()
            .await;

            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    panic!("provider {name:?} returned an error instead of succeeding: {err}")
                }
                Err(_) => panic!("provider {name:?} panicked while streaming"),
            }
        }
    }

    /// The catalog path (`register_catalog`) and the bare path
    /// (`build_registry`'s `[providers.lmstudio]` handling) both bottom out
    /// in `ProviderKind::build`. This asserts they actually agree rather than
    /// being tested in isolation and drifting apart the way the pre-refactor
    /// duplication did: both a bare `[providers.lmstudio]` provider and a
    /// `[models.x]` catalog entry naming `provider = "lmstudio"`, given the
    /// same base URL override and model, must post to the identical
    /// endpoint. `expect(2)` on one mock is what proves it — two providers
    /// built through two different call sites, hitting the same URL.
    #[tokio::test]
    async fn catalog_and_bare_paths_reach_the_identical_endpoint_for_equivalent_input() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .expect(2)
            .mount(&server)
            .await;

        let mut config = ProvidersConfig::default();
        config.insert(
            "lmstudio",
            EndpointConfig {
                model: "unused-here".to_string(),
                base_url: Some(server.uri()),
                ..Default::default()
            },
        );
        let client = reqwest::Client::new();

        // Bare path: exactly what `build_registry` does with `[providers.lmstudio]`.
        let bare = ProviderKind::Lmstudio
            .build_with_key(
                &client,
                &EndpointConfig {
                    model: "shared-model".to_string(),
                    base_url: Some(server.uri()),
                    ..Default::default()
                },
                &Credentials::default(),
            )
            .unwrap();

        // Catalog path: a `[models.x]` entry naming the same provider and
        // model, resolving the same `[providers.lmstudio]` base URL override.
        let mut models = BTreeMap::new();
        models.insert(
            "catalog/entry".to_string(),
            ModelDescriptor {
                id: "catalog/entry".to_string(),
                provider: "lmstudio".to_string(),
                wire_model: "shared-model".to_string(),
                tool_support: crate::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        );
        let mut registry: LlmProviderRegistry = Registry::new();
        register_catalog(
            &mut registry,
            &client,
            &config,
            &models,
            &Credentials::default(),
            &mut Vec::new(),
        );
        let catalog_provider = registry.get("catalog/entry").unwrap();

        let history = vec![Message {
            role: Role::User,
            content: "hi".to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }];

        for provider in [bare, catalog_provider] {
            let mut stream = provider
                .stream(&history, &[], LlmRequestOptions::default())
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        }
        // `expect(2)` above is checked when `server` drops at end of scope.
    }

    #[tokio::test]
    async fn additional_openai_provider_registers_catalog_models() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "dragfire".to_string(),
            EndpointConfig {
                base_url: Some("https://example.test/v1".to_string()),
                api_key: Some(SecretString::from("test-key")),
                ..Default::default()
            },
        );
        let models = BTreeMap::from([(
            "dragfire/gpt-5.4".to_string(),
            ModelDescriptor {
                id: "dragfire/gpt-5.4".to_string(),
                provider: "dragfire".to_string(),
                wire_model: "gpt-5.4".to_string(),
                tool_support: crate::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        )]);

        let registry = build_registry(&config, &models, &Credentials::default())
            .await
            .registry;
        assert!(registry.get("dragfire/gpt-5.4").is_some());
    }

    #[tokio::test]
    async fn additional_openai_provider_registers_its_bare_model_by_configured_name() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "dragfire".to_string(),
            EndpointConfig {
                model: "gpt-5.4".to_string(),
                base_url: Some("https://example.test/v1".to_string()),
                api_key: Some(SecretString::from("test-key")),
                ..Default::default()
            },
        );

        let registry = build_registry(&config, &BTreeMap::new(), &Credentials::default())
            .await
            .registry;
        assert!(registry.get("dragfire").is_some());
        assert!(registry.get("openai-compatible").is_none());
    }

    /// Providers fail independently. A config accumulates sections over time
    /// and one of them going bad — a `base_url` deleted, a key revoked — used
    /// to discard every working provider beside it and abort the process
    /// before the UI existed. The usable ones must survive, and the unusable
    /// one must be named.
    #[tokio::test]
    async fn one_unusable_section_does_not_discard_the_usable_ones() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "working",
            EndpointConfig {
                model: "gpt-5.4".to_string(),
                base_url: Some("https://example.test/v1".to_string()),
                api_key: Some(SecretString::from("test-key")),
                ..Default::default()
            },
        );
        config.insert(
            "broken",
            EndpointConfig {
                model: "gpt-5.4".to_string(),
                api_key: Some(SecretString::from("test-key")),
                // No base_url: nothing to dial.
                ..Default::default()
            },
        );

        let build = build_registry(&config, &BTreeMap::new(), &Credentials::default()).await;

        assert!(build.registry.get("working").is_some());
        assert!(build.registry.get("broken").is_none());
        assert!(!build.is_empty());
        let failure = build.failures.first().expect("the bad section is reported");
        assert_eq!(failure.name, "broken");
        assert!(failure.reason.contains("missing base_url"), "{failure:?}");
        assert_eq!(build.failures.len(), 1, "{:?}", build.failures);
    }

    /// The other half of the same contract: when nothing at all could be
    /// built, the caller can tell — that is what sends the TUI to onboarding
    /// instead of to a session with no provider behind it.
    #[tokio::test]
    async fn a_registry_with_nothing_usable_reports_itself_empty() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "broken",
            EndpointConfig {
                model: "gpt-5.4".to_string(),
                api_key: Some(SecretString::from("test-key")),
                ..Default::default()
            },
        );

        let build = build_registry(&config, &BTreeMap::new(), &Credentials::default()).await;

        assert!(build.is_empty());
        assert_eq!(build.reasons().count(), 1);
    }

    #[test]
    fn additional_provider_default_credential_is_hidden_from_tools() {
        let mut config = ProvidersConfig::default();
        config.insert(
            "dragfire".to_string(),
            EndpointConfig {
                base_url: Some("https://example.test/v1".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            credential_environment(&config, &BTreeMap::new()),
            vec!["DRAGFIRE_API_KEY"]
        );
    }
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    /// A `write_file` argument string cut off mid-comment at exactly 1766
    /// bytes: the length, the truncation point and the serde error of the one
    /// that poisoned a live session. Built rather than copied so no workspace
    /// content is committed.
    pub(crate) fn truncated_write_file_args() -> String {
        const TOTAL: usize = 1766;
        const HEAD: &str = r#"{"absolute_path": "/workspace/src/engine/Collider.ts", "content": ""#;
        const TAIL: &str = "// In practice";
        let filler = "const origin = new THREE.Vector3();\\n"
            .repeat(TOTAL)
            .chars()
            .take(TOTAL - HEAD.len() - TAIL.len())
            .collect::<String>();
        format!("{HEAD}{filler}{TAIL}")
    }
}

#[cfg(test)]
mod tool_call_args_tests {
    use super::test_fixtures::truncated_write_file_args;
    use super::*;

    #[test]
    fn the_truncated_fixture_has_the_shape_of_the_recorded_failure() {
        let args = truncated_write_file_args();
        assert_eq!(args.len(), 1766);
        assert!(args.ends_with("// In practice"));
        let error = serde_json::from_str::<serde_json::Value>(&args).unwrap_err();
        assert_eq!(
            error.to_string(),
            "EOF while parsing a string at line 1 column 1766"
        );
    }

    #[test]
    fn a_complete_object_is_executable_and_goes_on_the_wire_verbatim() {
        let args = ToolCallArgs::from(r#"{"path": "a.txt"}"#);
        assert_eq!(
            args,
            ToolCallArgs::Object(r#"{"path": "a.txt"}"#.to_string())
        );
        assert_eq!(args.wire(), r#"{"path": "a.txt"}"#);
        assert_eq!(args.raw(), r#"{"path": "a.txt"}"#);
        assert!(!args.is_malformed());
    }

    #[test]
    fn a_truncated_string_is_malformed_and_encodes_as_an_empty_object() {
        let raw = truncated_write_file_args();
        let args = ToolCallArgs::from(raw.clone());
        assert!(args.is_malformed());
        assert_eq!(args.wire(), "{}");
        // The UI and the diagnostics still see what the model sent.
        assert_eq!(args.raw(), raw);
        assert_eq!(args.to_string(), raw);
    }

    #[test]
    fn valid_json_that_is_not_an_object_is_malformed() {
        for raw in [
            "[]", "[1,2]", "\"text\"", "null", "42", "true", "{", "{\"a\":",
        ] {
            let args = ToolCallArgs::from(raw);
            assert!(args.is_malformed(), "{raw:?} must not be executable");
            assert_eq!(args.wire(), "{}", "{raw:?}");
            assert_eq!(args.raw(), raw);
        }
    }

    /// Providers send `""` for a tool that takes no arguments. Every registered
    /// tool failed on it with `EOF while parsing a value`, so it is the empty
    /// object and not a malformed call.
    #[test]
    fn empty_and_blank_arguments_are_the_empty_object() {
        for raw in ["", " ", "\n\t  "] {
            let args = ToolCallArgs::from(raw);
            assert_eq!(args, ToolCallArgs::Object("{}".to_string()), "{raw:?}");
            assert_eq!(args.wire(), "{}");
        }
    }

    /// Duplicate keys are a well-formed object: the tool's own deserializer is
    /// what reports them, and a model told "duplicate field" can fix it.
    #[test]
    fn an_object_with_duplicate_keys_stays_executable() {
        let args = ToolCallArgs::from(r#"{"command":"a","command":"b"}"#);
        assert!(!args.is_malformed());
    }

    /// Existing `tool_calls_json` rows are bare strings. They must keep loading,
    /// and loading is what repairs a poisoned one.
    #[test]
    fn a_stored_row_loads_through_the_classifier_and_round_trips_as_a_bare_string() {
        let truncated = truncated_write_file_args();
        let row = serde_json::json!([
            { "id": "call-ok", "name": "write_file", "args": "{\"absolute_path\": \"a\"}" },
            { "id": "call-cut", "name": "write_file", "args": truncated },
        ])
        .to_string();

        let calls: Vec<ToolCall> = serde_json::from_str(&row).unwrap();
        assert!(!calls[0].args.is_malformed());
        assert!(calls[1].args.is_malformed());
        assert_eq!(calls[1].args.wire(), "{}");

        // Written back exactly as read: the stored text is evidence of what the
        // model sent, and rewriting it to `{}` would destroy that.
        let reserialized: serde_json::Value = serde_json::to_value(&calls).unwrap();
        assert_eq!(
            reserialized,
            serde_json::from_str::<serde_json::Value>(&row).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&calls[0].args).unwrap(),
            "\"{\\\"absolute_path\\\": \\\"a\\\"}\""
        );
    }
}

#[cfg(test)]
mod retryable_tests {
    use super::*;

    fn provider() -> String {
        "p".to_string()
    }

    fn rejected(status: u16) -> ProviderError {
        ProviderError::Rejected {
            provider: provider(),
            status,
            message: String::new(),
            hint: String::new(),
        }
    }

    /// The runner tests prove retrying happens; this pins the classification
    /// of every variant in one place, so a new variant is a decision here.
    #[tokio::test]
    async fn each_error_is_classified_as_transient_or_fixable() {
        // A request that cannot even be built is a local mistake.
        let builder = reqwest::Client::new()
            .get("http://[not a host")
            .build()
            .unwrap_err();
        assert!(builder.is_builder());
        // A refused connection is the transient case.
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        assert!(!refused.is_builder());

        let retryable = [
            (
                "a refused connection",
                ProviderError::Transport {
                    provider: provider(),
                    source: refused,
                },
            ),
            (
                "a stream that closed early",
                ProviderError::TransportMessage {
                    provider: provider(),
                    message: String::new(),
                },
            ),
            (
                "no first byte",
                ProviderError::TimedOut {
                    provider: provider(),
                    phase: ProviderTimeoutPhase::InitialResponse,
                    timeout: Duration::from_secs(1),
                },
            ),
            (
                "a rate limit",
                ProviderError::RateLimited {
                    provider: provider(),
                    retry_after: String::new(),
                },
            ),
            (
                "an upstream error frame",
                ProviderError::Protocol {
                    provider: provider(),
                    message: String::new(),
                },
            ),
            ("HTTP 408", rejected(408)),
            ("HTTP 429", rejected(429)),
            ("HTTP 500", rejected(500)),
            ("HTTP 599", rejected(599)),
            (
                "Http 503",
                ProviderError::Http {
                    provider: provider(),
                    status: 503,
                    body: String::new(),
                },
            ),
        ];
        for (what, error) in &retryable {
            assert!(error.is_retryable(), "{what} should be retried");
        }

        let final_errors = [
            (
                "a missing credential",
                ProviderError::Authentication {
                    provider: provider(),
                    credential: "KEY".to_string(),
                },
            ),
            (
                "a request that could not be built",
                ProviderError::Transport {
                    provider: provider(),
                    source: builder,
                },
            ),
            (
                "a silent stream",
                ProviderError::TimedOut {
                    provider: provider(),
                    phase: ProviderTimeoutPhase::StreamInactivity,
                    timeout: Duration::from_secs(1),
                },
            ),
            ("HTTP 400", rejected(400)),
            ("HTTP 401", rejected(401)),
            ("HTTP 403", rejected(403)),
            ("HTTP 404", rejected(404)),
            ("HTTP 499", rejected(499)),
            ("HTTP 600", rejected(600)),
            (
                "Http 400",
                ProviderError::Http {
                    provider: provider(),
                    status: 400,
                    body: String::new(),
                },
            ),
            (
                "a bad configuration",
                ProviderError::Configuration {
                    provider: provider(),
                    message: String::new(),
                },
            ),
            (
                "an unsupported request",
                ProviderError::Unsupported {
                    provider: provider(),
                    message: String::new(),
                },
            ),
            (
                "a reserved extra_body key",
                ProviderError::ExtraBody {
                    provider: provider(),
                    reason: openai::ExtraBodyError::ReservedKeys {
                        keys: vec!["model".to_string()],
                    },
                },
            ),
        ];
        for (what, error) in &final_errors {
            assert!(!error.is_retryable(), "{what} must not be retried");
        }
    }
}

#[cfg(test)]
mod log_safety_tests {
    use super::*;

    const SENTINEL: &str = "FREE_TEXT_SENTINEL_a41f";

    async fn transport_with_url_secret() -> ProviderError {
        let source = reqwest::Client::new()
            .get(format!("http://127.0.0.1:1/v1?api_key={SENTINEL}"))
            .send()
            .await
            .unwrap_err();
        // The precondition that makes this test meaningful: reqwest's own text
        // carries the URL.
        assert!(source.to_string().contains(SENTINEL), "{source}");
        ProviderError::Transport {
            provider: "p".to_string(),
            source,
        }
    }

    /// Every free-text field of every variant holds the sentinel; neither the
    /// slug nor the safe detail may carry it, whichever log site asks.
    #[tokio::test]
    async fn kind_and_safe_detail_never_contain_provider_controlled_text() {
        let builder_error = reqwest::Client::new()
            .get("http://[not a host")
            .build()
            .unwrap_err();
        let errors = [
            transport_with_url_secret().await,
            ProviderError::Transport {
                provider: "p".to_string(),
                source: builder_error,
            },
            ProviderError::TransportMessage {
                provider: "p".to_string(),
                message: SENTINEL.to_string(),
            },
            ProviderError::Http {
                provider: "p".to_string(),
                status: 502,
                body: SENTINEL.to_string(),
            },
            ProviderError::Rejected {
                provider: "p".to_string(),
                status: 429,
                message: SENTINEL.to_string(),
                hint: format!(" — {SENTINEL}"),
            },
            ProviderError::RateLimited {
                provider: "p".to_string(),
                retry_after: SENTINEL.to_string(),
            },
            ProviderError::Protocol {
                provider: "p".to_string(),
                message: SENTINEL.to_string(),
            },
            ProviderError::Configuration {
                provider: "p".to_string(),
                message: SENTINEL.to_string(),
            },
            ProviderError::Unsupported {
                provider: "p".to_string(),
                message: SENTINEL.to_string(),
            },
            ProviderError::ExtraBody {
                provider: "p".to_string(),
                reason: openai::ExtraBodyError::ReservedKeys {
                    keys: vec![SENTINEL.to_string()],
                },
            },
        ];
        for error in &errors {
            for logged in [error.kind().to_string(), error.safe_detail()] {
                assert!(
                    !logged.contains(SENTINEL),
                    "{} leaked provider-controlled text: {logged}",
                    error.kind()
                );
            }
            // The text is still there for the user and for payload logging.
            assert!(
                error.to_string().contains(SENTINEL)
                    || matches!(error, ProviderError::Transport { source, .. } if source.is_builder()),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn the_slug_and_the_metadata_have_a_fixed_shape() {
        let cases = [
            (
                ProviderError::Authentication {
                    provider: "p".to_string(),
                    credential: "P_API_KEY".to_string(),
                },
                "authentication",
                "provider=p credential=P_API_KEY",
            ),
            (
                transport_with_url_secret().await,
                "transport",
                "provider=p class=connect",
            ),
            (
                ProviderError::TransportMessage {
                    provider: "p".to_string(),
                    message: "x".to_string(),
                },
                "transport_message",
                "provider=p",
            ),
            (
                ProviderError::TimedOut {
                    provider: "p".to_string(),
                    phase: ProviderTimeoutPhase::InitialResponse,
                    timeout: Duration::from_secs(120),
                },
                "timed_out",
                "provider=p phase=initial_response timeout_secs=120",
            ),
            (
                ProviderError::TimedOut {
                    provider: "p".to_string(),
                    phase: ProviderTimeoutPhase::StreamInactivity,
                    timeout: Duration::from_secs(7),
                },
                "timed_out",
                "provider=p phase=stream_inactivity timeout_secs=7",
            ),
            (
                ProviderError::Http {
                    provider: "p".to_string(),
                    status: 502,
                    body: "12345".to_string(),
                },
                "http",
                "provider=p status=502 body_bytes=5",
            ),
            (
                ProviderError::Rejected {
                    provider: "p".to_string(),
                    status: 429,
                    message: "abcdefg".to_string(),
                    hint: String::new(),
                },
                "rejected",
                "provider=p status=429 message_bytes=7",
            ),
            (
                ProviderError::RateLimited {
                    provider: "p".to_string(),
                    retry_after: String::new(),
                },
                "rate_limited",
                "provider=p",
            ),
            (
                ProviderError::Protocol {
                    provider: "p".to_string(),
                    message: "abc".to_string(),
                },
                "protocol",
                "provider=p message_bytes=3",
            ),
            (
                ProviderError::Configuration {
                    provider: "p".to_string(),
                    message: String::new(),
                },
                "configuration",
                "provider=p",
            ),
            (
                ProviderError::Unsupported {
                    provider: "p".to_string(),
                    message: String::new(),
                },
                "unsupported",
                "provider=p",
            ),
            (
                ProviderError::ExtraBody {
                    provider: "p".to_string(),
                    reason: openai::ExtraBodyError::ReservedKeys { keys: vec![] },
                },
                "extra_body",
                "provider=p",
            ),
        ];
        for (error, kind, detail) in cases {
            assert_eq!(error.kind(), kind);
            assert_eq!(error.safe_detail(), detail, "{kind}");
        }
    }
}

#[cfg(test)]
mod extra_body_registry_tests {
    use futures::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::EngineConfig;

    fn parse(toml: &str) -> EngineConfig {
        toml::from_str(toml).expect("test config parses")
    }

    async fn drain(provider: &Arc<dyn LlmProvider>) {
        let mut stream = provider
            .stream(&[], &[], LlmRequestOptions::default())
            .await
            .expect("the request is accepted");
        while let Some(event) = stream.next().await {
            event.expect("the stream carries no error");
        }
    }

    async fn serving() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;
        server
    }

    async fn sent_body(server: &MockServer) -> serde_json::Value {
        let requests = server.received_requests().await.expect("recording is on");
        requests
            .last()
            .expect("a request reached the server")
            .body_json()
            .expect("the body is JSON")
    }

    /// The path a user takes: TOML text, through `build_registry`, to the bytes
    /// on the wire. The table is the one from the design.
    #[tokio::test]
    async fn a_configured_extra_body_reaches_the_wire() {
        let server = serving().await;
        let config = parse(&format!(
            r#"
            [providers.openrouter]
            model = "vendor/model"
            base_url = "{}"
            api_key = "test-key"

            [providers.openrouter.extra_body]
            provider = {{ ignore = ["OpenInference"], allow_fallbacks = true }}
            "#,
            server.uri()
        ));

        let build =
            build_registry(&config.providers, &BTreeMap::new(), &Credentials::default()).await;
        assert!(build.failures.is_empty(), "{:?}", build.failures);
        drain(&build.registry.get("openrouter").unwrap()).await;

        let body = sent_body(&server).await;
        assert_eq!(
            body["provider"],
            serde_json::json!({ "ignore": ["OpenInference"], "allow_fallbacks": true })
        );
        assert_eq!(body["model"], "vendor/model");
        assert_eq!(body["stream"], true);
    }

    /// Every endpoint gets the same escape hatch, not only the one that
    /// motivated it: a custom OpenAI-compatible section and the catalog path
    /// are separate constructors.
    #[tokio::test]
    async fn custom_and_catalog_endpoints_honor_extra_body_too() {
        let server = serving().await;
        let config = parse(&format!(
            r#"
            [providers.gateway]
            model = "gw/model"
            base_url = "{uri}"
            api_key = "test-key"
            [providers.gateway.extra_body]
            route = "fast"

            [providers.lmstudio]
            base_url = "{uri}"
            api_key = "test-key"
            [providers.lmstudio.extra_body]
            seed = 7
            "#,
            uri = server.uri()
        ));
        let mut models = BTreeMap::new();
        models.insert(
            "lmstudio/local".to_string(),
            ModelDescriptor {
                id: "lmstudio/local".to_string(),
                provider: "lmstudio".to_string(),
                wire_model: "local-model".to_string(),
                tool_support: crate::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        );

        let build = build_registry(&config.providers, &models, &Credentials::default()).await;
        assert!(build.failures.is_empty(), "{:?}", build.failures);

        drain(&build.registry.get("gateway").unwrap()).await;
        assert_eq!(sent_body(&server).await["route"], "fast");
        drain(&build.registry.get("lmstudio/local").unwrap()).await;
        assert_eq!(sent_body(&server).await["seed"], 7);
    }

    /// One unusable table must cost its own endpoint and nothing else, on every
    /// path that builds a provider: bare section, catalog entry, and custom
    /// endpoint. Each failure is named and says which key.
    #[tokio::test]
    async fn a_bad_extra_body_costs_only_its_own_endpoint() {
        let config = parse(
            r#"
            [providers.lmstudio]
            model = "bad-bare"
            api_key = "k"
            [providers.lmstudio.extra_body]
            model = "override"
            max_tokens = 2048

            [providers.opencode]
            model = "good-bare"
            api_key = "k"

            [providers.openrouter]
            api_key = "k"
            [providers.openrouter.extra_body]
            tools = []

            [providers.badgateway]
            model = "bad-custom"
            base_url = "http://localhost:9/v1"
            api_key = "k"
            [providers.badgateway.extra_body]
            stream = false

            [providers.goodgateway]
            model = "good-custom"
            base_url = "http://localhost:9/v1"
            api_key = "k"
            "#,
        );
        let mut models = BTreeMap::new();
        models.insert(
            "openrouter/bad-catalog".to_string(),
            ModelDescriptor {
                id: "openrouter/bad-catalog".to_string(),
                provider: "openrouter".to_string(),
                wire_model: "vendor/bad".to_string(),
                tool_support: crate::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        );

        let build = build_registry(&config.providers, &models, &Credentials::default()).await;

        assert!(build.registry.get("opencode").is_some(), "{build:?}");
        assert!(build.registry.get("goodgateway").is_some(), "{build:?}");
        for unusable in ["lmstudio", "openrouter/bad-catalog", "badgateway"] {
            assert!(build.registry.get(unusable).is_none(), "{unusable}");
        }
        let mut reported: Vec<(&str, &str)> = build
            .failures
            .iter()
            .map(|failure| (failure.name.as_str(), failure.reason.as_str()))
            .collect();
        reported.sort();
        assert_eq!(reported.len(), 3, "{reported:?}");
        let reason_for = |name: &str| {
            reported
                .iter()
                .find(|(failed, _)| *failed == name)
                .unwrap_or_else(|| panic!("no failure for {name}: {reported:?}"))
                .1
        };
        assert!(reason_for("lmstudio").contains("model"));
        assert!(reason_for("lmstudio").contains("max_tokens"));
        assert!(reason_for("openrouter/bad-catalog").contains("tools"));
        assert!(reason_for("badgateway").contains("stream"));
        for (_, reason) in &reported {
            assert!(reason.contains("extra_body"), "{reason}");
        }
    }

    /// Headless builds its provider from the resolved endpoint, not the
    /// registry, so the DTO has to carry the table and refuse a bad one.
    #[test]
    fn a_resolved_endpoint_carries_its_extra_body_or_refuses_it() {
        let mut models = BTreeMap::new();
        models.insert(
            "gateway/model".to_string(),
            ModelDescriptor {
                id: "gateway/model".to_string(),
                provider: "gateway".to_string(),
                wire_model: "gw/model".to_string(),
                tool_support: crate::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        );
        let good = parse(
            r#"
            [providers.gateway]
            base_url = "http://localhost:9/v1"
            [providers.gateway.extra_body]
            route = "fast"
            "#,
        );
        let bad = parse(
            r#"
            [providers.gateway]
            base_url = "http://localhost:9/v1"
            [providers.gateway.extra_body]
            messages = []
            "#,
        );

        let endpoint = resolve_configured_endpoint(&good, &models, "gateway/model").unwrap();
        let carried = endpoint.extra_body.expect("the table is carried");
        let payload_has_route = format!("{carried:?}").contains("route");
        assert!(payload_has_route, "{carried:?}");

        let error = resolve_configured_endpoint(&bad, &models, "gateway/model").unwrap_err();
        assert!(
            matches!(error, ProviderError::ExtraBody { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("messages"), "{error}");
    }
}
