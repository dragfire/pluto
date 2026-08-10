use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Deserialize, Default)]
pub struct CliConfig {
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default)]
    pub ui: UiConfig,
}

#[derive(Debug)]
pub struct StatusLinePreferences<'a> {
    pub visible: &'a [&'a str],
    pub order: &'a [&'a str],
}

/// Non-theme UI preferences (agent mode and layout grammar), persisted to
/// the global config so they survive restarts.
#[derive(Debug, Deserialize, Serialize)]
pub struct UiConfig {
    #[serde(default = "UiConfig::default_mode")]
    pub mode: String,
    #[serde(default = "UiConfig::default_layout")]
    pub layout: String,
    /// Maximum number of reflowed transcript rows replayed into native
    /// scrollback after a resize. Zero means unlimited replay.
    #[serde(default = "UiConfig::default_resize_reflow_max_rows")]
    pub resize_reflow_max_rows: usize,
    /// Denominator of the context meter, in tokens. Set this only for providers
    /// that will not report their own limit: when present it wins, because a
    /// person who wrote a number down means it.
    #[serde(default)]
    pub context_limit: Option<u32>,
    #[serde(default)]
    pub statusline: Option<Vec<String>>,
    #[serde(default)]
    pub statusline_order: Option<Vec<String>>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mode: Self::default_mode(),
            layout: Self::default_layout(),
            resize_reflow_max_rows: Self::default_resize_reflow_max_rows(),
            context_limit: None,
            statusline: None,
            statusline_order: None,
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

    fn default_resize_reflow_max_rows() -> usize {
        10_000
    }

