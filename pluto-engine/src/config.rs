use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::agent::{AgentSpec, PromptTurnBudget};
use crate::credentials::SecretString;
use crate::toml_diagnostic::RedactedTomlError;
use crate::tools::ApprovalPolicy;
use std::collections::BTreeMap;
use std::fs;

/// Failures at the engine configuration-loading boundary.
#[derive(Debug, Error)]
pub enum ConfigError {
    // The messages name the path but not the source: `#[source]` already puts
    // the underlying error in the chain, and interpolating it here as well made
    // every caller that walks the chain (the CLI's `{error:#}`) print the whole
    // TOML parse diagnostic twice.
    #[error("unable to read configuration {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    // The source is redacted rather than the `toml` error itself: this file
    // may hold an inline `api_key`, and the parser's `Display` quotes the
    // line it failed on. See `toml_diagnostic`.
    #[error("unable to parse configuration {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: RedactedTomlError,
    },
    /// A key that has been removed in favor of a replacement.
    ///
    /// Distinct from `Parse` because the two need different remedies and
    /// `serde` cannot express this one: the engine deliberately tolerates
    /// unknown keys (forward compatibility with newer Pluto versions writing
    /// config an older binary reads), so a removed key would otherwise be
    /// silently ignored and the user would run under a limit they thought they
    /// had changed.
    #[error("{path}: `{key}` was removed; use `{replacement}` instead")]
    RemovedKey {
        path: PathBuf,
        key: String,
        replacement: String,
    },
}

pub type Result<T> = std::result::Result<T, ConfigError>;

#[derive(Debug, Deserialize, Default)]
pub struct EngineConfig {
    /// Defaulted so an empty or partial file still parses: a missing `[agent]`
    /// means the same thing as the first-run template writes.
    #[serde(default)]
    pub agent: AgentConfig,
    /// Defaulted likewise: no endpoints is the first-run state, not an error.
    #[serde(default)]
    pub providers: ProvidersConfig,
    /// Selectable models, keyed by the id used to choose one.
    ///
    /// A `[providers.*]` entry is an *endpoint* — a base URL and the credential
    /// that opens it — and carries one model so a catalog is never required.
    /// The catalog is how one endpoint offers several models: each entry names
    /// the provider it dials and the model to ask for, and its key becomes the
    /// id `default_model` selects.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    /// Which catalog entry to use. Falls back to `[agent] active_provider`,
    /// which selects a provider's own configured model.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Persisted effort for models that expose selectable thinking levels.
    #[serde(default)]
    pub default_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub agents: Vec<AgentSpec>,
    pub log_level: Option<String>,
    #[serde(default)]
    pub runtime: Option<OpenAiRuntimeConfig>,
    #[serde(default)]
    pub context: ContextConfig,
    /// Network policy for provider model discovery and optional metadata
    /// enrichment. Both switches are explicit in the template but default on
    /// for existing installations.
    #[serde(default)]
    pub model_catalog: ModelCatalogConfig,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub struct ModelCatalogConfig {
    #[serde(default = "default_true")]
    pub auto_refresh: bool,
    #[serde(default = "default_true")]
    pub metadata_enrichment: bool,
}

impl Default for ModelCatalogConfig {
    fn default() -> Self {
        Self {
            auto_refresh: true,
            metadata_enrichment: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// How a session keeps its request inside the model's context window.
///
/// Three behaviors that were previously two: `Auto` named "apply the
/// window-derived byte budget", which is trimming, and nothing summarized
/// anything. `Summarize` is the behavior the name `Auto` implied.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CompactionMode {
    /// Summarize older conversation into a checkpoint at the soft threshold,
    /// falling back to trimming when summarization cannot run.
    #[default]
    Summarize,
    /// Elide tool results and drop old messages to fit the budget. No model
    /// request, no summary.
    ///
    /// `auto` is accepted as an alias so configuration written against the
    /// previous two-variant enum keeps its meaning rather than silently
    /// acquiring a model request it never asked for.
    #[serde(alias = "auto")]
    Trim,
    /// Disable future summaries and automatic window-derived bounds. Existing
    /// checkpoints stay active, and an explicit byte cap still applies.
    Off,
}

impl CompactionMode {
    /// Whether a window-derived byte budget applies to the assembled request.
    pub fn bounds_history(self) -> bool {
        match self {
            Self::Summarize | Self::Trim => true,
            Self::Off => false,
        }
    }

    /// Whether this mode may spend a model request on a summary.
    pub fn summarizes(self) -> bool {
        match self {
            Self::Summarize => true,
            Self::Trim | Self::Off => false,
        }
    }

    /// The spelling `/compact` reports and accepts.
    pub fn label(self) -> &'static str {
        match self {
            Self::Summarize => "summarize",
            Self::Trim => "trim",
            Self::Off => "off",
        }
    }

    /// Classify a configured or typed name. `auto` is the historical spelling
    /// of `trim`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "summarize" => Some(Self::Summarize),
            "trim" | "auto" => Some(Self::Trim),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, Eq, PartialEq)]
pub struct ContextConfig {
    #[serde(default)]
    pub compaction: CompactionMode,
}

/// One selectable model: which endpoint serves it, and what to call it there.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ModelConfig {
    /// Key in `[providers]` — the endpoint and credential this model uses.
    ///
    /// Defaulted rather than required so an entry may override a *synced*
    /// model without restating its routing: `[models."openrouter/x"]` with
    /// nothing but `max_context_size` is the common shape of a pin. When no
    /// synced entry supplies it either, the empty provider is reported by
    /// `register_catalog` as an unknown provider, at the point of use.
    #[serde(default)]
    pub provider: String,
    /// Model identifier as the endpoint expects it on the wire. Defaulted for
    /// the same reason as `provider`.
    #[serde(default)]
    pub model: String,
    /// Tokens this model accepts. Feeds the context meter when the UI has no
    /// explicit `context_limit`, so a catalog entry does not have to be
    /// re-stated per install.
    #[serde(default)]
    pub max_context_size: Option<u32>,
    /// Maximum output tokens advertised by the serving endpoint.
    #[serde(default)]
    pub max_output_size: Option<u32>,
    /// Upstream release date, separate from the local catalog refresh time.
    #[serde(default)]
    pub release_date: Option<String>,
    /// Upstream last-update date, separate from the local catalog refresh time.
    #[serde(default)]
    pub last_updated: Option<String>,
    /// Capabilities exposed by the model catalog. Unknown capabilities are
    /// rejected so a typo cannot make an unsupported picker control appear.
    #[serde(default)]
    pub capabilities: Vec<ModelCapability>,
    /// Human-facing name shown by the model picker. The catalog key remains
    /// the stable model identifier used for routing and persistence.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Reasoning levels the model accepts. Empty means the provider did not
    /// advertise selectable levels; the picker derives a conservative set
    /// from `capabilities` rather than guessing for ordinary models.
    #[serde(default)]
    pub support_efforts: Vec<ReasoningEffort>,
    /// Provider response field carrying reasoning, when it is not one of the
    /// OpenAI-compatible `reasoning`/`reasoning_content` spellings.
    #[serde(default)]
    pub reasoning_key: Option<String>,
    /// Wire shape this model expects for the reasoning parameter. Absent means
    /// "derive it", which is what every hand-written entry predating the
    /// synced catalog does — see [`ModelDescriptor::from_config`].
    #[serde(default)]
    pub reasoning_style: Option<ReasoningStyle>,
    /// Whether the model accepts a `tools` array. Absent means unknown. A
    /// provider response or an explicit override must prove tool support
    /// before this model can be registered for an agent turn.
    ///
    /// There is deliberately no `supports_parallel_tool_calls` beside this.
    /// OpenRouter advertises `parallel_tool_calls` for only 6 of its 342
    /// tool-capable models — Claude Sonnet, which certainly accepts it, is not
    /// among them — so absence from the catalog does not mean the model
    /// rejects it, and gating on that list would silently serialize almost
    /// every session one tool call per turn.
    #[serde(default)]
    pub supports_tools: Option<bool>,
}

