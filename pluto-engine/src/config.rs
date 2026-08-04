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

#[derive(Debug, Deserialize, Default)]
pub struct ToolsConfig {
    #[serde(default)]
    pub enabled: Vec<String>,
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
