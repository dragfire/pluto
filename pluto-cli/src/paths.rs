use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Every file Pluto owns, under one root resolved once.
///
/// Built at a process entry point and passed down. The accessors are the only
/// way to name a file under the root, which is what keeps a caller from
/// resolving `HOME` a second time and reaching a different tree than the one
/// its neighbours are reading — the config, the credentials, the model cache
/// and the session database have to come from the same installation or they
/// describe different ones.
#[derive(Debug, Clone)]
pub struct StateLayout {
    root: PathBuf,
}

impl StateLayout {
    /// The default root, `~/.pluto`.
    ///
    /// `~/.visor` is never consulted. This release does not read, migrate, or
    /// even look for the pre-rename tree: an absent `~/.pluto` is an ordinary
    /// first run, whatever else is on disk. Users upgrading from Pluto
    /// re-onboard, and their old state is left untouched where it is.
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

    /// The state root itself. Use this for diagnostics rather than printing a
    /// literal `~/.pluto`: `--state-dir` and `HOME` both move it, and a
    /// message naming the wrong path sends the user to the wrong file.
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

    /// Create the root if it is absent.
    pub fn ensure_root(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root)
            .with_context(|| format!("failed to create {}", self.root.display()))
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
        // Drives `from_home` rather than asserting on a hand-built path: the
        // defect this guards is the resolver consulting `~/.visor`, and a test
        // that constructs the expected root itself could not observe that.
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