/// Evidence available for a model capability.
///
/// Provider catalogs often omit a capability entirely. That is different from
/// an explicit negative answer: missing metadata must not become permission
/// to send a request shape the endpoint may reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityEvidence {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

/// Provider-neutral metadata exposed to frontends for model selection.
///
/// `ModelConfig` remains the TOML-facing shape used while constructing
/// providers. Keeping this DTO separate prevents a frontend from depending on
/// configuration details such as endpoint construction or serde defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDescriptor {
    pub id: String,
    pub provider: String,
    pub wire_model: String,
    pub display_name: Option<String>,
    pub capabilities: Vec<ModelCapability>,
    pub support_efforts: Vec<ReasoningEffort>,
    pub max_context_size: Option<u32>,
    pub max_output_size: Option<u32>,
    pub release_date: Option<String>,
    pub last_updated: Option<String>,
    pub reasoning_key: Option<String>,
    /// Wire shape for the reasoning parameter. This is a *model* fact, not a
    /// provider one: the same endpoint serves models that want the nested
    /// `reasoning: {effort}` object and models that want a flat
    /// `reasoning_effort` string, so the style must be chosen per model, never
    /// by provider name.
    pub reasoning_style: ReasoningStyle,
    pub tool_support: CapabilityEvidence,
}

impl ModelDescriptor {
    /// Convert one validated catalog entry without exposing the TOML type to
    /// consumers that only need model metadata.
    pub fn from_config(id: impl Into<String>, config: &ModelConfig) -> Self {
        let reasoning_style = config
            .reasoning_style
            .unwrap_or_else(|| derived_reasoning_style(config));
        Self {
            id: id.into(),
            provider: config.provider.clone(),
            wire_model: config.model.clone(),
            display_name: config.display_name.clone(),
            capabilities: config.capabilities.clone(),
            support_efforts: config.support_efforts.clone(),
            max_context_size: config.max_context_size,
            max_output_size: config.max_output_size,
            release_date: config.release_date.clone(),
            last_updated: config.last_updated.clone(),
            reasoning_key: config.reasoning_key.clone(),
            reasoning_style,
            tool_support: config
                .supports_tools
                .map_or(CapabilityEvidence::Unknown, |supported| {
                    if supported {
                        CapabilityEvidence::Supported
                    } else {
                        CapabilityEvidence::Unsupported
                    }
                }),
        }
    }

    pub fn supports_reasoning(&self) -> bool {
        self.reasoning_style != ReasoningStyle::None
            && (!self.support_efforts.is_empty()
                || self.capabilities.contains(&ModelCapability::AlwaysThinking))
    }

    /// Whether this model may be registered for an agent turn.
    pub fn is_agent_eligible(&self) -> bool {
        self.tool_support == CapabilityEvidence::Supported
    }

    pub fn tool_support_label(&self) -> &'static str {
        match self.tool_support {
            CapabilityEvidence::Supported => "Tool support confirmed",
            CapabilityEvidence::Unsupported => "Tool support incompatible",
            CapabilityEvidence::Unknown => "Tool support unknown",
        }
    }
}

/// Missing evidence is deliberately unknown. A catalog entry must opt into
/// agent use with explicit provider evidence or `supports_tools = true`.
impl Default for ModelDescriptor {
    fn default() -> Self {
        Self {
            id: String::new(),
            provider: String::new(),
            wire_model: String::new(),
            display_name: None,
            capabilities: Vec::new(),
            support_efforts: Vec::new(),
            max_context_size: None,
            max_output_size: None,
            release_date: None,
            last_updated: None,
            reasoning_key: None,
            reasoning_style: ReasoningStyle::None,
            tool_support: CapabilityEvidence::Unknown,
        }
    }
}

/// Lay a hand-written entry over its synced counterpart, field by field.
///
/// "Was it written?" is asked of the *TOML* (`ModelConfig`), never of the
/// converted descriptor: `from_config` fills in derived defaults, so a
/// descriptor cannot tell an explicit `supports_tools = true` from an absent
/// one, and using it here would let those defaults quietly overwrite what the
/// provider actually said.
fn overlay(
    cached: ModelDescriptor,
    written: &ModelConfig,
    configured: ModelDescriptor,
) -> ModelDescriptor {
    ModelDescriptor {
        // Routing is always the config's: the entry exists to say which
        // endpoint and wire model this id means.
        // Routing is the config's when it states any, but an override entry
        // that only pins a context size leaves `provider`/`model` empty, and
        // an empty provider routes nowhere. Falling back to the cached
        // routing is what makes a partial override — the common case — work.
        id: configured.id,
        provider: if configured.provider.is_empty() {
            cached.provider
        } else {
            configured.provider
        },
        wire_model: if configured.wire_model.is_empty() {
            cached.wire_model
        } else {
            configured.wire_model
        },
        display_name: written.display_name.clone().or(cached.display_name),
        capabilities: if written.capabilities.is_empty() {
            cached.capabilities
        } else {
            configured.capabilities
        },
        support_efforts: if written.support_efforts.is_empty() {
            cached.support_efforts
        } else {
            configured.support_efforts
        },
        max_context_size: written.max_context_size.or(cached.max_context_size),
        max_output_size: written.max_output_size.or(cached.max_output_size),
        release_date: written.release_date.clone().or(cached.release_date),
        last_updated: written.last_updated.clone().or(cached.last_updated),
        reasoning_key: written.reasoning_key.clone().or(cached.reasoning_key),
        reasoning_style: written.reasoning_style.unwrap_or(cached.reasoning_style),
        tool_support: written
            .supports_tools
            .map_or(cached.tool_support, |supported| {
                if supported {
                    CapabilityEvidence::Supported
                } else {
                    CapabilityEvidence::Unsupported
                }
            }),
    }
}

/// The reasoning wire shape a hand-written catalog entry implies.
///
/// `apply_reasoning_options` takes the style as a parameter rather than
/// inferring it from the provider name; this function is where that inference
/// still lives, and it must reproduce it exactly, or an install that has not
/// run `pluto models sync` changes behavior under it. New knowledge arrives on
/// synced entries, which carry an explicit style.
fn derived_reasoning_style(config: &ModelConfig) -> ReasoningStyle {
    let reasons = !config.support_efforts.is_empty()
        || config.capabilities.iter().any(|capability| {
            matches!(
                capability,
                ModelCapability::Thinking | ModelCapability::AlwaysThinking
            )
        });
    match (reasons, config.provider.as_str()) {
        (false, _) => ReasoningStyle::None,
        (true, "openrouter") => ReasoningStyle::Nested,
        (true, _) => ReasoningStyle::Flat,
    }
}