    pub(crate) fn resize_reflow_row_limit(&self) -> Option<usize> {
        (self.resize_reflow_max_rows != 0).then_some(self.resize_reflow_max_rows)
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

    /// Persist the `[ui]` mode/layout, the `[theme]` name, and the active model
    /// (`default_model`) back to `path`, preserving every other key in the file
    /// (the same config.toml is shared with engine config). Missing sections are
    /// created; a missing file fails. `default_model` is optional: `None` leaves
    /// the existing value untouched rather than clearing it.
    pub fn persist_ui(
        path: &str,
        mode: &str,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
    ) -> Result<()> {
        Self::persist_ui_with_effort(path, mode, layout, theme, default_model, None)
    }

    pub fn persist_ui_with_effort(
        path: &str,
        mode: &str,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
    ) -> Result<()> {
        Self::persist_ui_with_statusline(
            path,
            mode,
            layout,
            theme,
            default_model,
            reasoning_effort,
            None,
        )
    }

    pub fn persist_ui_with_statusline(
        path: &str,
        mode: &str,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        statusline: Option<&[&str]>,
    ) -> Result<()> {
        Self::persist_ui_with_statusline_ordered(
            path,
            mode,
            layout,
            theme,
            default_model,
            reasoning_effort,
            statusline.map(|visible| StatusLinePreferences {
                visible,
                order: visible,
            }),
        )
    }

    pub fn persist_ui_with_statusline_ordered(
        path: &str,
        mode: &str,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        statusline: Option<StatusLinePreferences<'_>>,
    ) -> Result<()> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {path}"))?;
        let mut doc: toml::Value = toml::from_str(&content)
            .with_context(|| format!("Failed to parse config file at {path}"))?;

        let table = doc.as_table_mut().context("config root must be a table")?;

        if let Some(model) = default_model {
            table.insert(
                "default_model".to_string(),
                toml::Value::String(model.to_string()),
            );
        }
        match reasoning_effort {
            Some(effort) => {
                table.insert(
                    "default_reasoning_effort".to_string(),
                    toml::Value::String(effort.as_str().to_string()),
                );
            }
            None => {
                table.remove("default_reasoning_effort");
            }
        }

        let ui = table
            .entry("ui")
            .or_insert_with(|| toml::Value::Table(Default::default()));
        let ui_table = ui.as_table_mut().context("[ui] must be a table")?;
        ui_table.insert("mode".to_string(), toml::Value::String(mode.to_string()));
        ui_table.insert(
            "layout".to_string(),
            toml::Value::String(layout.to_string()),
        );
        if let Some(statusline) = &statusline {
            ui_table.insert(
                "statusline".to_string(),
                toml::Value::Array(
                    statusline
                        .visible
                        .iter()
                        .map(|name| toml::Value::String((*name).to_string()))
                        .collect(),
                ),
            );
        }
        if let Some(statusline_order) = &statusline {
            ui_table.insert(
                "statusline_order".to_string(),
                toml::Value::Array(
                    statusline_order
                        .order
                        .iter()
                        .map(|name| toml::Value::String((*name).to_string()))
                        .collect(),
                ),
            );
        }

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
    use super::{CliConfig, StatusLinePreferences};
    use std::fs;

    #[test]
    fn persist_ui_preserves_unrelated_keys() {
        let dir = std::env::temp_dir().join(format!("pluto-config-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(
            &path,
            "[theme]\nname = \"dark\"\n\n[ui]\nresize_reflow_max_rows = 321\n\n[engine]\nmax_turns = 80\n",
        )
        .unwrap();

        CliConfig::persist_ui(path.to_str().unwrap(), "plan", "zen", "light", None).unwrap();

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
            content.contains("resize_reflow_max_rows = 321"),
            "resize replay cap was not preserved:\n{content}"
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
        assert_eq!(parsed.ui.resize_reflow_max_rows, 321);
        assert_eq!(parsed.theme.name.as_deref(), Some("light"));

        fs::remove_dir_all(&dir).ok();
    }

    /// `config.toml` is rewritten on every layout/mode toggle, and the model
    /// catalog lives in the same file. A round-trip that dropped `[models]` or
    /// `default_model` would silently move the session back to whichever
    /// provider `active_provider` names — after a keystroke, not a config edit.
    #[test]
    fn persist_ui_preserves_the_model_catalog() {
        let dir = std::env::temp_dir().join(format!("pluto-config-models-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(
            &path,
            r#"default_model = "opencode/deepseek-v4-flash-free"

[agent]
active_provider = "opencode"

[providers.opencode]
base_url = "https://opencode.ai/zen/v1"
model = "deepseek-v4-flash-free"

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

        CliConfig::persist_ui(path.to_str().unwrap(), "build", "zen", "dark", None).unwrap();

        let engine = pluto_engine::config::EngineConfig::load(path.to_str().unwrap()).unwrap();
        assert_eq!(engine.active_model(), "opencode/deepseek-v4-flash-free");
        assert_eq!(engine.models.len(), 2);
        assert_eq!(
            engine.models["openrouter/ling-tiny-free"].model,
            "inclusionai/ling-3.0-tiny:free"
        );
        assert_eq!(
            engine.models["opencode/deepseek-v4-flash-free"].max_context_size,
            Some(200_000)
        );
        // The toggle still landed.
        let parsed: CliConfig = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.ui.layout, "zen");

        fs::remove_dir_all(&dir).ok();
    }

    /// `default_model` is written at the top level and survives the round-trip
    /// through `EngineConfig::load`, alongside the untouched `[models]` catalog.
    #[test]
    fn persist_ui_writes_default_model_and_preserves_catalog() {
        let dir =
            std::env::temp_dir().join(format!("pluto-config-defaultmodel-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(
            &path,
            r#"default_model = "opencode/deepseek-v4-flash-free"

[agent]
active = "build"
active_provider = "opencode"

[providers]

[models."opencode/deepseek-v4-flash-free"]
provider = "opencode"
model = "deepseek-v4-flash-free"
max_context_size = 200000
"#,
        )
        .unwrap();

        // Switch to a different model; the catalog must be preserved.
        CliConfig::persist_ui(
            path.to_str().unwrap(),
            "build",
            "zen",
            "dark",
            Some("openrouter/ling-tiny-free"),
        )
        .unwrap();

        let engine = pluto_engine::config::EngineConfig::load(path.to_str().unwrap()).unwrap();
        assert_eq!(engine.active_model(), "openrouter/ling-tiny-free");
        assert_eq!(engine.models.len(), 1);
        assert!(
            engine
                .models
                .contains_key("opencode/deepseek-v4-flash-free")
        );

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
        assert_eq!(parsed.ui.resize_reflow_max_rows, 10_000);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn persist_ui_round_trips_statusline_visibility_and_order() {
        let dir =
            std::env::temp_dir().join(format!("pluto-config-statusline-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(&path, "[ui]\n").unwrap();
        let visible = ["layout", "mode"];
        let order = ["context", "layout", "mode", "input", "output", "model"];

        CliConfig::persist_ui_with_statusline_ordered(
            path.to_str().unwrap(),
            "build",
            "transcript",
            "dark",
            None,
            None,
            Some(StatusLinePreferences {
                visible: &visible,
                order: &order,
            }),
        )
        .unwrap();

        let parsed = CliConfig::load(path.to_str().unwrap()).unwrap();
        assert_eq!(
            parsed.ui.statusline.as_deref(),
            Some(&visible.map(str::to_string)[..])
        );
        assert_eq!(
            parsed.ui.statusline_order.as_deref(),
            Some(&order.map(str::to_string)[..])
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn zero_resize_reflow_cap_resolves_to_unlimited() {
        let parsed: CliConfig = toml::from_str("[ui]\nresize_reflow_max_rows = 0\n").unwrap();
        assert_eq!(parsed.ui.resize_reflow_row_limit(), None);
    }

    #[test]
    fn persist_ui_writes_and_clears_reasoning_effort() {
        let dir = std::env::temp_dir().join(format!("pluto-config-effort-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(&path, "default_reasoning_effort = \"low\"\n").unwrap();

        CliConfig::persist_ui_with_effort(
            path.to_str().unwrap(),
            "build",
            "transcript",
            "dark",
            None,
            Some(pluto_engine::config::ReasoningEffort::Xhigh),
        )
        .unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("default_reasoning_effort = \"xhigh\""));

        CliConfig::persist_ui_with_effort(
            path.to_str().unwrap(),
            "build",
            "transcript",
            "dark",
            None,
            None,
        )
        .unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(!content.contains("default_reasoning_effort"));
        fs::remove_dir_all(&dir).ok();
    }
}

/// Which session the launch should attach to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    /// The most recently active session in this workspace.
    Latest,
    /// A session named explicitly, as printed by `--sessions`.
    Id(String),
}

/// Parse `--resume`, `--resume <id>`, `--resume=<id>`, and `--sessions`.
///
/// Follows the existing ad-hoc argument handling rather than introducing a
/// parser framework, matching `theme_file_arg` and `mock::parse_mode`.
pub fn resume_arg(args: &[String]) -> Result<Option<ResumeTarget>> {
    let mut target = None;
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let parsed = if argument == "--resume" {
            // A following value is an id, unless it is the next flag.
            match args.get(index + 1) {
                Some(value) if !value.starts_with("--") => {
                    index += 1;
                    Some(ResumeTarget::Id(value.clone()))
                }
                _ => Some(ResumeTarget::Latest),
            }
        } else {
            argument
                .strip_prefix("--resume=")
                .filter(|value| !value.is_empty())
                .map(|value| ResumeTarget::Id(value.to_string()))
        };
        if let Some(parsed) = parsed
            && target.replace(parsed).is_some()
        {
            bail!("--resume may only be specified once");
        }
        index += 1;
    }
    Ok(target)
}

/// Whether `--sessions` was passed, which lists sessions and exits.
pub fn sessions_arg(args: &[String]) -> bool {
    args.iter().any(|argument| argument == "--sessions")
}
