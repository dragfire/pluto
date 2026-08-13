use anyhow::{Context, Result};
use std::path::PathBuf;

/// The global pluto state directory, `~/.pluto`. Holds the config file
/// (`config.toml`) and the session database (`pluto.db`) shared across every
/// workspace, so projects stay free of per-run state files.
pub fn pluto_home() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".pluto"))
}

/// Path to the global TOML config, `~/.pluto/config.toml`.
pub fn config_path() -> Result<PathBuf> {
    Ok(pluto_home()?.join("config.toml"))
}

/// Path to the global session database, `~/.pluto/pluto.db`.
pub fn db_path() -> Result<PathBuf> {
    Ok(pluto_home()?.join("pluto.db"))
}

/// Directory holding user-authored agent definitions, `~/.pluto/agents`.
/// One `*.md` file per agent; see `docs/AGENTS_AUTHORING.md`.
pub fn agents_dir() -> Result<PathBuf> {
    Ok(pluto_home()?.join("agents"))
}

/// Path to the CLI's machine-written state, `~/.pluto/state.toml`.
///
/// Deliberately not `config.toml`: this file is rewritten on every model or
/// agent switch, and the preference writer is not format-preserving, so folding
/// churn like this into the hand-authored config would erase its comments and
/// key order a few switches into a session.
pub fn state_path() -> Result<PathBuf> {
    Ok(pluto_home()?.join("state.toml"))
}

/// Path to stored provider API keys, `~/.pluto/credentials.toml`.
///
/// Separate from `config.toml` so a live key is never in the file people
/// copy between machines, paste into an issue, or commit. Written owner-only;
/// see `pluto_engine::credentials`.
pub fn credentials_path() -> Result<PathBuf> {
    Ok(pluto_home()?.join("credentials.toml"))
}

/// Path to the synced model catalog, `~/.pluto/models.toml`.
///
/// Machine-written like [`state_path`], and for the same reason: it is
/// regenerated wholesale by `pluto models sync`, so it cannot live in the
/// hand-authored config without a sync erasing the comments around it. It is
/// also safe to delete — a missing cache costs the synced model list and
/// nothing else.
pub fn models_path() -> Result<PathBuf> {
    Ok(pluto_home()?.join("models.toml"))
}

/// One-time upgrade from the old workspace-local layout: if the global config
/// is absent but a legacy `pluto.toml` sits in the working directory, copy it
/// into `~/.pluto/config.toml` so an upgrade doesn't silently drop the model
/// catalog or provider settings. No-op otherwise.
///
/// The copy is pure — the legacy file is left in place for the caller to
/// clean up once the migration has happened.
pub fn migrate_workspace_config() -> Result<bool> {
    let config = config_path()?;
    if config.exists() {
        return Ok(false);
    }
    let legacy = PathBuf::from("pluto.toml");
    if !legacy.exists() {
        return Ok(false);
    }
    std::fs::copy(&legacy, &config).with_context(|| {
        format!(
            "failed to migrate {} to {}",
            legacy.display(),
            config.display()
        )
    })?;
    Ok(true)
}
