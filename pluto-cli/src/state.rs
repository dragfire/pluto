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
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use pluto_engine::history::WorkspaceKey;
use serde::{Deserialize, Serialize};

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
    /// Project MCP approvals, scoped to the canonical workspace and server.
    #[serde(default, deserialize_with = "deserialize_project_trust")]
    pub mcp_project_trust: BTreeMap<String, BTreeMap<String, ProjectTrustEntry>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectTrustEntry {
    pub fingerprint: String,
    pub approved_at_unix: u64,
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
        Self::parse(&contents, path)
    }

    /// Parse state, warning and starting empty on a corrupt file. See
    /// [`Self::load`] for why a parse failure is not an error.
    fn parse(contents: &str, path: &Path) -> Self {
        match toml::from_str(contents) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "failed to parse CLI state; starting empty");
                Self::default()
            }
        }
    }

    /// Record `id` as the most recently selected model, in memory and on disk.
    pub fn record_model(&mut self, path: &Path, id: &str) -> Result<()> {
        self.touch_model(id);
        persist_operation(path, |state| state.touch_model(id))
    }

    /// Record `name` as the agent last used in `workspace`, and as the most
    /// recently selected agent, in memory and on disk.
    pub fn record_agent(&mut self, path: &Path, name: &str, workspace: &Path) -> Result<()> {
        self.touch_agent(name, workspace);
        persist_operation(path, |state| state.touch_agent(name, workspace))
    }

    /// The agent last used in `workspace`, if one was recorded.
    pub fn last_agent(&self, workspace: &Path) -> Option<&str> {
        self.last_agent_by_workspace
            .get(&workspace_key(workspace))
            .map(String::as_str)
    }

    /// The stored approval only counts while it is a valid fingerprint.
    pub fn mcp_project_fingerprint(&self, workspace: &Path, name: &str) -> Option<&str> {
        self.mcp_project_trust
            .get(&workspace_key(workspace))?
            .get(name)
            .filter(|entry| valid_fingerprint(&entry.fingerprint))
            .map(|entry| entry.fingerprint.as_str())
    }

    pub(crate) fn record_mcp_project_trust(
        path: &Path,
        workspace: &str,
        updates: &[(String, String)],
    ) -> Result<()> {
        let approved_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?
            .as_secs();
        persist_operation(path, |state| {
            let servers = state
                .mcp_project_trust
                .entry(workspace.to_string())
                .or_default();
            for (name, fingerprint) in updates {
                servers.insert(
                    name.clone(),
                    ProjectTrustEntry {
                        fingerprint: fingerprint.clone(),
                        approved_at_unix,
                    },
                );
            }
        })
    }

    /// In-memory only. Persisting is [`Self::record_model`]; this exists for
    /// the session's own view and for building a state value in a test.
    pub fn touch_model(&mut self, id: &str) {
        touch(&mut self.recent_models, id);
    }

    /// In-memory only. Persisting is [`Self::record_agent`].
    pub fn touch_agent(&mut self, name: &str, workspace: &Path) {
        touch(&mut self.recent_agents, name);
        self.last_agent_by_workspace
            .insert(workspace_key(workspace), name.to_string());
    }
}

/// Apply one selection to the file's *current* contents, under the lock, and
/// replace it atomically.
///
/// What is persisted is the operation, not the session's snapshot. Writing the
/// snapshot meant a session that loaded the file an hour ago wrote back an
/// hour-old `last_agent_by_workspace`, so choosing an agent in one project
/// silently erased another project's mapping and changed what its next launch
/// opened on. Atomic rename cannot help with that — it makes the losing write
/// complete, not correct — and neither would locking the whole-snapshot write,
/// which would serialize two stale copies rather than merge them.
///
/// Conflict rule: two sessions touching the *same* workspace or the same MRU
/// entry resolve last-writer-wins, which is what "most recently used" means.
/// Keys neither of them touched are carried through untouched.
fn persist_operation(path: &Path, apply: impl FnOnce(&mut CliState)) -> Result<()> {
    pluto_engine::persist::update::<anyhow::Error>(path, |current| {
        let mut state = CliState::parse(current, path);
        apply(&mut state);
        toml::to_string(&state).context("failed to serialize CLI state")
    })
    .with_context(|| format!("failed to write CLI state at {}", path.display()))
}

/// Canonicalized so `.` and a symlinked path do not become two entries for one
/// project.
///
/// Delegates to the engine's [`WorkspaceKey`] so this file and the session store
/// cannot drift into two different answers for "is this the same workspace?" —
/// they keyed the same directory two ways before the type existed.
pub(crate) fn workspace_key(workspace: &Path) -> String {
    WorkspaceKey::new(workspace).to_string()
}

fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint.len() == 64
        && fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn deserialize_project_trust<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, BTreeMap<String, ProjectTrustEntry>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = toml::Value::deserialize(deserializer)?;
    let Some(workspaces) = raw.as_table() else {
        return Ok(BTreeMap::new());
    };
    let mut parsed = BTreeMap::new();
    for (workspace, raw_servers) in workspaces {
        let Some(raw_servers) = raw_servers.as_table() else {
            continue;
        };
        let mut servers = BTreeMap::new();
        for (name, raw_entry) in raw_servers {
            let Some(entry) = raw_entry.as_table() else {
                continue;
            };
            let Some(fingerprint) = entry.get("fingerprint").and_then(toml::Value::as_str) else {
                continue;
            };
            let approved_at_unix = match entry.get("approved_at_unix") {
                None => 0,
                Some(toml::Value::Integer(value)) => match u64::try_from(*value) {
                    Ok(value) => value,
                    Err(_) => continue,
                },
                _ => continue,
            };
            servers.insert(
                name.clone(),
                ProjectTrustEntry {
                    fingerprint: fingerprint.to_string(),
                    approved_at_unix,
                },
            );
        }
        if !servers.is_empty() {
            parsed.insert(workspace.clone(), servers);
        }
    }
    Ok(parsed)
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
        state
            .record_agent(&path, "reviewer", dir.path())
            .expect("record agent");
        state
            .record_model(&path, "openrouter/x")
            .expect("record model");

        let loaded = CliState::load(&path);
        assert_eq!(loaded.recent_agents, vec!["reviewer"]);
        assert_eq!(loaded.recent_models, vec!["openrouter/x"]);
        assert_eq!(loaded.last_agent(dir.path()), Some("reviewer"));
    }

    /// Two sessions load the file, then each records a selection for its own
    /// project. Writing the session's whole snapshot would carry the first
    /// session's *stale* `last_agent_by_workspace` in the second write and
    /// erase the other project's mapping — changing what its next launch opens
    /// on. Atomic rename cannot merge two snapshots, and neither can a lock
    /// around writing one.
    ///
    /// Two `CliState` values rather than two processes on purpose: the hazard
    /// is the staleness of the snapshot, not a race for the file, and the
    /// cross-process locking `persist::update` provides has its own test in
    /// the engine. The writes here need not even overlap to lose the mapping.
    #[test]
    fn two_sessions_that_loaded_before_either_wrote_keep_both_mappings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let project_a = tempfile::tempdir().expect("tempdir");
        let project_b = tempfile::tempdir().expect("tempdir");

        // Both sessions read the file before either has written to it — the
        // ordinary case for two long-running windows.
        let mut session_a = CliState::load(&path);
        let mut session_b = CliState::load(&path);

        session_a
            .record_agent(&path, "plan", project_a.path())
            .expect("session a");
        session_b
            .record_agent(&path, "build", project_b.path())
            .expect("session b");

        let loaded = CliState::load(&path);
        assert_eq!(
            loaded.last_agent(project_a.path()),
            Some("plan"),
            "the first project's agent was erased by the second session"
        );
        assert_eq!(loaded.last_agent(project_b.path()), Some("build"));
    }

    /// A model switch touches no workspace mapping, so it must not carry one
    /// away either. This is the path a user takes without ever changing agent:
    /// pick a model in one window, lose another project's agent in the file.
    #[test]
    fn a_model_only_update_cannot_remove_another_sessions_workspace_mapping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let project = tempfile::tempdir().expect("tempdir");

        let mut model_session = CliState::load(&path);
        let mut agent_session = CliState::load(&path);
        agent_session
            .record_agent(&path, "reviewer", project.path())
            .expect("agent session");

        model_session
            .record_model(&path, "openrouter/x")
            .expect("model session");

        let loaded = CliState::load(&path);
        assert_eq!(loaded.last_agent(project.path()), Some("reviewer"));
        assert_eq!(loaded.recent_models, vec!["openrouter/x"]);
    }

    /// The defined conflict for the one case that genuinely is a conflict: two
    /// sessions choosing an agent for the *same* workspace. Last writer wins,
    /// which is what "last used" means.
    #[test]
    fn the_same_workspace_resolves_last_writer_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let project = tempfile::tempdir().expect("tempdir");

        let mut first = CliState::load(&path);
        let mut second = CliState::load(&path);
        first
            .record_agent(&path, "plan", project.path())
            .expect("first");
        second
            .record_agent(&path, "build", project.path())
            .expect("second");

        assert_eq!(
            CliState::load(&path).last_agent(project.path()),
            Some("build")
        );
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

    #[test]
    fn project_trust_updates_from_two_writers_keep_each_others_servers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let first_workspace = tempfile::tempdir().expect("first workspace");
        let second_workspace = tempfile::tempdir().expect("second workspace");
        let first_key = workspace_key(first_workspace.path());
        let second_key = workspace_key(second_workspace.path());

        CliState::record_mcp_project_trust(&path, &first_key, &[("docs".into(), "a".repeat(64))])
            .expect("first approval");
        CliState::record_mcp_project_trust(
            &path,
            &first_key,
            &[
                ("search".into(), "b".repeat(64)),
                ("docs".into(), "c".repeat(64)),
            ],
        )
        .expect("second writer approval");
        CliState::record_mcp_project_trust(
            &path,
            &second_key,
            &[("search".into(), "d".repeat(64))],
        )
        .expect("other workspace approval");

        let loaded = CliState::load(&path);
        let first_fingerprint = "c".repeat(64);
        let search_fingerprint = "b".repeat(64);
        let second_fingerprint = "d".repeat(64);
        assert_eq!(
            loaded.mcp_project_fingerprint(first_workspace.path(), "docs"),
            Some(first_fingerprint.as_str())
        );
        assert_eq!(
            loaded.mcp_project_fingerprint(first_workspace.path(), "search"),
            Some(search_fingerprint.as_str())
        );
        assert_eq!(
            loaded.mcp_project_fingerprint(second_workspace.path(), "search"),
            Some(second_fingerprint.as_str())
        );
    }

    #[test]
    fn concurrent_project_trust_writers_keep_each_others_servers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let workspace = tempfile::tempdir().expect("workspace");
        let workspace_key = workspace_key(workspace.path());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let writers =
            [("docs", "a".repeat(64)), ("search", "b".repeat(64))].map(|(name, fingerprint)| {
                let path = path.clone();
                let workspace_key = workspace_key.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    CliState::record_mcp_project_trust(
                        &path,
                        &workspace_key,
                        &[(name.to_string(), fingerprint)],
                    )
                    .expect("record approval");
                })
            });
        barrier.wait();
        for writer in writers {
            writer.join().expect("writer");
        }

        let loaded = CliState::load(&path);
        let docs_fingerprint = "a".repeat(64);
        let search_fingerprint = "b".repeat(64);
        assert_eq!(
            loaded.mcp_project_fingerprint(workspace.path(), "docs"),
            Some(docs_fingerprint.as_str())
        );
        assert_eq!(
            loaded.mcp_project_fingerprint(workspace.path(), "search"),
            Some(search_fingerprint.as_str())
        );
    }

    #[test]
    fn invalid_and_malformed_project_trust_entries_do_not_corrupt_other_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        let workspace = tempfile::tempdir().expect("workspace");
        let workspace_key = workspace_key(workspace.path());
        let valid = "a".repeat(64);
        std::fs::write(
            &path,
            format!(
                "recent_models = [\"saved\"]\n\n[mcp_project_trust.\"{workspace_key}\"]\ngood = {{ fingerprint = \"{valid}\", approved_at_unix = 7 }}\ninvalid_fingerprint = {{ fingerprint = \"{}\", approved_at_unix = 8 }}\nwrong_shape = 9\nwrong_time = {{ fingerprint = \"{}\", approved_at_unix = \"later\" }}\n",
                "A".repeat(64),
                "b".repeat(64),
            ),
        )
        .expect("write state");

        let loaded = CliState::load(&path);
        assert_eq!(loaded.recent_models, ["saved"]);
        let servers = &loaded.mcp_project_trust[&workspace_key];
        assert!(servers.contains_key("good"));
        assert!(!servers.contains_key("wrong_shape"));
        assert!(!servers.contains_key("wrong_time"));
        assert_eq!(
            loaded.mcp_project_fingerprint(workspace.path(), "good"),
            Some(valid.as_str())
        );
        assert_eq!(
            loaded.mcp_project_fingerprint(workspace.path(), "invalid_fingerprint"),
            None
        );
    }

    #[test]
    fn a_corrupt_state_file_approves_no_project_server() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.toml");
        std::fs::write(&path, "[mcp_project_trust\n").expect("write corrupt state");
        let loaded = CliState::load(&path);
        assert!(loaded.mcp_project_trust.is_empty());
    }
}
