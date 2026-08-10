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

/// Luminance below which a palette is treated as light — i.e. as ink meant for
/// a pale background. Kept in step with `scripts/theme_contrast.py`, which uses
/// the same rule to pick the reference background it corrects against.
const LIGHT_LUMINANCE_MAX: f64 = 0.35;

/// WCAG 2.x relative luminance.
///
/// Theme colors are always `Color::Rgb` — every constructor routes through
/// [`rgb`] or [`parse_hex`]. A terminal-palette variant carries no resolvable
/// luminance (its actual color is the emulator's business), so it reports 0.0
/// and classifies dark, which is the product default.
fn relative_luminance(color: Color) -> f64 {
    let Color::Rgb { r, g, b } = color else {
        return 0.0;
    };
    let channel = |value: u8| {
        let value = f64::from(value) / 255.0;
        if value <= 0.03928 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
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
    ///
    /// Must stay byte-equal to `themes/kanagawa-wave.json` — this is the
    /// startup fallback when the catalog cannot resolve a theme, so any drift
    /// shows a palette no `/theme` selection can reproduce.
    /// `fallbacks_match_the_bundled_kanagawa_assets` enforces it.
    pub fn dark() -> Self {
        Self {
            // The person's own words read as ordinary text, in the same ink as
            // the reply: the `›` marker already says who is speaking, and a
            // second color spent on that is a color not available for meaning.
            user: rgb(0xDCD7BA),        // fuji white
            assistant: rgb(0xDCD7BA),   // fuji white
            reasoning: rgb(0xA6936A),   // ronin yellow, dimmed
            tool_call: rgb(0x957FB8),   // spring violet
            tool_result: rgb(0x98BB6C), // spring green
            error: rgb(0xF53530),       // samurai red, lifted to AA
            status: rgb(0x7FB4CA),      // wave aqua
            muted: rgb(0x838279),       // fuji gray, lifted to AA
        }
    }

    /// Kanagawa lotus (light theme). Mirrors `themes/kanagawa-lotus.json`; see
    /// [`Theme::dark`] for why the duplication is test-enforced.
    pub fn light() -> Self {
        Self {
            user: rgb(0x545464),        // lotus ink
            assistant: rgb(0x545464),   // lotus ink
            reasoning: rgb(0x6D5E47),   // lotus brown, darkened to AA
            tool_call: rgb(0x624C83),   // lotus violet
            tool_result: rgb(0x617B40), // lotus green, darkened to AA
            error: rgb(0xC84053),       // lotus red
            status: rgb(0x486964),      // lotus teal, darkened to AA
            muted: rgb(0x78776E),       // lotus gray, darkened to AA
        }
    }

    /// Classify the palette as light or dark from the relative luminance of
    /// `user`, the body-text ink.
    ///
    /// Derived rather than declared in the JSON schema: it needs no asset
    /// change, cannot disagree with the colors it describes, and works for
    /// user-supplied `--theme-file` palettes that never see this repo. The
    /// bundled catalog separates with wide margin — the four light themes sit
    /// below 0.20 and all four dark ones above 0.67.
    pub fn is_light(&self) -> bool {
        relative_luminance(self.user) < LIGHT_LUMINANCE_MAX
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
    "gruvbox-dark",
    "gruvbox-light",
    "solarized-dark",
    "solarized-light",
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

    /// The workspace root, which is where `themes/` and `docs/` live.
    fn repo_root() -> &'static std::path::Path {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crate manifest dir always has a workspace parent")
    }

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
        let root = repo_root();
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

    /// `Theme::dark`/`light` duplicate two shipped assets so startup has a
    /// palette before any file is read. Duplication is only safe while it is
    /// enforced, so this test is what makes the hardcoding acceptable.
    #[test]
    fn fallbacks_match_the_bundled_kanagawa_assets() {
        let catalog = ThemeCatalog::load(repo_root());
        for (slug, fallback) in [
            ("kanagawa-wave", Theme::dark()),
            ("kanagawa-lotus", Theme::light()),
        ] {
            let loaded = catalog
                .resolve(ThemeSelection::Bundled(slug.into()))
                .unwrap();
            assert_eq!(loaded.theme, fallback, "{slug} drifted from its asset");
        }
    }

    #[test]
    fn variant_classification_splits_the_catalog_with_margin() {
        let catalog = ThemeCatalog::load(repo_root());
        let light = catalog
            .entries()
            .filter(|entry| entry.theme().is_light())
            .map(|entry| entry.slug().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            light,
            vec![
                "catppuccin-latte",
                "gruvbox-light",
                "kanagawa-lotus",
                "solarized-light"
            ]
        );

        // No palette sits near the 0.35 threshold, so the rule is not a coin
        // flip for any bundled theme.
        for entry in catalog.entries() {
            let luminance = super::relative_luminance(entry.theme().user);
            let (low, high) = if entry.theme().is_light() {
                (0.0, 0.25)
            } else {
                (0.60, 1.0)
            };
            assert!(
                (low..=high).contains(&luminance),
                "{} sits too close to the light/dark boundary ({luminance})",
                entry.slug()
            );
        }
    }

    /// Every role in every bundled theme clears WCAG AA against the background
    /// its variant implies. `scripts/theme_contrast.py --write` is what fixes a
    /// failure here; do not hand-edit the hex.
    #[test]
    fn every_bundled_role_meets_wcag_aa() {
        const AA: f64 = 4.5;
        let catalog = ThemeCatalog::load(repo_root());
        for entry in catalog.entries() {
            let theme = entry.theme();
            let background = if theme.is_light() {
                Color::Rgb {
                    r: 0xFF,
                    g: 0xFF,
                    b: 0xFF,
                }
            } else {
                Color::Rgb {
                    r: 0x1A,
                    g: 0x1A,
                    b: 0x1A,
                }
            };
            for (role, color) in [
                ("user", theme.user),
                ("assistant", theme.assistant),
                ("reasoning", theme.reasoning),
                ("tool_call", theme.tool_call),
                ("tool_result", theme.tool_result),
                ("error", theme.error),
                ("status", theme.status),
                ("muted", theme.muted),
            ] {
                let ratio = contrast_ratio(color, background);
                assert!(
                    ratio >= AA,
                    "{} {role} is {ratio:.2}:1, below {AA}:1",
                    entry.slug()
                );
            }
        }
    }

    fn contrast_ratio(first: Color, second: Color) -> f64 {
        let (first, second) = (
            super::relative_luminance(first),
            super::relative_luminance(second),
        );
        (first.max(second) + 0.05) / (first.min(second) + 0.05)
    }

    #[test]
    fn studio_embedded_palettes_match_shipped_assets() {
        let root = repo_root();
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

    /// The statusline studio embeds the same palettes in its own slug-keyed JS
    /// literal. A design tool showing colors the product does not ship is worse
    /// than no tool, so it is held to the assets too.
    /// `scripts/theme_contrast.py --write` regenerates it.
    #[test]
    fn statusline_studio_palettes_match_shipped_assets() {
        let root = repo_root();
        let studio =
            fs::read_to_string(root.join("docs").join("pluto-statusline-studio.html")).unwrap();
        for slug in BUNDLED_THEME_SLUGS {
            let asset: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(root.join("themes").join(format!("{slug}.json"))).unwrap(),
            )
            .unwrap();
            let line = studio
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("\"{slug}\":")))
                .unwrap_or_else(|| panic!("{slug} is missing from the statusline studio"));
            for (role, value) in asset["colors"].as_object().unwrap() {
                let expected = format!("{role}:\"{}\"", value.as_str().unwrap());
                assert!(
                    line.contains(&expected),
                    "statusline studio {slug} {role} is stale; expected {expected}"
                );
            }
        }
    }

    #[test]
    fn config_file_selection_is_relative_and_wins_over_name() {
        let config = ThemeConfig {
            name: Some("solarized-dark".into()),
            file: Some("themes/custom.json".into()),
        };
        assert_eq!(
            selection_from_config(&config, "/tmp/project/pluto.toml"),
            ThemeSelection::File("/tmp/project/themes/custom.json".into())
        );
    }
}