/// How a model wants its reasoning level expressed on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningStyle {
    /// The model exposes no selectable reasoning parameter. Sending one is the
    /// single most common cause of a 400 after a mid-session model switch.
    #[default]
    None,
    /// `{"reasoning": {"effort": "..."}}` — OpenRouter's `reasoning` parameter.
    Nested,
    /// `{"reasoning_effort": "..."}` — the OpenAI spelling.
    Flat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    ImageIn,
    VideoIn,
    AudioIn,
    Thinking,
    AlwaysThinking,
    ToolUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    pub const ALL: [Self; 6] = [
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenAiRuntimeConfig {
    #[serde(default = "default_runtime_provider")]
    pub provider_id: String,
    pub model: String,
    #[serde(default = "default_runtime_base_url")]
    pub base_url: String,
    #[serde(default = "default_runtime_api_key_env")]
    pub api_key_env: String,
    /// Per-prompt-turn resource limits, as a `[runtime.budget]` table.
    #[serde(default)]
    pub budget: PromptTurnBudget,
    #[serde(default = "default_runtime_command_timeout")]
    pub command_timeout_secs: u64,
    #[serde(default = "default_runtime_output_bytes")]
    pub max_output_bytes: usize,
    #[serde(default = "default_runtime_file_bytes")]
    pub max_file_bytes: usize,
}

/// Built from the same `default_*` functions serde uses, so an absent
/// `[runtime]` section and an absent flag land on identical values. Two copies
/// of one set of defaults — one here, one in the CLI's argument resolver —
/// would be one edit away from disagreeing.
impl Default for OpenAiRuntimeConfig {
    fn default() -> Self {
        Self {
            provider_id: default_runtime_provider(),
            model: String::new(),
            base_url: default_runtime_base_url(),
            api_key_env: default_runtime_api_key_env(),
            budget: PromptTurnBudget::default(),
            command_timeout_secs: default_runtime_command_timeout(),
            max_output_bytes: default_runtime_output_bytes(),
            max_file_bytes: default_runtime_file_bytes(),
        }
    }
}

fn default_runtime_provider() -> String {
    "openai-compatible".to_string()
}

fn default_runtime_base_url() -> String {
    "https://api.openai.com/v1/chat/completions".to_string()
}

fn default_runtime_api_key_env() -> String {
    "OPENAI_API_KEY".to_string()
}

fn default_runtime_command_timeout() -> u64 {
    120
}

fn default_runtime_output_bytes() -> usize {
    64 * 1024
}

fn default_runtime_file_bytes() -> usize {
    16 * 1024 * 1024
}
#[derive(Debug, Deserialize)]
pub struct AgentConfig {
    /// Which agent to use by default (e.g. "build", "plan", or a custom name).
    #[serde(default = "default_active_agent")]
    pub active: String,
    /// Which provider to use (used for reserved agents if not overridden).
    /// Defaulted: an empty string is the "nothing chosen yet" the onboarding
    /// flow answers, not a parse error.
    #[serde(default)]
    pub active_provider: String,
}

/// Hand-written so the derive could not drift from the serde field defaults:
/// `derive(Default)` sets `active` to `""`, while an `[agent]` table that
/// omits `active` deserializes to `"build"` — one missing key, two outcomes.
impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            active: default_active_agent(),
            active_provider: String::new(),
        }
    }
}

fn default_active_agent() -> String {
    "build".to_string()
}

/// The `[providers.*]` table: every declared endpoint, keyed by section name.
///
/// One map, not a field per built-in provider. The typed fields were a second
/// list of provider names living beside the closed [`ProviderKind`] that
/// actually owns them, and the two could not be kept in agreement by the
/// compiler: adding a provider meant editing the struct, `has_endpoint`,
/// `selectable_bare_models` and `endpoint_config`, and forgetting one of them
/// compiled. Section *names* now come from the config, which is the only thing
/// that knows them; per-provider *defaults* (base URL, credential variable,
/// anonymous fallback) come from `ProviderKind`, which is the only thing that
/// can know those. Each fact is stated once.
///
/// A section naming a provider that is not implemented — `google` — parses
/// like any other and is rejected at the point of use by the provider
/// registry, which is where the message can say what to do about it.
///
/// [`ProviderKind`]: crate::providers::ProviderKind
#[derive(Debug, Deserialize, Default)]
#[serde(transparent)]
pub struct ProvidersConfig(BTreeMap<String, EndpointConfig>);

/// One `[providers.<name>]` section: where to reach an OpenAI-compatible
/// endpoint, and the model to ask for when no catalog entry names one.
///
/// Named for what it is, not for the first vendor that used it. As
/// `OpenRouterConfig` it was already the type behind *every* provider —
/// opencode, lmstudio and every custom endpoint deserialized into it — so the
/// name claimed a vendor relationship the type does not have, and reading
/// `providers.lmstudio: OpenRouterConfig` invited the conclusion that lmstudio
/// went through OpenRouter. The genuinely OpenRouter-specific code is the
/// catalog sync in `runtime::models` and the `providers::openrouter` adapter,
/// which keep the name because they earn it.
#[derive(Debug, Deserialize)]
pub struct EndpointConfig {
    #[serde(default)]
    pub model: String,
    pub base_url: Option<String>,
    #[serde(rename = "type", default = "default_provider_type")]
    pub provider_type: String,
    /// An inline key, which `credentials.rs` exists to discourage but serde
    /// still accepts. `SecretString` rather than `String` so this type can
    /// keep its derived `Debug`: it is a public field on a public config type,
    /// so the derive would otherwise print a live key into any `{:?}` that
    /// reaches a log.
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Explicit models.dev provider id for custom endpoints. Built-in
    /// providers use their stable mapping; custom endpoints never guess from
    /// model names.
    #[serde(default)]
    pub metadata_provider: Option<String>,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: None,
            provider_type: default_provider_type(),
            api_key: None,
            api_key_env: None,
            metadata_provider: None,
        }
    }
}

fn default_provider_type() -> String {
    "openai".to_string()
}

/// Limits applied when tools execute.
///
/// The limits live here rather than only on `[runtime]` because every entry
/// point needs them. An entry point that does not read this section falls back
/// to `ExecutionPolicy::default()`, whose 4 KiB output budget is sized for tests
/// and truncates ordinary source files mid-read.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolsConfig {
    /// Ceiling on a single tool's returned output.
    #[serde(default = "default_tool_output_bytes")]
    pub max_output_bytes: usize,
    /// Ceiling on bytes a tool will write, or walk when reading.
    #[serde(default = "default_tool_file_bytes")]
    pub max_file_bytes: usize,
    /// How long a `bash` command may run before its process group is killed.
    #[serde(default = "default_tool_command_timeout")]
    pub command_timeout_secs: u64,
    /// External executable implementing `pluto.external-runner/v1`.
    /// Without one, Pluto falls back to a built-in platform sandbox; without
    /// either, sandboxed bash calls require host approval.
    #[serde(default)]
    pub sandbox_runner: Option<SandboxRunnerConfig>,
    /// Whether to confine sandboxed bash calls at all.
    #[serde(default)]
    pub sandbox: SandboxMode,
    /// How host-execution requirements are resolved before the UI is asked.
    #[serde(default)]
    pub approval: ApprovalPolicy,
    /// External web-search integration, enabled by default. Set `enabled =
    /// false` to keep external search off.
    #[serde(default = "default_web_search_config")]
    pub web_search: Option<WebSearchConfig>,
}

