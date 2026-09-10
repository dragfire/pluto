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

/// Directory holding user-authored agent definitions, `~/.pluto/agents`, with
/// one `*.md` file per agent.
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

/// Whether the global config is still byte-for-byte the template a first run
/// writes — that is, present but carrying no decision of the user's.
///
/// This is what keeps the migration reachable. Startup creates the default
/// config before it prints "run `pluto config migrate`", so an existence check
/// alone made the advertised command refuse the moment it was advertised: the
/// upgrade path was closed by the same launch that recommended it. Comparing
/// against the template distinguishes "we wrote this a second ago" from "the
/// user has settings here", which is the distinction the refusal actually
/// wants to make.
///
/// A missing file is not pristine — it is absent; callers check for it
/// separately. An unreadable one is not pristine either: refusing to import
/// over a file we cannot inspect is the safe direction.
pub fn config_is_pristine_default(config: &std::path::Path) -> bool {
    std::fs::read_to_string(config).is_ok_and(|body| body == crate::config::DEFAULT_CONFIG)
}

/// The legacy workspace-local `pluto.toml` an upgrade could import, if there
/// is one and the global config is either absent or still the untouched
/// default.
///
/// Reported, never copied: startup importing this file meant a cloned
/// repository could set the user's approval policy, sandbox, and provider
/// endpoints for every later session. The import is
/// [`import_workspace_config`], reached through `pluto config migrate`.
pub fn legacy_workspace_config() -> Result<Option<PathBuf>> {
    let config = config_path()?;
    if config.exists() && !config_is_pristine_default(&config) {
        return Ok(None);
    }
    let legacy = PathBuf::from("pluto.toml");
    Ok(legacy.exists().then_some(legacy))
}

/// Copy a legacy `pluto.toml` into `~/.pluto/config.toml`.
///
/// Refuses to overwrite a global config the user has settings in: this is an
/// upgrade path for an install that has none, not a way to replace one. The
/// untouched default template is not such a config — see
/// [`config_is_pristine_default`] — so the file startup writes on the way to
/// recommending this command does not block it. The source is left in place
/// for the caller to clean up.
pub fn import_workspace_config(legacy: &std::path::Path) -> Result<PathBuf> {
    let config = config_path()?;
    anyhow::ensure!(
        !config.exists() || config_is_pristine_default(&config),
        "{} already has settings in it; migrating would discard them. Merge the values \
         you want from {} by hand instead.",
        config.display(),
        legacy.display()
    );
    if let Some(parent) = config.parent() {
        pluto_engine::persist::create_private_dir(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::copy(legacy, &config).with_context(|| {
        format!(
            "failed to import {} to {}",
            legacy.display(),
            config.display()
        )
    })?;
    Ok(config)
}
