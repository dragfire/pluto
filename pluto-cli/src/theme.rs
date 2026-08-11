use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub use pluto_tui::theme::{
    BUNDLED_THEME_SLUGS, LoadedTheme, Theme, ThemeCatalog, ThemeCatalogEntry, ThemeError,
    ThemeSelection,
};

/// Resolve the CLI theme configuration after the config layer has selected it.
/// A file is authoritative when present; a named theme uses the renderer's
/// warning-preserving fallback behavior.
pub fn resolve(config: &crate::config::ThemeConfig) -> Result<Theme> {
    if let Some(path) = &config.file {
        return Theme::load_file(path)
            .map(|loaded| loaded.theme)
            .with_context(|| format!("failed to load configured theme file {}", path));
    }
    Ok(Theme::by_name(
        config.name.as_deref().unwrap_or("kanagawa-wave"),
    ))
}

pub fn selection_from_config(
    config: &crate::config::ThemeConfig,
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

impl From<&crate::config::ThemeConfig> for Theme {
    fn from(config: &crate::config::ThemeConfig) -> Self {
        Theme::by_name(config.name.as_deref().unwrap_or("kanagawa-wave"))
    }
}

#[cfg(test)]
mod tests {
    use super::{ThemeSelection, selection_from_config, theme_file_arg};
    use crate::config::ThemeConfig;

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
