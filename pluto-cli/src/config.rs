pub mod provider_section;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use pluto_engine::toml_diagnostic::{RedactedTomlError, TomlErrorKind};

use crate::ui::screen::ActivityDetail;

/// A config parse failure with the file's own text left out of it.
///
/// This crate is on a different `toml` major version from the engine, so the
/// span is passed rather than the error; the redaction contract is the
/// engine's (`toml_diagnostic`), and it is the same file being decoded.
fn redacted_parse_error(
    kind: TomlErrorKind,
    content: &str,
    span: Option<std::ops::Range<usize>>,
) -> anyhow::Error {
    anyhow::Error::new(RedactedTomlError::new(kind, content, span))
        .context("Failed to parse TOML config")
}

/// The smallest useful configuration, annotated for a first-time reader.
///
/// Commented-out keys carry the code's default value unless labelled
/// "example", so uncommenting an unlabelled key is never a behavior change.
/// The exception is `[tools.web_search] enabled = true`, which stays live: a
/// hand-written `[tools.web_search]` table serde-defaults `enabled` to false,
/// so the default file must say it explicitly.
///
/// `active_provider` is empty rather than a plausible-looking `"openrouter"`.
/// The name of a provider that has no `[providers.*]` section is not a
/// default, it is a dangling reference: it reached the provider registry as a
/// real lookup and every first run opened with
/// `invalid agent configuration: unknown provider: openrouter`. Empty is the
/// honest encoding of "nothing chosen yet", which the onboarding path in
/// `runtime::onboarding` detects and answers with the provider-add flow.
///
/// Keep comments intact when editing: this text is what
/// `pluto config default` prints, and the persist writers below are
/// format-preserving (`toml_edit`) precisely so these comments survive every
/// model/theme/layout toggle.
pub const DEFAULT_CONFIG: &str = r#"# Pluto configuration.
#
# Everything here is optional — an empty file starts Pluto with the same
# defaults. Commented-out keys carry the code's default value unless labelled
# "example", so uncommenting an unlabelled key is never a behavior change.
# Credentials never live in this file: API keys go in
# ~/.pluto/credentials.toml (written by `pluto providers add` / `/provider add`)
# or in environment variables.
#
# Full reference: docs/CONFIGURATION.md. Print a fresh copy of this template
# with `pluto config default`.

# Model to start on, as "<provider>/<model>" from the discovered catalog in
# ~/.pluto/models.toml or a hand-written [models] override below.
# Pick one in the TUI with /model (Enter persists here, Alt+S is session-only).
# Unset: the picker opens until a model is chosen.
# default_model = "openrouter/ling-tiny-free"  # example

# Default reasoning effort for models that support it.
# One of: "minimal", "low", "medium", "high", "xhigh", "max".
# Unset: the model/provider default applies.
# default_reasoning_effort = "medium"          # example

# Log verbosity for the log file, e.g. "info", "debug", "trace".
# Unset: "pluto=info", which records lifecycle metadata and no conversation
# content. Logs rotate daily and the last seven days are kept.
# Set PLUTO_LOG_PAYLOADS to also log tool arguments, reasoning and responses.
# log_level = "debug"                          # example

[agent]
# Which agent to start on. "build" is the built-in general agent; add your own
# with [[agents]] (see docs/CONFIGURATION.md) or ~/.pluto/agents/.
active = "build"
# Provider used when no model has been chosen yet. Empty means "nothing chosen
# yet" and opens the first-run provider setup; /provider add fills this in.
active_provider = ""

# Model endpoints. Prefer `/provider add` (or `pluto providers add`) over
# hand-editing — it validates the credential and writes this section for you.
# Built-in provider names: "openrouter", "opencode", "lmstudio".
# Any other name is a custom OpenAI-compatible endpoint and needs base_url.
#
# [providers.openrouter]               # example
# type = "openai"                      # only "openai" is implemented today
# base_url = "https://openrouter.ai/api/v1"
# api_key_env = "OPENROUTER_API_KEY"   # read the key from this env var
# model = ""                           # optional fallback model id
[providers]

