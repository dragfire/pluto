use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;

#[derive(Debug, Deserialize, Default)]
pub struct EngineConfig {
    pub agent: AgentConfig,
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub agents: Vec<crate::agent::AgentSpec>,
    pub log_level: Option<String>,
    #[serde(default)]
    pub runtime: Option<OpenAiRuntimeConfig>,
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
    pub google: Option<GoogleConfig>,
    pub lmstudio: Option<OpenRouterConfig>,
}

#[derive(Debug, Deserialize)]
pub struct OpenRouterConfig {
    pub model: String,
    pub base_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GoogleConfig {
    pub model: String,
}

/// Which tools are available and the limits they run under.
///
/// The limits live here rather than only on `[runtime]` because every entry
/// point needs them: the interactive TUI previously fell back to
/// `ExecutionPolicy::default()`, whose 4 KiB output budget is sized for tests
/// and truncated ordinary source files mid-read.
#[derive(Debug, Deserialize)]
pub struct ToolsConfig {
    #[serde(default)]
    pub enabled: Vec<String>,
    /// Ceiling on a single tool's returned output.
    #[serde(default = "default_tool_output_bytes")]
    pub max_output_bytes: usize,
    /// Ceiling on bytes a tool will write, or walk when reading.
    #[serde(default = "default_tool_file_bytes")]
    pub max_file_bytes: usize,
    /// How long a `bash` command may run before its process group is killed.
    #[serde(default = "default_tool_command_timeout")]
    pub command_timeout_secs: u64,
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
            enabled: Vec::new(),
            max_output_bytes: default_tool_output_bytes(),
            max_file_bytes: default_tool_file_bytes(),
            command_timeout_secs: default_tool_command_timeout(),
        }
    }
}

impl EngineConfig {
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
            enabled = ["read_file"]
            max_output_bytes = 4096
            command_timeout_secs = 30
            "#,
        )
        .unwrap();
        assert_eq!(config.tools.enabled, vec!["read_file".to_string()]);
        assert_eq!(config.tools.max_output_bytes, 4096);
        assert_eq!(config.tools.command_timeout_secs, 30);
        // Unset fields keep their default rather than zeroing.
        assert_eq!(config.tools.max_file_bytes, 16 * 1024 * 1024);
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
            [providers.google]
            model = "gemini-2.0-flash"
            "#,
        )
        .unwrap();
        let excluded = providers::credential_environment(&config.providers);
        assert!(excluded.contains(&"DUMMY_KEY".to_string()), "{excluded:?}");
        assert!(
            excluded.contains(&"GEMINI_API_KEY".to_string()),
            "{excluded:?}"
        );
        // Providers that are not configured read no key, so exclude nothing.
        assert!(
            !excluded.contains(&"OPENROUTER_API_KEY".to_string()),
            "{excluded:?}"
        );
    }
}
