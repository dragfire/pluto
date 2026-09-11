use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub use pluto_tui::theme::{
    BUNDLED_THEME_SLUGS, LoadedTheme, Theme, ThemeCatalog, ThemeCatalogEntry, ThemeError,
    ThemeSelection,
};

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
    // The application's default. `pluto_tui::Theme::dark()` stays Kanagawa:
    // the framework must not carry this product's brand.
    ThemeSelection::Bundled(
        config
            .name
            .clone()
            .unwrap_or_else(crate::config::ThemeConfig::default_name),
    )
}

/// What the session is actually painted with after a substitution.
///
/// The catalog can fail as a whole — an installation whose bundled assets are
/// all unreadable — and the framework's asset-free [`Theme::dark`] is what runs
/// then. It has no catalog entry, so a [`ThemeSelection`] cannot name it, and a
/// notice that reported the last *candidate* instead would name a theme that
/// failed to load as the one in use.
#[derive(Debug, PartialEq, Eq)]
pub enum AppliedTheme {
    /// A theme that resolved from the catalog.
    Resolved(ThemeSelection),
    /// Nothing in the catalog resolved; `Theme::dark()` is in force.
    BuiltIn,
}

/// A startup theme selection that did not load, and what was used instead.
///
/// The framework reports a typed [`ThemeError`] and stops there; substituting a
/// theme is the application's decision, so this carries the substitution back to
/// the session as something the user can see. A fallback that only reached the
/// log file would be a silent one.
#[derive(Debug)]
pub struct ThemeFallback {
    requested: ThemeSelection,
    error: ThemeError,
    applied: AppliedTheme,
}

impl ThemeFallback {
    pub(crate) fn new(requested: ThemeSelection, error: ThemeError, applied: AppliedTheme) -> Self {
        Self {
            requested,
            error,
            applied,
        }
    }

    /// The session-visible line, in the shape `ui::experiments` already uses.
    pub fn notice(&self) -> String {
        format!("⚠ {}; using {}.", self.error, describe(&self.applied))
    }

    pub fn requested(&self) -> &ThemeSelection {
        &self.requested
    }

    pub fn applied(&self) -> &AppliedTheme {
        &self.applied
    }
}

fn describe(applied: &AppliedTheme) -> String {
    match applied {
        AppliedTheme::Resolved(ThemeSelection::Bundled(slug)) => slug.clone(),
        AppliedTheme::Resolved(ThemeSelection::File(path)) => path.display().to_string(),
        AppliedTheme::BuiltIn => "the built-in dark theme".to_string(),
    }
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
            selection_from_config(&config, "/tmp/project/config.toml"),
            ThemeSelection::File("/tmp/project/themes/custom.json".into())
        );
    }
}