# Hand-written model overrides. Discovery writes the machine-owned catalog at
# ~/.pluto/models.toml; `pluto models sync` never rewrites this section.
# These entries win field by field over discovered facts, so use them for
# deliberate corrections or an explicit capability override.
#
# [models."openrouter/ling-tiny-free"]  # example entry
# provider = "openrouter"
# model = "inclusionai/ling-3.0-tiny:free"
# max_context_size = 262144            # tokens; used for the context meter
# capabilities = ["tool_use"]          # example; default is none declared.
#                                      # Any of: image_in, video_in, audio_in,
#                                      # thinking, always_thinking, tool_use
# support_efforts = ["low", "high"]    # example; default is none declared
# supports_tools = true                 # explicit override; absent = unknown

[model_catalog]
# Check stale providers at startup and when /model opens. Explicit refreshes
# still work when automatic refresh is disabled.
# auto_refresh = true
# Fill missing facts from exact provider/model matches in models.dev.
# metadata_enrichment = true

[tools]
# Limits for tool calls made by the agent. Values shown are the defaults.
# max_output_bytes = 65536       # captured output per tool call (64 KiB)
# max_file_bytes = 16777216      # largest file a tool will read (16 MiB)
# command_timeout_secs = 120
# sandbox = "auto"               # "auto" (sandbox when available) or "off"
# approval = "ask"               # "ask" or "auto_approve" (a.k.a. yolo)

[tools.web_search]
enabled = true
# provider = "metasearch"        # built-in; "tavily"/"brave" as fallbacks
# timeout_secs = 30
# default_max_results = 5

# [context]
# compaction = "auto"            # "auto" compacts history near the context
#                                # limit; "off" disables. Toggle with /compact.

# [theme]
# name = "dark"                  # built-in theme name
# file = "~/.pluto/my-theme.json"  # example: custom theme file; wins over
#                                  # `name`. Unset by default.

# [ui]
# layout = "transcript"          # "transcript" or "zen"
# activity_detail = "compact"    # "compact" or "verbose"
# statusline = ["agent", "layout", "context", "input", "output", "model",
#               "approval"]      # the default: all indicators. List fewer to
#                                # hide the rest.
# resize_reflow_max_rows = 10000 # transcript rows replayed after a resize;
#                                # 0 = unlimited
# context_limit = 200000         # example; unset = the model's catalog window.
#                                # Set only for providers that don't report one.
# experiments = []               # opt-in UI experiments, by label

# Advanced sections, documented in docs/CONFIGURATION.md:
#   [runtime]   — per-turn budgets (max_model_requests, timeouts, token caps)
#   [[agents]]  — define additional agents in TOML (prompt, tools, budget)
"#;

/// Ensure the shared engine/CLI configuration exists.
///
/// A missing file is the first-run state, not a parse error. Creation uses
/// create_new so a concurrent Pluto cannot overwrite a config another
/// process just created; all existing files, including a user's empty file,
/// remain untouched.
pub fn ensure_config_file(path: impl AsRef<Path>) -> Result<bool> {
    let path = path.as_ref();
    // Not `create_private_dir`: this takes a caller-chosen path, and creating
    // a config file is not authority to narrow a directory that was already
    // there. `~/.pluto` is narrowed explicitly where it is provisioned. The
    // helper also carries the empty-parent normalization a bare relative
    // filename needs — `Path::new("config.toml").parent()` is `Some("")`.
    let parent = pluto_engine::persist::parent_directory(path);
    pluto_engine::persist::ensure_directory(parent)
        .with_context(|| format!("creating config directory {}", parent.display()))?;

    // Owner-only from the start: an inline `api_key` is still supported here,
    // and the mode is set at creation because widening later is easy and
    // narrowing an already-live file leaves a readable window.
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(pluto_engine::persist::OWNER_ONLY);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("creating default config {}", path.display()));
        }
    };

    if let Err(error) = file
        .write_all(DEFAULT_CONFIG.as_bytes())
        .and_then(|_| file.sync_all())
    {
        if let Err(cleanup_error) = fs::remove_file(path) {
            tracing::warn!(
                path = %path.display(),
                %cleanup_error,
                "could not remove an incomplete default config"
            );
        }
        return Err(error).with_context(|| format!("writing default config {}", path.display()));
    }
    Ok(true)
}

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
    /// Deprecated: the old cosmetic `plan`/`build` mode toggle. Read-only, and
    /// only so an existing install that sat on `plan` starts there once; the
    /// active agent now lives in `[agent] active`, the key the engine already
    /// reads. Never written back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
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
    #[serde(default = "UiConfig::default_activity_detail")]
    pub activity_detail: String,
    /// Opt-in UI experiments, by label. Unknown names are reported at startup
    /// and ignored; recognized names beside them still apply. This is not
    /// written by preference persistence so experiments remain an explicit
    /// hand-edited/runtime surface rather than a hidden picker setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiments: Option<Vec<String>>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mode: None,
            layout: Self::default_layout(),
            resize_reflow_max_rows: Self::default_resize_reflow_max_rows(),
            context_limit: None,
            statusline: None,
            statusline_order: None,
            activity_detail: ActivityDetail::default().label().to_string(),
            experiments: None,
        }
    }
}

