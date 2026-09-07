//! Machine-written CLI state, `~/.pluto/state.toml`.
//!
//! Deliberately separate from `config.toml`. The two files answer different
//! questions — config is what the user decided, this is what the user last did
//! — and they have different write patterns: config is rewritten on a
//! preference change, this on every accepted model or agent switch. The
//! preference writer round-trips through `toml::Value`, which does not preserve
//! comments or key order, so keeping switch churn out of the hand-authored file
//! is what stops a session from slowly erasing it.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use pluto_engine::history::WorkspaceKey;

/// How many entries an MRU list keeps. Enough to cover the handful of models or
/// agents anyone alternates between, short enough that the list stays scannable
/// when it seeds a picker.
const MRU_LIMIT: usize = 8;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CliState {
    /// Model ids, most recently selected first.
    #[serde(default)]
    pub recent_models: Vec<String>,
    /// Agent names, most recently selected first.
    #[serde(default)]
    pub recent_agents: Vec<String>,
    /// Absolute workspace path to the agent last used there. A `BTreeMap` so
    /// the file has a stable key order and a diff of it means something.
    #[serde(default)]
    pub last_agent_by_workspace: BTreeMap<String, String>,
}

impl CliState {
    /// Read the state file, falling back to an empty state.
    ///
    /// Neither a missing file nor a corrupt one is an error. This is preference
    /// data: refusing to start the TUI over it would trade a cosmetic loss for
    /// a total one. A parse failure is warned about rather than swallowed, so
    /// the loss is still on the record (the theme resolver is the reference).
    pub fn load(path: &Path) -> Self {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to read CLI state; starting empty");
                return Self::default();
            }
        };
        match toml::from_str(&contents) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to parse CLI state; starting empty");
                Self::default()
            }
        }
    }

    /// Replace the state file atomically.
    ///
    /// Deliberately no lock, unlike `config.toml`: this file is written whole
    /// from the value in memory rather than merged, so the worst a concurrent
    /// writer costs is one session's MRU ordering. What the rename buys is
    /// that a crash cannot leave a truncated file behind — the old contents
    /// stay until the new ones are complete on disk.
    pub fn store(&self, path: &Path) -> Result<()> {
        let contents = toml::to_string(self).context("failed to serialize CLI state")?;
        pluto_engine::persist::write_atomic(path, contents.as_bytes(), None)
            .with_context(|| format!("failed to write CLI state at {}", path.display()))
    }

    /// The agent last used in `workspace`, if one was recorded.
    pub fn last_agent(&self, workspace: &Path) -> Option<&str> {
        self.last_agent_by_workspace
            .get(&workspace_key(workspace))
            .map(String::as_str)
    }

    pub fn touch_model(&mut self, id: &str) {
        touch(&mut self.recent_models, id);
    }

    pub fn touch_agent(&mut self, name: &str, workspace: &Path) {
        touch(&mut self.recent_agents, name);
        self.last_agent_by_workspace
            .insert(workspace_key(workspace), name.to_string());
    }
}

/// Canonicalized so `.` and a symlinked path do not become two entries for one
/// project.
///
/// Delegates to the engine's [`WorkspaceKey`] so this file and the session store
/// cannot drift into two different answers for "is this the same workspace?" —
/// they keyed the same directory two ways before the type existed.
fn workspace_key(workspace: &Path) -> String {
    WorkspaceKey::new(workspace).to_string()
}

fn touch(list: &mut Vec<String>, value: &str) {
    list.retain(|existing| existing != value);
    list.insert(0, value.to_string());
    list.truncate(MRU_LIMIT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touching_moves_an_entry_to_the_front_without_duplicating_it() {
        let mut state = CliState::default();
        state.touch_model("a");
        state.touch_model("b");
        state.touch_model("a");
        assert_eq!(state.recent_models, vec!["a", "b"]);
    }

    #[test]
    fn an_mru_list_stays_bounded() {
        let mut state = CliState::default();
        for index in 0..MRU_LIMIT + 4 {
            state.touch_model(&format!("model-{index}"));
        }
        assert_eq!(state.recent_models.len(), MRU_LIMIT);
        assert_eq!(state.recent_models[0], format!("model-{}", MRU_LIMIT + 3));
    }

    #[test]
    fn the_last_agent_is_recorded_per_workspace() {
        let one = tempfile::tempdir().expect("tempdir");
        let two = tempfile::tempdir().expect("tempdir");
        let mut state = CliState::default();

        state.touch_agent("reviewer", one.path());
        state.touch_agent("build", two.path());

        assert_eq!(state.last_agent(one.path()), Some("reviewer"));
        assert_eq!(state.last_agent(two.path()), Some("build"));
    }

    #[test]
    fn state_round_trips_through_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let mut state = CliState::default();
        state.touch_agent("reviewer", dir.path());
        state.touch_model("openrouter/x");
        state.store(&path).expect("store");

        let loaded = CliState::load(&path);
        assert_eq!(loaded.recent_agents, vec!["reviewer"]);
        assert_eq!(loaded.recent_models, vec!["openrouter/x"]);
        assert_eq!(loaded.last_agent(dir.path()), Some("reviewer"));
    }

    /// Preference data must never be the reason the TUI refuses to start.
    #[test]
    fn a_corrupt_state_file_loads_as_empty_rather_than_failing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        std::fs::write(&path, "this is not = = toml").expect("write");

        let loaded = CliState::load(&path);
        assert!(loaded.recent_agents.is_empty());
    }

    #[test]
    fn a_missing_state_file_loads_as_empty() {
        let loaded = CliState::load(Path::new("/nonexistent/pluto/state.toml"));
        assert!(loaded.recent_models.is_empty());
    }
}
