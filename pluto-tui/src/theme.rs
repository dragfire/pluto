use crossterm::style::Color;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ThemeError {
    #[error("failed to read theme file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse theme file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("unknown bundled theme {0}")]
    UnknownSlug(String),
}

#[derive(Debug)]
struct ParseMessage(String);

impl std::fmt::Display for ParseMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl StdError for ParseMessage {}

fn parse_error(path: &Path, message: impl Into<String>) -> ThemeError {
    ThemeError::Parse {
        path: path.to_path_buf(),
        source: Box::new(ParseMessage(message.into())),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Primary text inside interactive surfaces: palette entries, picker rows
    /// and tabs, the command an approval is asking about, a masked credential.
    /// Paired with [`Theme::muted`], which carries the secondary text beside it.
    ///
    /// Named for what it inks, not for who caused it. It was `user` while it
    /// also carried the person's prompt; the prompt has [`Theme::prompt`] now,
    /// and what is left is a list of options someone is choosing *from*.
    pub foreground: Color,
    /// The person's prompt, in the composer and once cemented.
    ///
    /// Separate from [`Theme::user`] because that role also inks lists of
    /// options the person is only *choosing* from, and from
    /// [`Theme::assistant`] because a wrapped prompt sits directly above the
    /// reply with nothing else to separate them.
    pub prompt: Color,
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
    /// `user` is the name this role shipped under, kept as an alias so a
    /// palette written against it still loads.
    #[serde(alias = "user")]
    foreground: String,
    /// Optional: a palette written before this role existed still loads, and
    /// falls back to `user`, which is the ink the prompt had then. A documented
    /// default, not error handling — an unparsable value is still rejected.
    #[serde(default)]
    prompt: Option<String>,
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
    let [_, r, g, b] = hex.to_be_bytes();
    Color::Rgb { r, g, b }
}

impl Theme {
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
            foreground: rgb(0xDCD7BA),  // fuji white
            prompt: rgb(0xFFA066),      // surimi orange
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
            foreground: rgb(0x545464),  // lotus ink
            prompt: rgb(0xBA5D00),      // lotus orange, darkened to AA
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
    /// `foreground`, the primary ink.
    ///
    /// Derived rather than declared in the JSON schema: it needs no asset
    /// change, cannot disagree with the colors it describes, and works for
    /// user-supplied `--theme-file` palettes that never see this repo. The
    /// bundled catalog separates with wide margin — the four light themes sit
    /// below 0.20 and all four dark ones above 0.67.
    pub fn is_light(&self) -> bool {
        relative_luminance(self.foreground) < LIGHT_LUMINANCE_MAX
    }

    /// Load the stable Theme Studio interchange format. Preview-only colors and
    /// text styles intentionally do not cross this boundary.
    pub fn load_file(path: impl AsRef<Path>) -> Result<LoadedTheme, ThemeError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|source| ThemeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&content, path)
    }

    /// Parse the interchange format. `path` only labels errors.
    pub fn parse(content: &str, path: &Path) -> Result<LoadedTheme, ThemeError> {
        let file: ThemeFile =
            serde_json::from_str(content).map_err(|source| ThemeError::Parse {
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        if file.version != 1 {
            return Err(parse_error(
                path,
                format!(
                    "unsupported theme file version {}; expected 1",
                    file.version
                ),
            ));
        }
        let name = file.name.trim();
        if name.is_empty() {
            return Err(parse_error(path, "theme name must not be empty"));
        }
        let colors = file.colors;
        Ok(LoadedTheme {
            name: name.to_string(),
            theme: Theme {
                foreground: parse_hex("foreground", &colors.foreground, path)?,
                prompt: match &colors.prompt {
                    Some(value) => parse_hex("prompt", value, path)?,
                    None => parse_hex("foreground", &colors.foreground, path)?,
                },
                assistant: parse_hex("assistant", &colors.assistant, path)?,
                reasoning: parse_hex("reasoning", &colors.reasoning, path)?,
                tool_call: parse_hex("tool_call", &colors.tool_call, path)?,
                tool_result: parse_hex("tool_result", &colors.tool_result, path)?,
                error: parse_hex("error", &colors.error, path)?,
                status: parse_hex("status", &colors.status, path)?,
                muted: parse_hex("muted", &colors.muted, path)?,
            },
        })
    }
}

/// Every bundled theme, compiled in.
///
/// [`ThemeCatalog::load`] reads `themes/` beside a root, which an installed
/// binary does not have; without this the shipped catalog is empty and every
/// `/theme` selection falls back to [`Theme::dark`].
const EMBEDDED_THEMES: &[(&str, &str)] = &[
    (
        "kanagawa-wave",
        include_str!("../../themes/kanagawa-wave.json"),
    ),
    (
        "kanagawa-lotus",
        include_str!("../../themes/kanagawa-lotus.json"),
    ),
    (
        "catppuccin-mocha",
        include_str!("../../themes/catppuccin-mocha.json"),
    ),
    (
        "catppuccin-latte",
        include_str!("../../themes/catppuccin-latte.json"),
    ),
    (
        "gruvbox-dark",
        include_str!("../../themes/gruvbox-dark.json"),
    ),
    (
        "gruvbox-light",
        include_str!("../../themes/gruvbox-light.json"),
    ),
    (
        "solarized-dark",
        include_str!("../../themes/solarized-dark.json"),
    ),
    (
        "solarized-light",
        include_str!("../../themes/solarized-light.json"),
    ),
    ("ember-dark", include_str!("../../themes/ember-dark.json")),
    ("ember-light", include_str!("../../themes/ember-light.json")),
];

impl ThemeCatalog {
    /// The catalog a shipped binary uses. Compiled in, so it does not depend
    /// on a `themes/` directory beside the working directory.
    pub fn bundled() -> Self {
        let mut themes = BTreeMap::new();
        for (slug, source) in EMBEDDED_THEMES {
            match Theme::parse(source, Path::new(slug)) {
                Ok(theme) => {
                    themes.insert((*slug).to_string(), theme);
                }
                Err(error) => {
                    tracing::warn!(theme = slug, %error, "invalid embedded theme excluded")
                }
            }
        }
        Self { themes }
    }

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

    pub fn resolve(&self, selection: ThemeSelection) -> Result<LoadedTheme, ThemeError> {
        match selection {
            ThemeSelection::File(path) => Theme::load_file(path),
            ThemeSelection::Bundled(slug) => self
                .themes
                .get(&canonical_slug(&slug))
                .cloned()
                .ok_or(ThemeError::UnknownSlug(slug)),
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
    "ember-dark",
    "ember-light",
];

fn canonical_slug(slug: &str) -> String {
    match slug {
        "dark" => "kanagawa-wave".into(),
        "light" => "kanagawa-lotus".into(),
        value => value.into(),
    }
}

fn parse_hex(role: &str, value: &str, path: &Path) -> Result<Color, ThemeError> {
    let digits = value.strip_prefix('#').filter(|digits| digits.len() == 6);
    let Some(digits) = digits else {
        return Err(parse_error(
            path,
            format!("{role} must be a six-digit #RRGGBB color"),
        ));
    };
    let value = u32::from_str_radix(digits, 16)
        .map_err(|_| parse_error(path, format!("{role} must be a six-digit #RRGGBB color")))?;
    Ok(rgb(value))
}

/*
 * The remainder of the old CLI module is intentionally not part of this
 * crate: config-relative selection and command-line parsing belong to
 * pluto-cli. The theme primitives above remain independent of engine types.
 */

#[cfg(test)]
mod tests {
    use super::{BUNDLED_THEME_SLUGS, Theme, ThemeCatalog, ThemeError, ThemeSelection};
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

    /// The role shipped as `user`, so a palette written against that spelling
    /// still loads. Renaming a role in the type must not invalidate files
    /// people already have on disk.
    #[test]
    fn a_palette_using_the_old_user_key_still_loads() {
        let path = temp_theme_path("legacy-user-key");
        fs::write(
            &path,
            r##"{
                "version": 1,
                "name": "Legacy Key",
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
        assert_eq!(
            loaded.theme.foreground,
            Color::Rgb {
                r: 0x01,
                g: 0x02,
                b: 0x03
            }
        );
        // And the two spellings agree.
        let renamed = temp_theme_path("new-foreground-key");
        fs::write(
            &renamed,
            fs::read_to_string(&path)
                .unwrap()
                .replace("\"user\"", "\"foreground\""),
        )
        .unwrap();
        assert_eq!(
            Theme::load_file(&renamed).unwrap().theme,
            loaded.theme,
            "`user` and `foreground` must load identically"
        );
    }

    /// A palette written before the `prompt` role existed still loads, and the
    /// prompt keeps the ink it had then. The role is optional precisely so a
    /// `--theme-file` a person wrote against v1 does not start failing.
    #[test]
    fn a_palette_without_a_prompt_role_falls_back_to_user() {
        let path = temp_theme_path("legacy-no-prompt");
        fs::write(
            &path,
            r##"{
                "version": 1,
                "name": "Legacy",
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
        assert_eq!(loaded.theme.prompt, loaded.theme.foreground);
        assert_eq!(
            loaded.theme.prompt,
            Color::Rgb {
                r: 0x01,
                g: 0x02,
                b: 0x03
            }
        );
    }

    /// An unparsable `prompt` is still rejected: optional means "may be
    /// omitted", not "may be malformed".
    #[test]
    fn a_malformed_prompt_role_is_rejected() {
        let path = temp_theme_path("bad-prompt");
        fs::write(
            &path,
            r##"{
                "version": 1,
                "name": "Bad",
                "colors": {
                    "user": "#010203",
                    "prompt": "orange",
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
        assert!(
            error.contains("prompt must be a six-digit #RRGGBB color"),
            "{error}"
        );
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
            loaded.theme.foreground,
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

        assert!(error.contains("foreground must be a six-digit #RRGGBB color"));
        fs::remove_file(path).unwrap();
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
            assert_eq!(value["colors"].as_object().unwrap().len(), 9);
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
    fn an_unknown_bundled_slug_is_rejected() {
        let catalog = ThemeCatalog::load(repo_root());
        let error = catalog
            .resolve(ThemeSelection::Bundled("does-not-exist".into()))
            .unwrap_err();
        assert!(matches!(error, ThemeError::UnknownSlug(slug) if slug == "does-not-exist"));
    }

    /// Both studios list the role names in JS, separately from the palettes
    /// they colour. A role can therefore ship with values but no control to
    /// edit it, which is what happened to `prompt`: the palettes matched on
    /// every role the doc already knew, so the colour comparison passed.
    ///
    /// Compare the *names* against a shipped asset, so the lists cannot drift
    /// from the roles that actually exist without failing here too.
    #[test]
    fn studio_role_lists_cover_every_shipped_role() {
        let root = repo_root();
        let asset: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(root.join("themes").join("kanagawa-wave.json")).unwrap(),
        )
        .unwrap();
        // Do not rely on `serde_json` map order for the role set. The map is a
        // `BTreeMap` (sorts keys) when this crate is built alone and an
        // order-preserving `IndexMap` in a workspace build and in the shipped
        // binary, because several workspace dependencies enable
        // `serde_json/preserve_order`. Sort explicitly so the comparison is
        // over the role *set* whatever the underlying map order happens to be.
        let mut roles: Vec<String> = asset["colors"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        roles.sort();

        let listed = |doc: &str, name: &str| -> Vec<String> {
            let text = fs::read_to_string(root.join("docs").join(doc)).unwrap();
            let marker = format!("const {name} = [");
            let start = text
                .find(&marker)
                .unwrap_or_else(|| panic!("{doc} has no `{marker}`; the generator writes into it"))
                + marker.len();
            let body = &text[start..start + text[start..].find(']').unwrap()];
            body.split(',')
                .filter_map(|entry| {
                    let entry = entry.trim().trim_matches('"');
                    (!entry.is_empty()).then(|| entry.to_owned())
                })
                .collect()
        };

        for (doc, name) in [
            ("pluto-theme-studio.html", "SEMANTIC_ROLES"),
            ("pluto-statusline-studio.html", "SLOTS"),
        ] {
            let mut found = listed(doc, name);
            found.sort();
            assert_eq!(found, roles, "{doc} `{name}` is stale");
        }

        // The theme studio also needs an editable row per role, or a role is
        // coloured by the palette but unreachable in the UI.
        let studio = fs::read_to_string(root.join("docs").join("pluto-theme-studio.html")).unwrap();
        for role in &roles {
            assert!(
                studio.contains(&format!("[\"{role}\", \"")),
                "pluto-theme-studio.html COLOR_DEFS has no row for {role}"
            );
        }
    }

    /// The embedded copies are what ships; `themes/` is what the contrast
    /// tooling and the studios regenerate. Drift means a released binary
    /// renders a palette no asset in the repo describes.
    #[test]
    fn the_embedded_catalog_matches_the_shipped_assets() {
        let embedded = ThemeCatalog::bundled();
        let on_disk = ThemeCatalog::load(repo_root());

        let mut expected = BUNDLED_THEME_SLUGS.to_vec();
        expected.sort_unstable();
        assert_eq!(embedded.slugs().collect::<Vec<_>>(), expected);
        for slug in BUNDLED_THEME_SLUGS {
            let selection = ThemeSelection::Bundled((*slug).to_string());
            assert_eq!(
                embedded.resolve(selection.clone()).unwrap(),
                on_disk.resolve(selection).unwrap(),
                "embedded {slug} differs from themes/{slug}.json"
            );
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
                "ember-light",
                "gruvbox-light",
                "kanagawa-lotus",
                "solarized-light"
            ]
        );

        // No palette sits near the 0.35 threshold, so the rule is not a coin
        // flip for any bundled theme.
        for entry in catalog.entries() {
            let luminance = super::relative_luminance(entry.theme().foreground);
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
                ("foreground", theme.foreground),
                ("prompt", theme.prompt),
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
}