impl UiConfig {
    fn default_layout() -> String {
        "transcript".to_string()
    }

    fn default_resize_reflow_max_rows() -> usize {
        10_000
    }

    fn default_activity_detail() -> String {
        ActivityDetail::default().label().to_string()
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

/// Parse `config.toml` for editing. Goes through `toml_edit::DocumentMut`, not
/// `toml::Value`: the value round-trip drops every comment and reorders keys,
/// and this file is user-facing documentation as much as it is configuration
/// (see `DEFAULT_CONFIG`).
///
/// The parse error is replaced by a redacted one before it reaches the error
/// chain: `config.toml` may hold an inline `api_key`, and `toml_edit`'s
/// `Display` quotes the line it stopped on.
fn parse_config_doc(content: &str, path: &Path) -> Result<toml_edit::DocumentMut> {
    content.parse::<toml_edit::DocumentMut>().map_err(|error| {
        anyhow::Error::new(RedactedTomlError::new(
            TomlErrorKind::Syntax,
            content,
            error.span(),
        ))
        .context(format!("Failed to parse config file at {}", path.display()))
    })
}

/// The `section.key` assignment shared by the persist writers: create missing
/// sections as regular tables and keep whatever decor the user wrote. A
/// section that exists but is not a table is a config error, same as the old
/// `toml::Value` writers reported.
fn set_config_value(
    doc: &mut toml_edit::DocumentMut,
    section: &str,
    key: &str,
    value: impl Into<toml_edit::Value>,
) -> Result<()> {
    let item = &mut doc[section];
    if item.is_none() {
        *item = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let table = item
        .as_table_mut()
        .with_context(|| format!("[{section}] must be a table"))?;
    replace_value_preserving_decor(&mut table[key], value);
    Ok(())
}

/// Read, edit and replace `config.toml` under the shared lock.
///
/// The read has to happen inside the lock: every caller here is a
/// read-modify-write over a file two Pluto processes can hold at once, and one
/// that read first would merge its change into a stale copy and write back
/// over the other's. `persist::update` also replaces by rename, so a crash
/// cannot leave behind the truncated file Pluto needs to start.
fn edit_config_doc(
    path: &Path,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    // A missing config is still an error rather than a file to create: these
    // are preference writes, and `ensure_config_file` owns creation.
    if !path.exists() {
        bail!("Failed to read config file at {}", path.display());
    }
    pluto_engine::persist::update::<anyhow::Error>(path, |current| {
        let mut doc = parse_config_doc(current, path)?;
        edit(&mut doc)?;
        Ok(doc.to_string())
    })
    .with_context(|| format!("Failed to write config file at {}", path.display()))
}

fn string_array(items: &[&str]) -> toml_edit::Array {
    items.iter().copied().collect()
}

/// Assign a value to an existing item without losing the comments attached to
/// it — `item = value(..)` replaces the decor along with the value, so a
/// model switch would silently delete `default_model = "…"  # my notes`.
fn replace_value_preserving_decor(item: &mut toml_edit::Item, value: impl Into<toml_edit::Value>) {
    let mut value = value.into();
    if let Some(old) = item.as_value() {
        *value.decor_mut() = old.decor().clone();
    }
    *item = toml_edit::Item::Value(value);
}

impl CliConfig {
    pub fn persist_compaction(
        path: &Path,
        mode: pluto_engine::config::CompactionMode,
    ) -> Result<()> {
        let value = match mode {
            pluto_engine::config::CompactionMode::Auto => "auto",
            pluto_engine::config::CompactionMode::Off => "off",
        };
        edit_config_doc(path, |doc| {
            set_config_value(doc, "context", "compaction", value)
        })
    }

    pub fn load(path: &str) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {}", path))?;
        // Decoded in two steps so the failure can be categorized without
        // rendering the parser's message, which quotes the file.
        let document: toml::Table = toml::from_str(&content)
            .map_err(|error| redacted_parse_error(TomlErrorKind::Syntax, &content, error.span()))?;
        let config: CliConfig = document
            .try_into()
            .map_err(|error| redacted_parse_error(TomlErrorKind::Shape, &content, error.span()))?;
        Ok(config)
    }

    /// Persist the `[ui]` mode/layout, the `[theme]` name, and the active model
    /// (`default_model`) back to `path`, preserving every other key in the file
    /// (the same config.toml is shared with engine config). Missing sections are
    /// created; a missing file fails. `default_model` is optional: `None` leaves
    /// the existing value untouched rather than clearing it.
    pub fn persist_ui(
        path: &str,
        agent: Option<&str>,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
    ) -> Result<()> {
        Self::persist_ui_with_effort(path, agent, layout, theme, default_model, None)
    }

    pub fn persist_ui_with_effort(
        path: &str,
        agent: Option<&str>,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
    ) -> Result<()> {
        Self::persist_ui_with_statusline(
            path,
            agent,
            layout,
            theme,
            default_model,
            reasoning_effort,
            None,
        )
    }

    pub fn persist_ui_with_statusline(
        path: &str,
        agent: Option<&str>,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        statusline: Option<&[&str]>,
    ) -> Result<()> {
        Self::persist_ui_with_statusline_ordered(
            path,
            agent,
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
        agent: Option<&str>,
        layout: &str,
        theme: &str,
        default_model: Option<&str>,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        statusline: Option<StatusLinePreferences<'_>>,
    ) -> Result<()> {
        edit_config_doc(Path::new(path), |doc| {
            if let Some(model) = default_model {
                replace_value_preserving_decor(&mut doc["default_model"], model);
            }
            match reasoning_effort {
                Some(effort) => {
                    replace_value_preserving_decor(
                        &mut doc["default_reasoning_effort"],
                        effort.as_str(),
                    );
                }
                None => {
                    doc.as_table_mut().remove("default_reasoning_effort");
                }
            }

            // The active agent belongs in `[agent] active` — the key the
            // engine reads at bootstrap — so there is exactly one on-disk home
            // for it. The legacy `[ui] mode` is dropped on the way past, which
            // is what retires it for an existing install.
            if let Some(agent) = agent {
                set_config_value(doc, "agent", "active", agent)?;
            }

            set_config_value(doc, "ui", "layout", layout)?;
            let ui_table = doc["ui"].as_table_mut().context("[ui] must be a table")?;
            ui_table.remove("mode");
            if let Some(statusline) = &statusline {
                replace_value_preserving_decor(
                    &mut ui_table["statusline"],
                    string_array(statusline.visible),
                );
                replace_value_preserving_decor(
                    &mut ui_table["statusline_order"],
                    string_array(statusline.order),
                );
            }

            // Reuse the existing `[theme]` table (also how `ThemeConfig` reads
            // it) rather than inventing a parallel key.
            set_config_value(doc, "theme", "name", theme)?;
            let theme_table = doc["theme"]
                .as_table_mut()
                .context("[theme] must be a table")?;
            theme_table.remove("file");
            Ok(())
        })
    }

    /// Update only the activity presentation preference, preserving the
    /// shared engine configuration and all unrelated UI keys.
    pub fn persist_ui_activity_detail(path: &str, detail: ActivityDetail) -> Result<()> {
        edit_config_doc(Path::new(path), |doc| {
            set_config_value(doc, "ui", "activity_detail", detail.label())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CliConfig, StatusLinePreferences, ensure_config_file};
    use std::fs;

    #[test]
    fn a_missing_config_is_created_once_with_startup_defaults() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("config.toml");

        assert!(ensure_config_file(&path).expect("create defaults"));
        let content = fs::read_to_string(&path).expect("read defaults");
        let engine = pluto_engine::config::EngineConfig::load(&path).expect("valid defaults");

        // No provider is invented, so the defaults name no model and declare
        // no endpoint: the first run is onboarding, not a broken session.
        assert_eq!(engine.active_model(), "");
        assert!(engine.providers.is_empty());
        assert!(
            engine
                .tools
                .web_search
                .as_ref()
                .is_some_and(|search| search.enabled)
        );
        assert!(content.contains("active = \"build\""));
        assert!(content.contains("[providers]"));
        assert!(content.contains("[tools.web_search]\nenabled = true"));
        // The default file doubles as the reference documentation: it must
        // introduce every section a first-time user is expected to meet.
        for section in [
            "[agent]",
            "[providers]",
            "[tools]",
            "[tools.web_search]",
            "[context]",
            "[theme]",
            "[ui]",
        ] {
            assert!(
                content.contains(section),
                "default config does not mention {section}"
            );
        }
        for key in ["default_model", "default_reasoning_effort", "log_level"] {
            assert!(
                content.contains(key),
                "default config does not mention {key}"
            );
        }
        assert!(!ensure_config_file(&path).expect("existing config is accepted"));
        assert_eq!(fs::read_to_string(&path).expect("read unchanged"), content);
    }

    /// The template promises that uncommenting a key not labelled "example" is
    /// a no-op. That is a testable property, not prose: uncomment every key in
    /// `DEFAULT_CONFIG` that claims to carry the code's default and assert the
    /// resolved configuration matches the code defaults. Written against
    /// `DEFAULT_CONFIG` itself so a future edit that drifts a value from its
    /// serde default fails here, not in a user's file.
    #[test]
    fn uncommenting_non_example_keys_changes_nothing() {
        // Every commented-out line in the template whose value claims to be
        // the code default. Keys labelled "example" are deliberately absent.
        const DEFAULT_CARRYING_LINES: &[&str] = &[
            "[context]",
            "compaction",
            "[theme]",
            "name =",
            "[ui]",
            "layout",
            "activity_detail",
            "statusline",
            "\"approval\"]", // statusline continuation line
            "resize_reflow_max_rows",
            "experiments",
            "max_output_bytes",
            "max_file_bytes",
            "command_timeout_secs",
            "sandbox",
            "approval =",
            "provider =",
            "timeout_secs",
            "default_max_results",
        ];
        let mut in_example_block = false;
        let uncommented: String = super::DEFAULT_CONFIG
            .lines()
            .map(|line| {
                let Some(stripped) = line.strip_prefix("# ") else {
                    // A live line ends any commented example block above it.
                    if !line.starts_with('#') {
                        in_example_block = false;
                    }
                    return line;
                };
                if stripped.contains("example") {
                    // Header of a commented-out illustration (and the value
                    // lines themselves): stays commented.
                    in_example_block = stripped.starts_with('[');
                    return line;
                }
                if in_example_block && !stripped.trim_start().starts_with('#') {
                    return line;
                }
                let trimmed = stripped.trim_start();
                if DEFAULT_CARRYING_LINES
                    .iter()
                    .any(|key| trimmed.starts_with(key))
                {
                    stripped
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let directory = tempfile::tempdir().expect("tempdir");
        let uncommented_path = directory.path().join("uncommented.toml");
        fs::write(&uncommented_path, &uncommented).expect("write uncommented");

        let engine = pluto_engine::config::EngineConfig::load(&uncommented_path)
            .expect("template parses uncommented");
        let engine_defaults = pluto_engine::config::EngineConfig::default();
        assert_eq!(engine.active_model(), engine_defaults.active_model());
        assert_eq!(
            engine.tools.max_output_bytes,
            engine_defaults.tools.max_output_bytes
        );
        assert_eq!(
            engine.tools.max_file_bytes,
            engine_defaults.tools.max_file_bytes
        );
        assert_eq!(
            engine.tools.command_timeout_secs,
            engine_defaults.tools.command_timeout_secs
        );
        assert_eq!(engine.context, engine_defaults.context);

        let cli =
            CliConfig::load(uncommented_path.to_str().unwrap()).expect("cli uncommented parses");
        let cli_defaults = CliConfig::default();
        assert_eq!(cli.ui.layout, cli_defaults.ui.layout);
        assert_eq!(cli.ui.activity_detail, cli_defaults.ui.activity_detail);
        assert_eq!(
            cli.ui.resize_reflow_max_rows,
            cli_defaults.ui.resize_reflow_max_rows
        );
        assert_eq!(cli.theme.name, cli_defaults.theme.name);
        // The statusline line lists the default explicitly: all indicators.
        let statusline = cli
            .ui
            .statusline
            .expect("template shows the default statusline");
        let all: Vec<String> = crate::ui::screen::StatusLine::ALL
            .iter()
            .map(|status| status.label().to_string())
            .collect();
        assert_eq!(statusline, all);
    }

    /// The config file is user-facing documentation as much as configuration:
    /// a preference toggle must not strip the comments a person wrote (or the
    /// ones the default file shipped with), nor reorder their keys.
    #[test]
    fn persist_ui_preserves_comments_and_key_order() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("config.toml");
        let before = "\
# My pluto config — hands off the comments.

default_model = \"opencode/deepseek-v4-flash-free\"  # current favorite

[agent]
# active_provider stays until /provider add replaces it
active_provider = \"opencode\"

[providers.opencode]
base_url = \"https://opencode.ai/zen/v1\"

# Catalog order is mine, not the serializer's.
[models.\"opencode/deepseek-v4-flash-free\"]
provider = \"opencode\"
model = \"deepseek-v4-flash-free\"

[models.\"openrouter/ling-tiny-free\"]
provider = \"openrouter\"
model = \"inclusionai/ling-3.0-tiny:free\"
";
        fs::write(&path, before).expect("write config");

        CliConfig::persist_ui(
            path.to_str().expect("utf-8 temp path"),
            Some("build"),
            "zen",
            "light",
            Some("openrouter/ling-tiny-free"),
        )
        .expect("persist preferences");

        let after = fs::read_to_string(&path).expect("read config");
        for comment in [
            "# My pluto config — hands off the comments.",
            "# current favorite",
            "# active_provider stays until /provider add replaces it",
            "# Catalog order is mine, not the serializer's.",
        ] {
            assert!(after.contains(comment), "comment lost: {comment}\n{after}");
        }
        // Catalog order unchanged.
        let first = after.find("deepseek-v4-flash-free\"]").unwrap();
        let second = after.find("ling-tiny-free\"]").unwrap();
        assert!(first < second, "model catalog was reordered:\n{after}");
        // The toggle still landed.
        assert!(after.contains("default_model = \"openrouter/ling-tiny-free\""));
        assert!(after.contains("layout = \"zen\""));
        assert!(after.contains("name = \"light\""));
        let engine = pluto_engine::config::EngineConfig::load(&path).expect("engine load");
        assert_eq!(engine.active_model(), "openrouter/ling-tiny-free");
        assert_eq!(engine.models.len(), 2);
    }

    #[test]
    fn persist_ui_preserves_unrelated_keys() {
        let dir = std::env::temp_dir().join(format!("pluto-config-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pluto.toml");
        fs::write(
            &path,
            "[theme]\nname = \"dark\"\nfile = \"/tmp/custom-theme.json\"\n\n[ui]\nresize_reflow_max_rows = 321\n\n[engine]\nactive_provider = \"openrouter\"\n",
        )
        .unwrap();

        CliConfig::persist_ui(path.to_str().unwrap(), Some("plan"), "zen", "light", None).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("active_provider = \"openrouter\""),
            "engine key lost:\n{content}"
        );
        assert!(
            content.contains("active = \"plan\""),
            "active agent missing:\n{content}"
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

        CliConfig::persist_ui(path.to_str().unwrap(), Some("build"), "zen", "dark", None).unwrap();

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
            Some("build"),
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
        // The legacy key is dropped on write; the agent lives in `[agent]`.
        assert_eq!(parsed.ui.mode, None);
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
            Some("build"),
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
    fn experiments_survive_a_config_rewrite() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("config.toml");
        fs::write(&path, "[ui]\nexperiments = [\"state-band\"]\n").expect("write config");

        CliConfig::persist_ui_with_statusline_ordered(
            path.to_str().expect("utf-8 temp path"),
            None,
            "zen",
            "dark",
            None,
            None,
            None,
        )
        .expect("persist preferences");

        let parsed =
            CliConfig::load(path.to_str().expect("utf-8 temp path")).expect("parse config");
        assert_eq!(parsed.ui.layout, "zen");
        assert_eq!(
            parsed.ui.experiments.as_deref(),
            Some(&["state-band".to_string()][..])
        );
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
            Some("build"),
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
            Some("build"),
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

/// Parse `--agent <name>` / `--agent=<name>`: start on a named agent instead of
/// the one in `[agent] active`.
pub fn agent_arg(args: &[String]) -> Result<Option<String>> {
    valued_arg(args, "--agent").map(|value| value.map(|(value, _)| value))
}

/// Parse `--model <id>` / `--model=<id>` for frontends that share the normal
/// model-selection bootstrap without sharing a TUI parser.
pub fn model_arg(args: &[String]) -> Result<Option<String>> {
    valued_arg(args, "--model").map(|value| value.map(|(value, _)| value))
}

/// Parse `--agent-file <path>` / `--agent-file=<path>`: load one agent
/// definition and start on it. The only source allowed to shadow a built-in.
pub fn agent_file_arg(args: &[String]) -> Result<Option<PathBuf>> {
    Ok(valued_arg(args, "--agent-file")?.map(|(value, _)| PathBuf::from(value)))
}

/// Shared spelling for `--flag value` and `--flag=value`, matching the ad-hoc
/// style of `resume_arg` and `theme_file_arg` rather than pulling in a parser.
///
/// Returns the value and the index it was found at. A repeat is an error: the
/// alternative is silently honouring one of two conflicting requests.
fn valued_arg(args: &[String], flag: &str) -> Result<Option<(String, usize)>> {
    let inline = format!("{flag}=");
    let mut found: Option<(String, usize)> = None;
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let parsed = if argument == flag {
            match args.get(index + 1) {
                Some(value) if !value.starts_with("--") => {
                    index += 1;
                    Some(value.clone())
                }
                _ => bail!("{flag} requires a value"),
            }
        } else {
            argument
                .strip_prefix(&inline)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        if let Some(parsed) = parsed
            && found.replace((parsed, index)).is_some()
        {
            bail!("{flag} may only be specified once");
        }
        index += 1;
    }
    Ok(found)
}

#[cfg(test)]
mod arg_tests {
    use super::{agent_arg, agent_file_arg};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn both_spellings_of_agent_parse() {
        assert_eq!(
            agent_arg(&args(&["--agent", "reviewer"]))
                .unwrap()
                .as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            agent_arg(&args(&["--agent=reviewer"])).unwrap().as_deref(),
            Some("reviewer")
        );
        assert_eq!(agent_arg(&args(&["--verbose"])).unwrap(), None);
    }

    /// A bare `--agent` swallowing the next flag would start the wrong agent
    /// and drop the flag, which is two silent failures for one typo.
    #[test]
    fn a_valueless_agent_flag_is_an_error() {
        assert!(agent_arg(&args(&["--agent"])).is_err());
        assert!(agent_arg(&args(&["--agent", "--verbose"])).is_err());
    }

    #[test]
    fn a_repeated_agent_flag_is_an_error() {
        assert!(agent_arg(&args(&["--agent", "a", "--agent", "b"])).is_err());
    }

    #[test]
    fn agent_file_parses_a_path() {
        let parsed = agent_file_arg(&args(&["--agent-file", "./r.md"])).unwrap();
        assert_eq!(parsed.as_deref(), Some(std::path::Path::new("./r.md")));
    }
}
