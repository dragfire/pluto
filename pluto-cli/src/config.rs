use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Deserialize, Default)]
pub struct CliConfig {
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default)]
    pub ui: UiConfig,
}

/// Non-theme UI preferences (agent mode and layout grammar), persisted to
/// pluto.toml so they survive restarts.
#[derive(Debug, Deserialize, Serialize)]
pub struct UiConfig {
    #[serde(default = "UiConfig::default_mode")]
    pub mode: String,
    #[serde(default = "UiConfig::default_layout")]
    pub layout: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mode: Self::default_mode(),
            layout: Self::default_layout(),
        }
    }
}

impl UiConfig {
    fn default_mode() -> String {
        "build".to_string()
    }

    fn default_layout() -> String {
        "transcript".to_string()
    }
}

#[derive(Debug, Deserialize)]
pub struct ThemeConfig {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: Some(Self::default_name()),
            file: None,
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
        let config: CliConfig = toml::from_str(&content).context("Failed to parse TOML config")?;
        Ok(config)
    }

    /// Persist the `[ui]` mode/layout and the `[theme]` name back to `path`,
    /// preserving every other key in the file (the same pluto.toml is shared
    /// with engine config). Missing sections are created; a missing file fails.
    pub fn persist_ui(path: &str, mode: &str, layout: &str, theme: &str) -> Result<()> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {path}"))?;
        let mut doc: toml::Value = toml::from_str(&content)
            .with_context(|| format!("Failed to parse config file at {path}"))?;

        let table = doc.as_table_mut().context("config root must be a table")?;

        let ui = table
            .entry("ui")
            .or_insert_with(|| toml::Value::Table(Default::default()));
        let ui_table = ui.as_table_mut().context("[ui] must be a table")?;
        ui_table.insert("mode".to_string(), toml::Value::String(mode.to_string()));
        ui_table.insert(
            "layout".to_string(),
            toml::Value::String(layout.to_string()),
        );

        // Reuse the existing `[theme]` table (also how `ThemeConfig` reads it)
        // rather than inventing a parallel key.
        let theme_entry = table
            .entry("theme")
            .or_insert_with(|| toml::Value::Table(Default::default()));
        let theme_table = theme_entry
            .as_table_mut()
            .context("[theme] must be a table")?;
        theme_table.insert("name".to_string(), toml::Value::String(theme.to_string()));
        theme_table.remove("file");

        let out = toml::to_string(&doc).context("Failed to serialize config")?;
        fs::write(path, out).with_context(|| format!("Failed to write config file at {path}"))
    }
}

#[cfg(test)]
mod tests {
    use super::CliConfig;
    use std::fs;

    #[test]
    fn persist_ui_preserves_unrelated_keys() {
        let dir = std::env::temp_dir().join(format!("pluto-config-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(
            &path,
            "[theme]\nname = \"dark\"\n\n[engine]\nmax_turns = 80\n",
        )
        .unwrap();

        CliConfig::persist_ui(path.to_str().unwrap(), "plan", "zen", "light").unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("max_turns = 80"),
            "engine key lost:\n{content}"
        );
        assert!(
            content.contains("mode = \"plan\""),
            "mode missing:\n{content}"
        );
        assert!(
            content.contains("layout = \"zen\""),
            "layout missing:\n{content}"
        );
        assert!(
            content.contains("name = \"light\""),
            "theme name missing:\n{content}"
        );
        assert!(
            !content.contains("file ="),
            "theme.file was not removed:\n{content}"
        );

        let parsed: CliConfig = toml::from_str(&content).unwrap();
        assert_eq!(parsed.ui.mode, "plan");
        assert_eq!(parsed.ui.layout, "zen");
        assert_eq!(parsed.theme.name.as_deref(), Some("light"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ui_config_defaults_to_build_classic() {
        let dir = std::env::temp_dir().join(format!("pluto-config-default-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(&path, "").unwrap();

        let parsed: CliConfig = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ui.mode, "build");
        assert_eq!(parsed.ui.layout, "transcript");

        fs::remove_dir_all(&dir).ok();
    }
}