/// Configuration for the provider-neutral `web_search` tool.
///
/// The default enables keyless metasearch because every query is sent to an
/// external service; set `enabled = false` to opt out. `provider` names the
/// adapter, while the tool's request and result contract stays independent of
/// that provider's wire format.
#[derive(Debug, Clone, Deserialize)]
pub struct WebSearchConfig {
    /// External network access is disabled unless this is explicitly true.
    #[serde(default)]
    pub enabled: bool,
    /// Backend adapter to construct.
    #[serde(default = "default_web_search_provider")]
    pub provider: String,
    /// Providers attempted after `provider` when a request fails transiently.
    /// The primary provider is removed from this list when the chain is built.
    #[serde(default = "default_web_search_fallback_providers")]
    pub fallback_providers: Vec<String>,
    /// Optional environment variable containing the provider credential.
    /// Providers with a built-in default may omit this; keyless providers do
    /// not need credentials at all.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Optional provider base URL. The selected backend supplies its own
    /// default endpoint when this is omitted.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Maximum time spent on one provider request, including response body.
    #[serde(default = "default_web_search_timeout")]
    pub timeout_secs: u64,
    /// Result count used when the model omits `max_results`.
    #[serde(default = "default_web_search_max_results")]
    pub default_max_results: usize,
}

fn default_web_search_provider() -> String {
    "metasearch".to_string()
}

fn default_web_search_config() -> Option<WebSearchConfig> {
    Some(WebSearchConfig {
        enabled: true,
        provider: default_web_search_provider(),
        fallback_providers: default_web_search_fallback_providers(),
        api_key_env: None,
        base_url: None,
        timeout_secs: default_web_search_timeout(),
        default_max_results: default_web_search_max_results(),
    })
}

fn default_web_search_fallback_providers() -> Vec<String> {
    ["tavily", "brave"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_web_search_timeout() -> u64 {
    30
}

fn default_web_search_max_results() -> usize {
    5
}

/// Whether Pluto may confine `bash` itself.
///
/// An explicit off switch exists because confinement is not always wanted: a
/// build that legitimately writes outside the workspace has no way to succeed
/// under the built-in policy, and "edit the code" is not an acceptable escape
/// hatch. `Off` also restores the pre-sandbox behavior exactly, which is what
/// makes the feature safe to roll out.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Use a configured runner, else a platform sandbox, else ask for approval.
    #[default]
    Auto,
    /// Never confine. Sandboxed calls require host approval, as before.
    Off,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SandboxRunnerConfig {
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
}

fn default_tool_output_bytes() -> usize {
    64 * 1024
}

fn default_tool_file_bytes() -> usize {
    16 * 1024 * 1024
}

fn default_tool_command_timeout() -> u64 {
    120
}

/// Hand-written so an absent `[tools]` section lands on the same values as an
/// empty one — a derived `Default` would zero the limits, and a zero output
/// budget is rejected by `ExecutionPolicy::new`.
impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            max_output_bytes: default_tool_output_bytes(),
            max_file_bytes: default_tool_file_bytes(),
            command_timeout_secs: default_tool_command_timeout(),
            sandbox_runner: None,
            sandbox: SandboxMode::default(),
            approval: ApprovalPolicy::Ask,
            web_search: default_web_search_config(),
        }
    }
}

impl EngineConfig {
    /// The catalog as configured, with nothing synced.
    ///
    /// Kept for callers that have no cache to offer. The full catalog comes
    /// from [`Self::model_descriptors_with`].
    pub fn model_descriptors(&self) -> BTreeMap<String, ModelDescriptor> {
        self.model_descriptors_with(&crate::models::ModelsFile::default())
    }

    /// The catalog a session selects from: synced entries, overlaid with the
    /// hand-written ones, plus each provider's bare model.
    ///
    /// The single merge point. Nothing else may re-derive descriptors — two
    /// places deciding what a model supports is how the picker and the request
    /// builder end up disagreeing, which is the shape of the original bug.
    ///
    /// Precedence is config-over-cache, per field: a synced entry supplies
    /// what the API knows, and any value the user wrote by hand wins over it.
    /// That keeps `models.toml` safe to regenerate while leaving a pin for the
    /// cases the API gets wrong.
    pub fn model_descriptors_with(
        &self,
        cache: &crate::models::ModelsFile,
    ) -> BTreeMap<String, ModelDescriptor> {
        // A cached model is only offered if its endpoint is configured. The
        // cache is a record of what a provider serves, not permission to dial
        // it: registering models for an unconfigured provider would demand a
        // credential the user never set up and fail the launch over a section
        // they do not have.
        let mut descriptors = cache
            .descriptors()
            .filter(|(_, descriptor)| self.providers.has_endpoint(&descriptor.provider))
            .collect::<BTreeMap<_, _>>();
        for (id, config) in &self.models {
            let configured = ModelDescriptor::from_config(id, config);
            let merged = match descriptors.remove(id) {
                Some(cached) => overlay(cached, config, configured),
                None => configured,
            };
            descriptors.insert(id.clone(), merged);
        }
        for (id, provider, wire_model) in self.providers.selectable_bare_models() {
            descriptors.entry(id.clone()).or_insert(ModelDescriptor {
                id,
                provider,
                wire_model,
                display_name: None,
                capabilities: Vec::new(),
                support_efforts: Vec::new(),
                max_context_size: None,
                max_output_size: None,
                release_date: None,
                last_updated: None,
                reasoning_key: None,
                reasoning_style: ReasoningStyle::None,
                tool_support: CapabilityEvidence::Unknown,
            });
        }
        descriptors
    }

    /// The registry key the session talks to: the catalog id when one is set,
    /// otherwise the provider named by `[agent] active_provider`.
    pub fn active_model(&self) -> &str {
        self.default_model
            .as_deref()
            .unwrap_or(&self.agent.active_provider)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let content = fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        // Two steps, and the two failures are different categories: the
        // document is not TOML, or it is TOML that does not fit. Neither
        // error is rendered — see `toml_diagnostic`.
        let document: toml::Table =
            toml::from_str(&content).map_err(|source| ConfigError::Parse {
                path: path.clone(),
                source: RedactedTomlError::syntax(&content, &source),
            })?;
        reject_removed_keys(&path, &document)?;
        let config: EngineConfig = document.try_into().map_err(|source| ConfigError::Parse {
            path,
            source: RedactedTomlError::shape(&content, &source),
        })?;
        Ok(config)
    }
}

