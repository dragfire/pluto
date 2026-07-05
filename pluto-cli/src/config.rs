use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;

#[derive(Debug, Deserialize, Default)]
pub struct CliConfig {
    #[serde(default)]
    pub theme: ThemeConfig,
}

#[derive(Debug, Deserialize)]
pub struct ThemeConfig {
    #[serde(default = "ThemeConfig::default_name")]
    pub name: String,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: Self::default_name(),
        }
    }
}

impl ThemeConfig {
    fn default_name() -> String {
        "dark".to_string()
    }
}

impl CliConfig {
    pub fn load(path: &str) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {}", path))?;
        let config: CliConfig =
            toml::from_str(&content).context("Failed to parse TOML config")?;
        Ok(config)
    }
}
