use anyhow::{Context, Result};
use serde::Deserialize;

use crate::agent::AgentSpec;
use std::collections::BTreeMap;
use std::fs;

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
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub agents: Vec<AgentSpec>,
    pub log_level: Option<String>,
    #[serde(default)]
    pub runtime: Option<OpenAiRuntimeConfig>,
}

/// One selectable model: which endpoint serves it, and what to call it there.
#[derive(Debug, Clone, Deserialize)]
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
    #[serde(default = "default_runtime_max_turns")]
    pub max_turns: usize,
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

fn default_runtime_max_turns() -> usize {
    80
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
}

/// An OpenAI-compatible endpoint: where to reach it, and the model to ask for
/// when no catalog entry names one.
#[derive(Debug, Deserialize)]
pub struct OpenRouterConfig {
    pub model: String,
    pub base_url: Option<String>,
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
        }
    }
}

impl EngineConfig {
    /// The registry key the session talks to: the catalog id when one is set,
    /// otherwise the provider named by `[agent] active_provider`.
    pub fn active_model(&self) -> &str {
        self.default_model
            .as_deref()
            .unwrap_or(&self.agent.active_provider)
    }

    pub fn load(path: &str) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {}", path))?;
        let config: EngineConfig =
            toml::from_str(&content).context("Failed to parse TOML config")?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers;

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