/// Reject keys that were removed rather than renamed.
///
/// Scoped to the exact locations where each key was once supported, on purpose.
/// A whole-document search for `max_turns` would also fire on an unrelated key
/// that happens to share the name inside, say, a provider's extra settings, and
/// `deny_unknown_fields` on the containing structs would trade this precise
/// error for a blanket rejection of every unknown key — including the ones a
/// newer Pluto writes and this one should ignore.
fn reject_removed_keys(path: &Path, document: &toml::Table) -> Result<()> {
    const MAX_TURNS_REPLACEMENT: &str = "budget.max_model_requests";

    if let Some(runtime) = document.get("runtime").and_then(toml::Value::as_table)
        && runtime.contains_key("max_turns")
    {
        return Err(ConfigError::RemovedKey {
            path: path.to_path_buf(),
            key: "runtime.max_turns".to_string(),
            replacement: format!("runtime.{MAX_TURNS_REPLACEMENT}"),
        });
    }

    if let Some(agents) = document.get("agents").and_then(toml::Value::as_array) {
        for (index, agent) in agents.iter().enumerate() {
            let Some(agent) = agent.as_table() else {
                continue;
            };
            if agent.contains_key("max_turns") {
                // Name the agent rather than only the index: a user with eight
                // custom agents should not have to count `[[agents]]` blocks.
                let label = agent.get("name").and_then(toml::Value::as_str).map_or_else(
                    || format!("agents[{index}]"),
                    |name| format!("agents.{name}"),
                );
                return Err(ConfigError::RemovedKey {
                    path: path.to_path_buf(),
                    key: format!("{label}.max_turns"),
                    replacement: format!("{label}.{MAX_TURNS_REPLACEMENT}"),
                });
            }
        }
    }

    Ok(())
}

impl ProvidersConfig {
    /// The `[providers.<name>]` section with this name, if declared.
    pub fn get(&self, name: &str) -> Option<&EndpointConfig> {
        self.0.get(name)
    }

