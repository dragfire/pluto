use anyhow::{Context, Result};
use pluto_engine::access::{PromptSourcePaths, protected_state_roots};
use std::path::{Path, PathBuf};

/// Every file Pluto owns, under one root resolved once.
///
/// Built at a process entry point and passed down, so config, credentials,
/// model cache and history cannot come from different trees.
#[derive(Debug, Clone)]
pub struct StateLayout {
    root: PathBuf,
}

impl StateLayout {
    /// The default root, `~/.pluto`.
    ///
    /// `~/.visor` is never consulted: an absent `~/.pluto` is an ordinary first
    /// run whatever else is on disk.
    pub fn from_home() -> Result<Self> {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(Self {
            root: PathBuf::from(home).join(".pluto"),
        })
    }

    /// An explicit root, from a `--state-dir` override or a test.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The state root. Diagnostics use this rather than a `~/.pluto` literal,
    /// which `--state-dir` and `HOME` both move.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The hand-authored global config, `config.toml`.
    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// The session database, `pluto.db`, shared across every workspace so
    /// projects stay free of per-run state files.
    pub fn db(&self) -> PathBuf {
        self.root.join("pluto.db")
    }

    /// User-authored agent definitions, one `*.md` file per agent.
    pub fn agents(&self) -> PathBuf {
        self.root.join("agents")
    }

    /// The CLI's machine-written state, `state.toml`.
    ///
    /// Deliberately not `config.toml`: this file is rewritten on every model or
    /// agent switch, and the preference writer is not format-preserving, so
    /// folding churn like this into the hand-authored config would erase its
    /// comments and key order a few switches into a session.
    pub fn state(&self) -> PathBuf {
        self.root.join("state.toml")
    }

    /// Stored provider API keys, `credentials.toml`.
    ///
    /// Separate from `config.toml` so a live key is never in the file people
    /// copy between machines, paste into an issue, or commit. Written
    /// owner-only; see `pluto_engine::credentials`.
    pub fn credentials(&self) -> PathBuf {
        self.root.join("credentials.toml")
    }

    /// The synced model catalog, `models.toml`.
    ///
    /// Machine-written like [`StateLayout::state`], and for the same reason: it
    /// is regenerated wholesale by `pluto models sync`, so it cannot live in
    /// the hand-authored config without a sync erasing the comments around it.
    /// It is also safe to delete — a missing cache costs the synced model list
    /// and nothing else.
    pub fn models(&self) -> PathBuf {
        self.root.join("models.toml")
    }

    /// Create the root if it is absent, owner-only.
    ///
    /// Private, not `create_dir_all`'s umask-dependent default: this directory
    /// holds credentials, transcripts and logs, and it is created once at
    /// startup by every entry point — interactive, headless and ACP — so this
    /// is the single place the mode can be got right for all three.
    pub fn ensure_root(&self) -> Result<()> {
        pluto_engine::persist::create_private_dir(&self.root)
            .with_context(|| format!("failed to create {}", self.root.display()))
    }
}

/// The path inputs every host hands the engine, which never looks for a home
/// directory itself.
#[derive(Debug, Clone)]
pub struct HostPaths {
    pub protected_roots: Vec<PathBuf>,
    pub prompt_sources: PromptSourcePaths,
}

impl HostPaths {
    pub fn from_home() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
        Ok(Self {
            protected_roots: protected_state_roots(&home),
            prompt_sources: PromptSourcePaths {
                pluto_home: Some(home.join(".pluto")),
                home_dir: Some(home),
            },
        })
    }
}

/// `~`-relative rendering of a workspace path, for display only.
///
/// Two checkouts of one project differ in the tail of the path, so shortening
/// the head is what makes a session listing readable without losing what
/// distinguishes its rows. Shared by `--sessions` and the `/resume` picker so
/// one session cannot be labelled two ways depending on where it is shown.
pub fn home_relative(path: &std::path::Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_file_sits_under_the_one_root() {
        let layout = StateLayout::at("/tmp/example-root");
        for path in [
            layout.config(),
            layout.db(),
            layout.agents(),
            layout.state(),
            layout.credentials(),
            layout.models(),
        ] {
            assert!(
                path.starts_with("/tmp/example-root"),
                "{} escaped the root",
                path.display()
            );
        }
    }

    #[test]
    fn the_default_root_is_pluto_and_ignores_a_legacy_tree() {
        // Drives `from_home`; a hand-built expected path could not observe the
        // resolver consulting `~/.visor`.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".visor")).unwrap();
        std::fs::write(home.path().join(".visor/config.toml"), "legacy = true").unwrap();

        // SAFETY: single-threaded test; restored below.
        let previous = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", home.path()) };
        let layout = StateLayout::from_home().unwrap();
        if let Some(previous) = previous {
            unsafe { std::env::set_var("HOME", previous) };
        }

        assert_eq!(layout.root(), home.path().join(".pluto"));
        assert!(
            !layout.config().exists(),
            "resolved a config out of the legacy tree"
        );
    }
}
