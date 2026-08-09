use crate::config::ThemeConfig;
use anyhow::{Context, Result, bail};
use crossterm::style::Color;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub user: Color,
    pub assistant: Color,
    pub reasoning: Color,
    pub tool_call: Color,
    pub tool_result: Color,
    pub error: Color,
    pub status: Color,
    /// Dimmed secondary text: tool output bodies, separators.
    pub muted: Color,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedTheme {
    pub name: String,
    pub theme: Theme,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeSelection {
    Bundled(String),
    File(PathBuf),
}

#[derive(Debug, Clone)]
pub struct ThemeCatalog {
    themes: BTreeMap<String, LoadedTheme>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    version: u32,
    name: String,
    colors: ThemeFileColors,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFileColors {
    user: String,
    assistant: String,
    reasoning: String,
    tool_call: String,
    tool_result: String,
    error: String,
    status: String,
    muted: String,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

impl Theme {
    /// Resolve a theme by name. `by_name` is the only place that parses theme
    /// names; unknown names fall back to dark and the fallback is logged, not
    /// silent.
    pub fn by_name(name: &str) -> Theme {
        match name {
            "dark" | "kanagawa-wave" => Theme::dark(),
            "light" | "kanagawa-lotus" => Theme::light(),
            other => {
                tracing::warn!(name = other, "unknown theme name, falling back to dark");
                Theme::dark()
            }
        }
    }

    /// Kanagawa wave (default dark theme).
    pub fn dark() -> Self {
        Self {
            // The person's own words read as ordinary text, in the same ink as
            // the reply: the `›` marker already says who is speaking, and a
            // second color spent on that is a color not available for meaning.
            user: rgb(0xDCD7BA),        // fuji white
            assistant: rgb(0xDCD7BA),   // fuji white
            reasoning: rgb(0x957FB8),   // spring violet
            tool_call: rgb(0xE6C384),   // ronin yellow
            tool_result: rgb(0x98BB6C), // spring green
            error: rgb(0xE82424),       // samurai red
            status: rgb(0x727169),      // fuji gray
            muted: rgb(0x727169),
        }
    }

    /// Kanagawa lotus (light theme).
    pub fn light() -> Self {
        Self {
            user: rgb(0x545464),        // lotus ink
            assistant: rgb(0x545464),   // lotus ink
            reasoning: rgb(0x624C83),   // lotus violet
            tool_call: rgb(0xCC6D00),   // lotus orange
            tool_result: rgb(0x6F894E), // lotus green
            error: rgb(0xC84053),       // lotus red
            status: rgb(0x8A8980),      // lotus gray
            muted: rgb(0x8A8980),
        }
    }

    /// Load the stable Theme Studio interchange format. Preview-only colors and
    /// text styles intentionally do not cross this boundary.
    pub fn load_file(path: impl AsRef<Path>) -> Result<LoadedTheme> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read theme file {}", path.display()))?;
        let file: ThemeFile = serde_json::from_str(&content)
            .with_context(|| format!("failed to parse theme file {}", path.display()))?;
        if file.version != 1 {
            bail!(
                "unsupported theme file version {} in {}; expected 1",
                file.version,
                path.display()
            );
        }
        let name = file.name.trim();
        if name.is_empty() {
            bail!("theme name in {} must not be empty", path.display());
        }
        let colors = file.colors;
        Ok(LoadedTheme {
            name: name.to_string(),
            theme: Theme {
                user: parse_hex("user", &colors.user)?,
                assistant: parse_hex("assistant", &colors.assistant)?,
                reasoning: parse_hex("reasoning", &colors.reasoning)?,
                tool_call: parse_hex("tool_call", &colors.tool_call)?,
                tool_result: parse_hex("tool_result", &colors.tool_result)?,
                error: parse_hex("error", &colors.error)?,
                status: parse_hex("status", &colors.status)?,
                muted: parse_hex("muted", &colors.muted)?,
            },
        })
    }
}

impl ThemeCatalog {
    pub fn load(root: impl AsRef<Path>) -> Self {
        let directory = root.as_ref().join("themes");
        let mut themes = BTreeMap::new();
        for slug in BUNDLED_THEME_SLUGS {
            let path = directory.join(format!("{slug}.json"));
            match Theme::load_file(&path) {
                Ok(theme) => {
                    themes.insert((*slug).to_string(), theme);
                }
                Err(error) => {
                    tracing::warn!(theme = slug, %error, "invalid bundled theme excluded")
                }
            }
        }
        Self { themes }
    }

    pub fn resolve(&self, selection: ThemeSelection) -> Result<LoadedTheme> {
        match selection {
            ThemeSelection::File(path) => Theme::load_file(path),
            ThemeSelection::Bundled(slug) => self
                .themes
                .get(&canonical_slug(&slug))
                .cloned()
                .with_context(|| format!("unknown bundled theme {slug}")),
        }
    }

    pub fn contains(&self, slug: &str) -> bool {
        self.themes.contains_key(slug)
    }

    /// Entries in deterministic slug order. Command construction and theme
    /// rendering use this iterator so catalog-backed values cannot drift from
    /// the themes that actually loaded successfully.
    pub fn entries(&self) -> impl Iterator<Item = ThemeCatalogEntry<'_>> {
        self.themes
            .iter()
            .map(|(slug, loaded)| ThemeCatalogEntry { slug, loaded })
    }

    pub fn slugs(&self) -> impl Iterator<Item = &str> {
        self.themes.keys().map(String::as_str)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ThemeCatalogEntry<'a> {
    slug: &'a str,
    loaded: &'a LoadedTheme,
}

impl ThemeCatalogEntry<'_> {
    pub fn slug(&self) -> &str {
        self.slug
    }
    pub fn display_name(&self) -> &str {
        &self.loaded.name
    }
    pub fn theme(&self) -> &Theme {
        &self.loaded.theme
    }
}

pub const BUNDLED_THEME_SLUGS: &[&str] = &[
    "kanagawa-wave",
    "kanagawa-lotus",
    "catppuccin-mocha",
    "catppuccin-latte",
    "tokyo-night",
    "nord",
    "gruvbox-dark",
    "rose-pine",
    "solarized-dark",
    "one-dark",
    "dracula",
    "everforest",
    "ayu-mirage",
];

fn canonical_slug(slug: &str) -> String {
    match slug {
        "dark" => "kanagawa-wave".into(),
        "light" => "kanagawa-lotus".into(),
        value => value.into(),
    }
}

pub fn selection_from_config(
    config: &ThemeConfig,
    config_path: impl AsRef<Path>,
) -> ThemeSelection {
    let base = config_path
        .as_ref()
        .parent()
        .unwrap_or_else(|| Path::new("."));
    if let Some(file) = &config.file {
        if config.name.is_some() {
            tracing::warn!("[theme] contains both name and file; file wins");
        }
        return ThemeSelection::File(base.join(file));
    }
    ThemeSelection::Bundled(
        config
            .name
            .as_deref()
            .unwrap_or("kanagawa-wave")
            .to_string(),
    )
}

/// Parse `--theme-file PATH` and `--theme-file=PATH` without imposing a
/// framework on the CLI's existing argument handling.
pub fn theme_file_arg(args: &[String]) -> Result<Option<PathBuf>> {
    let mut path = None;
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        let parsed = if argument == "--theme-file" {
            index += 1;
            Some(
                args.get(index)
                    .context("--theme-file requires a JSON path")?
                    .into(),
            )
        } else {
            argument
                .strip_prefix("--theme-file=")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        if let Some(parsed) = parsed
            && path.replace(parsed).is_some()
        {
            bail!("--theme-file may only be specified once");
        }
        index += 1;
    }
    Ok(path)
}

fn parse_hex(role: &str, value: &str) -> Result<Color> {
    let digits = value
        .strip_prefix('#')
        .filter(|digits| digits.len() == 6)
        .with_context(|| format!("{role} must be a six-digit #RRGGBB color"))?;
    let value = u32::from_str_radix(digits, 16)
        .with_context(|| format!("{role} must be a six-digit #RRGGBB color"))?;
    Ok(rgb(value))
}

impl From<&ThemeConfig> for Theme {
    fn from(config: &ThemeConfig) -> Self {
        Theme::by_name(config.name.as_deref().unwrap_or("kanagawa-wave"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BUNDLED_THEME_SLUGS, Theme, ThemeCatalog, ThemeSelection, selection_from_config,
        theme_file_arg,
    };
    use crate::config::ThemeConfig;
    use crossterm::style::Color;
    use std::fs;

    fn temp_theme_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pluto-theme-{label}-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }

    #[test]
    fn loads_theme_studio_file() {
        let path = temp_theme_path("valid");
        fs::write(
            &path,
            r##"{
                "version": 1,
                "name": "Studio Theme",
                "colors": {
                    "user": "#010203",
                    "assistant": "#111213",
                    "reasoning": "#212223",
                    "tool_call": "#313233",
                    "tool_result": "#414243",
                    "error": "#515253",
                    "status": "#616263",
                    "muted": "#717273"
                }
            }"##,
        )
        .unwrap();

        let loaded = Theme::load_file(&path).unwrap();

        assert_eq!(loaded.name, "Studio Theme");
        assert_eq!(
            loaded.theme.user,
            Color::Rgb {
                r: 0x01,
                g: 0x02,
                b: 0x03
            }
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_invalid_color_without_partial_fallback() {
        let path = temp_theme_path("invalid");
        fs::write(
            &path,
            r##"{
                "version": 1,
                "name": "Broken",
                "colors": {
                    "user": "red",
                    "assistant": "#111213",
                    "reasoning": "#212223",
                    "tool_call": "#313233",
                    "tool_result": "#414243",
                    "error": "#515253",
                    "status": "#616263",
                    "muted": "#717273"
                }
            }"##,
        )
        .unwrap();

        let error = Theme::load_file(&path).unwrap_err().to_string();

        assert!(error.contains("user must be a six-digit #RRGGBB color"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn parses_theme_file_argument_forms() {
        assert_eq!(
            theme_file_arg(&["--theme-file".into(), "theme.json".into()]).unwrap(),
            Some("theme.json".into())
        );
        assert_eq!(
            theme_file_arg(&["--theme-file=other.json".into()]).unwrap(),
            Some("other.json".into())
        );
    }

    #[test]
    fn all_bundled_assets_are_valid_and_catalogued() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let catalog = ThemeCatalog::load(root);
        assert_eq!(catalog.slugs().count(), BUNDLED_THEME_SLUGS.len());
        for slug in BUNDLED_THEME_SLUGS {
            let value: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(root.join("themes").join(format!("{slug}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(value["version"], 1);
            assert_eq!(value["colors"].as_object().unwrap().len(), 8);
            assert!(catalog.contains(slug));
        }
    }

    #[test]
    fn studio_embedded_palettes_match_shipped_assets() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let studio = fs::read_to_string(root.join("docs").join("pluto-theme-studio.html")).unwrap();
        let start = studio.find("const PALETTE_JSON = String.raw`").unwrap()
            + "const PALETTE_JSON = String.raw`".len();
        let json = &studio[start..start + studio[start..].find('`').unwrap()];
        let embedded: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
        assert_eq!(embedded.len(), BUNDLED_THEME_SLUGS.len());
        for palette in embedded {
            let name = palette["name"].as_str().unwrap();
            let slug = BUNDLED_THEME_SLUGS
                .iter()
                .find(|slug| {
                    let asset: serde_json::Value = serde_json::from_str(
                        &fs::read_to_string(root.join("themes").join(format!("{slug}.json")))
                            .unwrap(),
                    )
                    .unwrap();
                    asset["name"] == name
                })
                .unwrap();
            let asset: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(root.join("themes").join(format!("{slug}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(palette, asset);
        }
    }

    #[test]
    fn config_file_selection_is_relative_and_wins_over_name() {
        let config = ThemeConfig {
            name: Some("nord".into()),
            file: Some("themes/custom.json".into()),
        };
        assert_eq!(
            selection_from_config(&config, "/tmp/project/pluto.toml"),
            ThemeSelection::File("/tmp/project/themes/custom.json".into())
        );
    }
}