    /// Every declared section, name and endpoint, in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &EndpointConfig)> {
        self.0.iter().map(|(name, config)| (name.as_str(), config))
    }

    /// Every `[providers.<name>]` section this config declares.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Whether the config declares no `[providers.*]` section at all.
    ///
    /// This is the first-run state: not "a provider is misconfigured" but
    /// "no account has been named yet", which the CLI answers with onboarding
    /// rather than with a configuration error.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether this config has a `[providers.<name>]` section at all.
    ///
    /// Presence, not usability: the section is what says "I have an account
    /// here". Whether its credential resolves is the provider registry's
    /// question, asked at build time where the error can name the variable.
    pub fn has_endpoint(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// Declare a section programmatically. For tests and for hosts assembling
    /// a config without a file; the file path goes through `Deserialize`.
    pub fn insert(&mut self, name: impl Into<String>, config: EndpointConfig) {
        self.0.insert(name.into(), config);
    }

    /// Each endpoint that names its own model, as one selectable catalog
    /// entry `(id, provider, model)`. An endpoint without a model offers
    /// nothing to select: its models come from `[models.*]` instead.
    fn selectable_bare_models(&self) -> impl Iterator<Item = (String, String, String)> + '_ {
        self.iter()
            .filter(|(_, config)| !config.model.is_empty())
            .map(|(name, config)| (name.to_string(), name.to_string(), config.model.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::DEFAULT_MAX_ACTIVE_SECS;
    use crate::providers;

    /// The documentation and the generated template both say every section is
    /// optional. That is a serde property, not a prose one: an empty file, and
    /// an `[agent]` table missing `active_provider`, must parse to the same
    /// defaults the first-run template writes explicitly.
    #[test]
    fn an_empty_or_partial_config_parses_to_defaults() {
        let empty: EngineConfig = toml::from_str("").expect("empty config parses");
        assert_eq!(empty.agent.active, "build");
        assert_eq!(empty.agent.active_provider, "");
        assert!(empty.providers.is_empty());

        let partial: EngineConfig =
            toml::from_str("[agent]\nactive = \"plan\"\n").expect("partial [agent] parses");
        assert_eq!(partial.agent.active, "plan");
        assert_eq!(partial.agent.active_provider, "");
    }

    /// `EndpointConfig` derives `Debug` and `api_key` is a `pub` field on a
    /// public type in a library crate, so the derive prints whatever the field
    /// holds. With a `String` there it printed the live key; `SecretString`
    /// is what keeps the derive safe. Asserted through a parsed config rather
    /// than a hand-built struct, because the inline `api_key` arrives by
    /// deserialization and `#[serde(transparent)]` is the part that makes the
    /// swap invisible to the file format.
    #[test]
    fn an_inline_api_key_stays_out_of_the_endpoint_config_debug() {
        let config: EndpointConfig =
            toml::from_str(r#"api_key = "sk-or-v1-secret""#).expect("endpoint config");

        let rendered = format!("{config:?}");

        assert!(!rendered.contains("sk-or-v1-secret"), "{rendered}");
        assert_eq!(
            config.api_key.as_ref().map(SecretString::expose),
            Some("sk-or-v1-secret"),
            "redaction must not cost the value itself"
        );
    }

    fn write_config(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("config.toml");
        fs::write(&path, body).expect("write config");
        path
    }

    /// Everything a caller can print: the message, the `Debug`, and every
    /// link of the source chain the CLI's `{error:#}` walks.
    fn full_rendering(error: &ConfigError) -> String {
        let mut rendered = format!("{error} | {error:?}");
        let mut source: Option<&dyn std::error::Error> = std::error::Error::source(error);
        while let Some(link) = source {
            rendered.push_str(&format!(" | {link} | {link:?}"));
            source = link.source();
        }
        rendered
    }

    /// R01. An inline `api_key` next to a syntax mistake put the key in the
    /// startup error, which the CLI prints and users paste into issues.
    #[test]
    fn a_malformed_config_keeps_an_inline_key_out_of_the_error() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = write_config(
            directory.path(),
            "[providers.openrouter]\napi_key = \"sk-or-v1-REVIEWSECRET\" trailing\n",
        );

        let error = EngineConfig::load(&path).expect_err("malformed");

        let rendered = full_rendering(&error);
        assert!(!rendered.contains("sk-or-v1-REVIEWSECRET"), "{rendered}");
        assert!(rendered.contains("line 2"), "{rendered}");
    }

    /// The second route: the file is valid TOML, but a value does not fit the
    /// target type, and `serde` quotes the rejected value in its own message
    /// with no source excerpt involved. A key pasted onto the wrong line is
    /// how it reaches a closed enum.
    #[test]
    fn a_wrongly_typed_config_value_stays_out_of_the_error() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = write_config(
            directory.path(),
            "[tools]\napproval = \"sk-or-v1-REVIEWSECRET\"\n",
        );

        let error = EngineConfig::load(&path).expect_err("wrong type");

        let rendered = full_rendering(&error);
        assert!(!rendered.contains("sk-or-v1-REVIEWSECRET"), "{rendered}");
    }

    mod merge {
        use super::*;
        use crate::models::{CachedModel, ModelsFile};

        const SONNET: &str = "openrouter/anthropic/claude-sonnet-4.5";

        fn cache() -> ModelsFile {
            let mut file = ModelsFile::default();
            file.providers.insert(
                "openrouter".to_string(),
                BTreeMap::from([(
                    "anthropic/claude-sonnet-4.5".to_string(),
                    CachedModel {
                        display_name: Some("Anthropic: Claude Sonnet 4.5".to_string()),
                        max_context_size: Some(200_000),
                        max_output_size: Some(64_000),
                        capabilities: vec![ModelCapability::ToolUse, ModelCapability::Thinking],
                        support_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                        reasoning_style: ReasoningStyle::Nested,
                        tool_support: CapabilityEvidence::Supported,
                        ..CachedModel::default()
                    },
                )]),
            );
            file
        }

        fn config(body: &str) -> EngineConfig {
            toml::from_str(body).expect("config parses")
        }

        const OPENROUTER_ENDPOINT: &str = r#"
            [agent]
            active_provider = "openrouter"
            [providers.openrouter]
            model = ""
        "#;

        #[test]
        fn synced_models_are_selectable_without_any_catalog_entry() {
            let descriptors = config(OPENROUTER_ENDPOINT).model_descriptors_with(&cache());

            let sonnet = &descriptors[SONNET];
            assert_eq!(sonnet.provider, "openrouter");
            assert_eq!(sonnet.wire_model, "anthropic/claude-sonnet-4.5");
            assert_eq!(sonnet.max_context_size, Some(200_000));
            assert_eq!(sonnet.reasoning_style, ReasoningStyle::Nested);
        }

        /// The cache records what a provider serves; it is not permission to
        /// dial one. Offering a model from an unconfigured endpoint would make
        /// the registry demand a credential for a section the user never wrote.
        #[test]
        fn synced_models_for_an_unconfigured_endpoint_are_not_offered() {
            let bare = config(
                r#"
                [agent]
                active_provider = "lmstudio"
                [providers.lmstudio]
                model = "local"
            "#,
            );

            let descriptors = bare.model_descriptors_with(&cache());

            assert!(
                !descriptors.contains_key(SONNET),
                "{:?}",
                descriptors.keys()
            );
        }

        /// The point of keeping `[models]`: a value the API gets wrong stays
        /// pinnable, and a regenerated cache does not undo the pin.
        #[test]
        fn a_hand_written_value_wins_over_the_synced_one() {
            let pinned = config(&format!(
                r#"
                {OPENROUTER_ENDPOINT}
                [models."{SONNET}"]
                max_context_size = 32768
            "#
            ));

            let sonnet = &pinned.model_descriptors_with(&cache())[SONNET];

            assert_eq!(sonnet.max_context_size, Some(32_768));
        }

        #[test]
        fn explicit_tool_overrides_distinguish_true_false_from_missing() {
            let unknown = CachedModel {
                tool_support: CapabilityEvidence::Unknown,
                ..CachedModel::default()
            };
            let mut unknown_cache = ModelsFile::default();
            unknown_cache.providers.insert(
                "openrouter".to_string(),
                BTreeMap::from([("unknown".to_string(), unknown)]),
            );

            let enabled = config(
                r#"
                [agent]
                active_provider = "openrouter"
                [providers.openrouter]
                model = ""
                [models."openrouter/unknown"]
                supports_tools = true
                "#,
            );
            assert_eq!(
                enabled.model_descriptors_with(&unknown_cache)["openrouter/unknown"].tool_support,
                CapabilityEvidence::Supported
            );

            let disabled = config(
                r#"
                [agent]
                active_provider = "openrouter"
                [providers.openrouter]
                model = ""
                [models."openrouter/unknown"]
                supports_tools = false
                "#,
            );
            assert_eq!(
                disabled.model_descriptors_with(&unknown_cache)["openrouter/unknown"].tool_support,
                CapabilityEvidence::Unsupported
            );
        }

        /// An override that pins one field must not blank the rest — including
        /// the routing, which a partial entry does not restate and without
        /// which the model routes nowhere.
        #[test]
        fn an_override_keeps_every_field_it_does_not_mention() {
            let pinned = config(&format!(
                r#"
                {OPENROUTER_ENDPOINT}
                [models."{SONNET}"]
                max_context_size = 32768
            "#
            ));

            let sonnet = &pinned.model_descriptors_with(&cache())[SONNET];

            assert_eq!(sonnet.provider, "openrouter");
            assert_eq!(sonnet.wire_model, "anthropic/claude-sonnet-4.5");
            assert_eq!(sonnet.max_output_size, Some(64_000));
            assert_eq!(sonnet.reasoning_style, ReasoningStyle::Nested);
            assert_eq!(
                sonnet.display_name.as_deref(),
                Some("Anthropic: Claude Sonnet 4.5")
            );
            assert_eq!(
                sonnet.support_efforts,
                vec![ReasoningEffort::Low, ReasoningEffort::High]
            );
        }

        /// The escape hatch for the case this whole change is about: if the
        /// synced style is wrong for an endpoint, saying so must stick.
        #[test]
        fn a_pinned_reasoning_style_overrides_the_synced_one() {
            let pinned = config(&format!(
                r#"
                {OPENROUTER_ENDPOINT}
                [models."{SONNET}"]
                reasoning_style = "none"
            "#
            ));

            let sonnet = &pinned.model_descriptors_with(&cache())[SONNET];

            assert_eq!(sonnet.reasoning_style, ReasoningStyle::None);
        }

        /// A catalog entry with no synced counterpart is untouched by the
        /// merge — this is every install that has never run a sync.
        #[test]
        fn an_unsynced_catalog_entry_behaves_as_it_always_did() {
            let hand_written = config(
                r#"
                [agent]
                active_provider = "openrouter"
                [providers.openrouter]
                model = ""
                [models."openrouter/custom"]
                provider = "openrouter"
                model = "vendor/custom"
                capabilities = ["thinking"]
            "#,
            );

            let custom =
                &hand_written.model_descriptors_with(&ModelsFile::default())["openrouter/custom"];

            assert_eq!(custom.reasoning_style, ReasoningStyle::Nested);
            assert_eq!(custom.tool_support, CapabilityEvidence::Unknown);
        }
    }

    /// `max_turns` was removed, not renamed. The engine tolerates unknown keys
    /// on purpose (a newer Pluto may write config an older binary reads), so
    /// without this check a stale `max_turns` would be silently ignored and the
    /// agent would run under a budget the user never chose.
    #[test]
    fn the_removed_max_turns_key_is_rejected_with_its_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");

        let path = write_config(
            dir.path(),
            "[runtime]\nmodel = \"provider/model\"\nmax_turns = 40\n",
        );
        let error = EngineConfig::load(&path).expect_err("runtime.max_turns must be rejected");
        let message = error.to_string();
        assert!(message.contains("runtime.max_turns"), "{message}");
        assert!(
            message.contains("runtime.budget.max_model_requests"),
            "{message}"
        );

        let path = write_config(
            dir.path(),
            "[[agents]]\nname = \"reviewer\"\nprovider = \"mock\"\nsystem_prompt = \"x\"\nmax_turns = 40\n",
        );
        let error = EngineConfig::load(&path).expect_err("agents max_turns must be rejected");
        let message = error.to_string();
        // Named, not indexed: a user with eight custom agents should not have
        // to count `[[agents]]` blocks to find the one at fault.
        assert!(message.contains("agents.reviewer.max_turns"), "{message}");
    }

    /// The removed-key check must not turn into a blanket unknown-key
    /// rejection: an older binary reading config written by a newer one has to
    /// keep working.
    #[test]
    fn unrelated_unknown_keys_are_still_tolerated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "[agent]\nactive_provider = \"lmstudio\"\n\n[providers]\n\n[runtime]\nmodel = \"provider/model\"\nsome_future_key = 3\n\n[runtime.budget]\nmax_model_requests = 12\n",
        );
        let config = EngineConfig::load(&path).expect("unknown keys must not fail the load");
        let runtime = config.runtime.expect("runtime section");
        assert_eq!(runtime.budget.max_model_requests.get(), 12);
        // The dimensions the file did not name keep their defaults.
        assert_eq!(runtime.budget.max_active_secs, DEFAULT_MAX_ACTIVE_SECS);
    }

    /// The interactive TUI reached tools through `ExecutionPolicy::default()`,
    /// whose 4 KiB budget truncated a 250-line source file mid-read and forced
    /// the model to page through it. Tool limits are configuration, and their
    /// defaults have to be usable when the section is absent entirely.
    #[test]
    fn tool_limits_default_to_usable_values_with_or_without_a_section() {
        let absent: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers]
            "#,
        )
        .unwrap();
        let empty: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers]
            [tools]
            "#,
        )
        .unwrap();

        for tools in [absent.tools, empty.tools] {
            assert_eq!(tools.max_output_bytes, 64 * 1024);
            assert_eq!(tools.max_file_bytes, 16 * 1024 * 1024);
            assert_eq!(tools.command_timeout_secs, 120);
            assert!(tools.sandbox_runner.is_none());
            assert_eq!(tools.approval, ApprovalPolicy::Ask);
            // Comfortably past the 4 KiB that caused the paging, and accepted
            // by the policy constructor rather than rejected as too small.
            assert!(tools.max_output_bytes > 16 * 1024);
        }
    }

    #[test]
    fn tool_limits_are_overridable() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers]
            [tools]
            max_output_bytes = 4096
            command_timeout_secs = 30
            "#,
        )
        .unwrap();
        assert_eq!(config.tools.max_output_bytes, 4096);
        assert_eq!(config.tools.command_timeout_secs, 30);
        // Unset fields keep their default rather than zeroing.
        assert_eq!(config.tools.max_file_bytes, 16 * 1024 * 1024);
    }

    #[test]
    fn web_search_defaults_to_enabled_keyless_metasearch() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers.lmstudio]
            model = "local-model"
            "#,
        )
        .unwrap();
        let search = config.tools.web_search.expect("web search default");
        assert!(search.enabled);
        assert_eq!(search.provider, "metasearch");
        assert_eq!(search.fallback_providers, vec!["tavily", "brave"]);
        assert_eq!(search.api_key_env, None);
        assert_eq!(search.base_url, None);
        assert_eq!(search.timeout_secs, 30);
        assert_eq!(search.default_max_results, 5);

        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers.lmstudio]
            model = "local-model"
            [tools.web_search]
            enabled = true
            "#,
        )
        .unwrap();
        let search = config.tools.web_search.unwrap();
        assert!(search.enabled);
        assert_eq!(search.provider, "metasearch");
        assert_eq!(search.fallback_providers, vec!["tavily", "brave"]);
        assert_eq!(search.api_key_env, None);
        assert_eq!(search.base_url, None);
        assert_eq!(search.timeout_secs, 30);
        assert_eq!(search.default_max_results, 5);
    }

    #[test]
    fn approval_policy_is_global_configurable_and_fail_closed_by_default() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers]
            [tools]
            approval = "auto_approve"
            "#,
        )
        .unwrap();
        assert_eq!(config.tools.approval, ApprovalPolicy::AutoApprove);
    }

    #[test]
    fn sandbox_runner_is_an_argv_boundary_not_a_shell_template() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers]
            [tools.sandbox_runner]
            executable = "podman"
            args = ["run", "--rm", "pluto-runner"]
            "#,
        )
        .unwrap();
        let runner = config.tools.sandbox_runner.unwrap();
        assert_eq!(runner.executable, "podman");
        assert_eq!(runner.args, ["run", "--rm", "pluto-runner"]);
    }

    /// The catalog is how one endpoint offers several models: entries share a
    /// provider and differ only in the model they ask for. The entry key is the
    /// id `default_model` selects, and `active_model` prefers it over the bare
    /// provider name.
    #[test]
    fn model_catalog_entries_share_a_provider_and_name_the_default() {
        let config: EngineConfig = toml::from_str(
            r#"
            default_model = "opencode/deepseek-v4-flash-free"
            [agent]
            active_provider = "opencode"
            [providers.opencode]
            model = "deepseek-v4-flash-free"
            base_url = "https://opencode.ai/zen/v1"
            [providers.openrouter]
            model = "openrouter/free"
            [models."opencode/deepseek-v4-flash-free"]
            provider = "opencode"
            model = "deepseek-v4-flash-free"
            max_context_size = 200000
            [models."openrouter/ling-tiny-free"]
            provider = "openrouter"
            model = "inclusionai/ling-3.0-tiny:free"
            max_context_size = 262144
            "#,
        )
        .unwrap();

        assert_eq!(config.active_model(), "opencode/deepseek-v4-flash-free");
        let entry = &config.models["opencode/deepseek-v4-flash-free"];
        assert_eq!(entry.provider, "opencode");
        // The id is a label; the wire model is what the endpoint is asked for.
        assert_eq!(entry.model, "deepseek-v4-flash-free");
        assert_eq!(entry.max_context_size, Some(200_000));
        assert_eq!(
            config.models["openrouter/ling-tiny-free"].model,
            "inclusionai/ling-3.0-tiny:free"
        );
    }

    #[test]
    fn config_accepts_openai_compatible_provider_metadata_for_the_picker() {
        let config: EngineConfig = toml::from_str(
            r#"
            default_model = "dragfire/gpt-5.4"
            default_reasoning_effort = "high"
            [agent]
            active_provider = "dragfire"
            [providers.dragfire]
            type = "openai"
            base_url = "https://example.test/v1"
            api_key_env = "DRAGFIRE_API_KEY"
            [models."dragfire/gpt-5.4"]
            provider = "dragfire"
            model = "gpt-5.4"
            max_context_size = 1048576
            max_output_size = 32768
            capabilities = ["thinking", "tool_use"]
            display_name = "GPT-5.4"
            support_efforts = ["minimal", "low", "medium", "high", "xhigh"]
            reasoning_key = "reasoning_details"
            "#,
        )
        .unwrap();

        let provider = config
            .providers
            .get("dragfire")
            .expect("the custom section is declared");
        assert_eq!(provider.provider_type, "openai");
        assert_eq!(provider.api_key_env.as_deref(), Some("DRAGFIRE_API_KEY"));
        assert_eq!(config.default_reasoning_effort, Some(ReasoningEffort::High));
        let model = &config.models["dragfire/gpt-5.4"];
        assert_eq!(model.max_output_size, Some(32_768));
        assert_eq!(model.support_efforts[3], ReasoningEffort::High);
        assert_eq!(model.reasoning_key.as_deref(), Some("reasoning_details"));
    }

    #[test]
    fn model_descriptor_conversion_keeps_catalog_identity_and_metadata() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "dragfire"
            [providers]
            [models."dragfire/gpt-5.4"]
            provider = "dragfire"
            model = "gpt-5.4"
            display_name = "GPT-5.4"
            capabilities = ["thinking", "tool_use"]
            support_efforts = ["low", "high"]
            max_context_size = 1048576
            max_output_size = 32768
            reasoning_key = "reasoning_details"
            "#,
        )
        .unwrap();

        let descriptors = config.model_descriptors();
        assert_eq!(
            descriptors["dragfire/gpt-5.4"],
            ModelDescriptor {
                id: "dragfire/gpt-5.4".into(),
                provider: "dragfire".into(),
                wire_model: "gpt-5.4".into(),
                display_name: Some("GPT-5.4".into()),
                capabilities: vec![ModelCapability::Thinking, ModelCapability::ToolUse],
                support_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                max_context_size: Some(1_048_576),
                max_output_size: Some(32_768),
                release_date: None,
                last_updated: None,
                reasoning_key: Some("reasoning_details".into()),
                // A custom provider that declares thinking gets the flat
                // spelling: only openrouter is known to take the nested one.
                reasoning_style: ReasoningStyle::Flat,
                tool_support: CapabilityEvidence::Unknown,
            }
        );
    }

    #[test]
    fn model_descriptors_include_every_selectable_bare_provider() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "dragfire"
            [providers.opencode]
            model = "built-in-model"
            [providers.dragfire]
            type = "openai"
            model = "custom-model"
            base_url = "https://example.test/v1"
            api_key = "test-key"
            "#,
        )
        .unwrap();

        let descriptors = config.model_descriptors();
        assert_eq!(descriptors["opencode"].wire_model, "built-in-model");
        assert_eq!(descriptors["dragfire"].wire_model, "custom-model");
    }

    /// A config predating the catalog still resolves: no `[models]`, no
    /// `default_model`, and the active provider names its own model.
    #[test]
    fn active_model_falls_back_to_the_active_provider() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers.lmstudio]
            model = "local-model"
            "#,
        )
        .unwrap();
        assert_eq!(config.active_model(), "lmstudio");
        assert!(config.models.is_empty());
    }

    /// Tools must not inherit the credential this process authenticates with.
    #[test]
    fn configured_providers_contribute_their_credential_to_the_exclusion_list() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers.lmstudio]
            model = "local-model"
            [providers.openrouter]
            model = "openrouter/free"
            "#,
        )
        .unwrap();
        let excluded =
            providers::credential_environment(&config.providers, &config.model_descriptors());
        assert!(excluded.contains(&"DUMMY_KEY".to_string()), "{excluded:?}");
        assert!(
            excluded.contains(&"OPENROUTER_API_KEY".to_string()),
            "{excluded:?}"
        );
        assert!(
            !excluded.contains(&"OPENCODE_API_KEY".to_string()),
            "{excluded:?}"
        );
    }

    /// `[providers.google]` still parses — `GoogleConfig` exists so the
    /// section is recognized rather than silently swallowed by serde's
    /// default unknown-field tolerance — but there is no working provider
    /// behind it. `providers::build_registry` is the layer that turns this
    /// into a startup error instead of a panic on first use; see
    /// `providers::catalog_tests::configuring_google_fails_the_registry_build_with_a_clear_error`.
    #[test]
    fn google_section_still_parses_so_build_registry_can_reject_it_clearly() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "lmstudio"
            [providers.lmstudio]
            model = "local-model"
            [providers.google]
            model = "gemini-2.0-flash"
            "#,
        )
        .unwrap();
        assert!(config.providers.has_endpoint("google"));
    }

    /// The OpenCode key must be hidden from tools on the same terms as every
    /// other credential — it is the one this install authenticates with by
    /// default, so a `bash` command must not be able to echo it back.
    #[test]
    fn opencode_credential_is_excluded_from_the_tool_environment() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "opencode"
            [providers.opencode]
            model = "deepseek-v4-flash-free"
            "#,
        )
        .unwrap();
        let excluded =
            providers::credential_environment(&config.providers, &config.model_descriptors());
        assert!(
            excluded.contains(&"OPENCODE_API_KEY".to_string()),
            "{excluded:?}"
        );
    }

    /// A provider named *only* through the `[models.*]` catalog — no bare
    /// `[providers.opencode]` section at all — still gets its provider built
    /// by `register_catalog`, so its credential must still land in the
    /// exclusion list. A `credential_environment` that inspects only the bare
    /// sections leaves a catalog-only provider's key readable by `bash`.
    #[test]
    fn catalog_only_provider_credential_is_excluded_from_the_tool_environment() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "opencode"

            [providers]

            [models."cat/model"]
            model = "m"
            provider = "opencode"
            "#,
        )
        .unwrap();
        let excluded =
            providers::credential_environment(&config.providers, &config.model_descriptors());
        assert!(
            excluded.contains(&"OPENCODE_API_KEY".to_string()),
            "{excluded:?}"
        );
    }

    /// A provider named through *both* a bare `[providers.x]` section and a
    /// `[models.*]` catalog entry must contribute its credential exactly
    /// once — the two "is this provider configured" checks must not each
    /// add their own copy of the same variable.
    #[test]
    fn provider_named_in_both_bare_section_and_catalog_is_excluded_exactly_once() {
        let config: EngineConfig = toml::from_str(
            r#"
            [agent]
            active_provider = "opencode"
            [providers.opencode]
            model = "deepseek-v4-flash-free"

            [models."cat/model"]
            model = "m"
            provider = "opencode"
            "#,
        )
        .unwrap();
        let excluded =
            providers::credential_environment(&config.providers, &config.model_descriptors());
        let occurrences = excluded
            .iter()
            .filter(|var| *var == "OPENCODE_API_KEY")
            .count();
        assert_eq!(occurrences, 1, "{excluded:?}");
    }

    /// Every closed `ProviderKind` variant's credential must be reachable
    /// through the exclusion list when that variant is the *only* thing a
    /// config configures — named solely through the catalog, with no bare
    /// section at all. This is the guard against the actual failure mode:
    /// a new `ProviderKind` variant added to `providers::mod` without its
    /// credential being covered by `credential_environment`, silently
    /// leaving a new provider's key readable by tools.
    #[test]
    fn every_provider_kind_credential_is_excluded_when_named_only_through_the_catalog() {
        for kind in providers::ProviderKind::all() {
            let mut models = BTreeMap::new();
            models.insert(
                "cat/model".to_string(),
                ModelDescriptor {
                    id: "cat/model".to_string(),
                    provider: kind.as_str().to_string(),
                    wire_model: "m".to_string(),
                    ..Default::default()
                },
            );
            let providers_config = ProvidersConfig::default();
            let excluded = providers::credential_environment(&providers_config, &models);
            assert!(
                excluded.contains(&kind.credential_env().to_string()),
                "provider kind {kind:?} named only via the catalog did not have its \
                 credential ({}) excluded: {excluded:?}",
                kind.credential_env()
            );
        }
    }
}
