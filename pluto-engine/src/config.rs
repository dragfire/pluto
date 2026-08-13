use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::agent::{AgentSpec, PromptTurnBudget};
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
    #[error("unable to parse configuration {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    /// A key that used to be supported and now has a replacement.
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
    pub agent: AgentConfig,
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
}

/// One selectable model: which endpoint serves it, and what to call it there.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ModelConfig {
    /// Key in `[providers]` — the endpoint and credential this model uses.
    pub provider: String,
    /// Model identifier as the endpoint expects it on the wire.
    pub model: String,
    /// Tokens this model accepts. Feeds the context meter when the UI has no
    /// explicit `context_limit`, so a catalog entry does not have to be
    /// re-stated per install.
    #[serde(default)]
    pub max_context_size: Option<u32>,
    /// Maximum output tokens advertised by the serving endpoint.
    #[serde(default)]
    pub max_output_size: Option<u32>,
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
    pub reasoning_key: Option<String>,
}

impl ModelDescriptor {
    /// Convert one validated catalog entry without exposing the TOML type to
    /// consumers that only need model metadata.
    pub fn from_config(id: impl Into<String>, config: &ModelConfig) -> Self {
        Self {
            id: id.into(),
            provider: config.provider.clone(),
            wire_model: config.model.clone(),
            display_name: config.display_name.clone(),
            capabilities: config.capabilities.clone(),
            support_efforts: config.support_efforts.clone(),
            max_context_size: config.max_context_size,
            max_output_size: config.max_output_size,
            reasoning_key: config.reasoning_key.clone(),
        }
    }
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
#[derive(Debug, Deserialize, Default)]
pub struct AgentConfig {
    /// Which agent to use by default (e.g. "build", "plan", or a custom name).
    #[serde(default = "default_active_agent")]
    pub active: String,
    /// Which provider to use (used for reserved agents if not overridden).
    pub active_provider: String,
}

fn default_active_agent() -> String {
    "build".to_string()
}

#[derive(Debug, Deserialize, Default)]
pub struct ProvidersConfig {
    pub openrouter: Option<OpenRouterConfig>,
    /// Parsed but not usable: there is no working Google provider behind it.
    /// Kept as a field (rather than dropped from the struct) so a config
    /// containing `[providers.google]` is recognized and rejected with a
    /// clear error by `providers::build_registry`, instead of being silently
    /// ignored by serde's default unknown-field tolerance.
    pub google: Option<GoogleConfig>,
    pub lmstudio: Option<OpenRouterConfig>,
    /// OpenCode Zen — OpenAI-compatible, credential in `OPENCODE_API_KEY`.
    pub opencode: Option<OpenRouterConfig>,
    /// Additional named OpenAI-compatible providers. This keeps the provider
    /// namespace open for entries such as `[providers.dragfire]` without
    /// weakening the closed built-in provider registry.
    #[serde(flatten)]
    pub additional: BTreeMap<String, OpenRouterConfig>,
}

/// An OpenAI-compatible endpoint: where to reach it, and the model to ask for
/// when no catalog entry names one.
#[derive(Debug, Deserialize)]
pub struct OpenRouterConfig {
    #[serde(default)]
    pub model: String,
    pub base_url: Option<String>,
    #[serde(rename = "type", default = "default_provider_type")]
    pub provider_type: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
}

impl Default for OpenRouterConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: None,
            provider_type: default_provider_type(),
            api_key: None,
            api_key_env: None,
        }
    }
}

fn default_provider_type() -> String {
    "openai".to_string()
}

/// Shape of `[providers.google]`, retained only so the section is
/// distinguishable from an unknown key. See [`ProvidersConfig::google`].
#[derive(Debug, Deserialize)]
pub struct GoogleConfig {
    pub model: String,
}

/// Limits applied when tools execute.
///
/// The limits live here rather than only on `[runtime]` because every entry
/// point needs them: the interactive TUI previously fell back to
/// `ExecutionPolicy::default()`, whose 4 KiB output budget is sized for tests
/// and truncated ordinary source files mid-read.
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
    /// Without one, sandboxed bash calls fail closed.
    #[serde(default)]
    pub sandbox_runner: Option<SandboxRunnerConfig>,
    /// How host-execution requirements are resolved before the UI is asked.
    #[serde(default)]
    pub approval: ApprovalPolicy,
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
            approval: ApprovalPolicy::Ask,
        }
    }
}

impl EngineConfig {
    /// Return the public catalog representation used by frontends.
    pub fn model_descriptors(&self) -> BTreeMap<String, ModelDescriptor> {
        let mut descriptors = self
            .models
            .iter()
            .map(|(id, config)| (id.clone(), ModelDescriptor::from_config(id, config)))
            .collect::<BTreeMap<_, _>>();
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
                reasoning_key: None,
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
        let document: toml::Table =
            toml::from_str(&content).map_err(|source| ConfigError::Parse {
                path: path.clone(),
                source,
            })?;
        reject_removed_keys(&path, &document)?;
        let config: EngineConfig = document
            .try_into()
            .map_err(|source| ConfigError::Parse { path, source })?;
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
    fn selectable_bare_models(&self) -> impl Iterator<Item = (String, String, String)> + '_ {
        let builtins = [
            ("openrouter", self.openrouter.as_ref()),
            ("opencode", self.opencode.as_ref()),
            ("lmstudio", self.lmstudio.as_ref()),
        ]
        .into_iter()
        .filter_map(|(name, config)| {
            let config = config.filter(|config| !config.model.is_empty())?;
            Some((name.to_string(), name.to_string(), config.model.clone()))
        });
        let additional = self
            .additional
            .iter()
            .filter(|(_, config)| !config.model.is_empty())
            .map(|(name, config)| (name.clone(), name.clone(), config.model.clone()));
        builtins.chain(additional)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::DEFAULT_MAX_ACTIVE_SECS;
    use crate::providers;

    fn write_config(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("pluto.toml");
        fs::write(&path, body).expect("write config");
        path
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

        let provider = &config.providers.additional["dragfire"];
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
                reasoning_key: Some("reasoning_details".into()),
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
        let excluded = providers::credential_environment(&config.providers, &config.models);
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
        assert!(config.providers.google.is_some());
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
        let excluded = providers::credential_environment(&config.providers, &config.models);
        assert!(
            excluded.contains(&"OPENCODE_API_KEY".to_string()),
            "{excluded:?}"
        );
    }

    /// A provider named *only* through the `[models.*]` catalog — no bare
    /// `[providers.opencode]` section at all — still gets its provider built
    /// by `register_catalog`, so its credential must still land in the
    /// exclusion list. This is the reproduction for the credential-exposure
    /// bug: `credential_environment` used to inspect only the bare sections,
    /// so a catalog-only provider's key stayed readable by `bash`.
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
        let excluded = providers::credential_environment(&config.providers, &config.models);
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
        let excluded = providers::credential_environment(&config.providers, &config.models);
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
                ModelConfig {
                    provider: kind.as_str().to_string(),
                    model: "m".to_string(),
                    max_context_size: None,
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
