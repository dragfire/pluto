use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;

#[derive(Debug, Deserialize, Default)]
pub struct EngineConfig {
    pub agent: AgentConfig,
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    pub log_level: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct AgentConfig {
    pub active_provider: String,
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
