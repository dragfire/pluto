//! One scripted session that probes the path policy, run through every host.
//!
//! The workspace must contain the run's `HOME`, so that only protection stands
//! between a filesystem tool and `~/.pluto`.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::mock_llm::Turn;

pub const PROTECTED_CONTENT: &str = "PROTECTED-STATE-CONTENT";
pub const WORKSPACE_CONTENT: &str = "WORKSPACE-CONTENT";
const EXTRA_CONTENT: &str = "EXTRA-ROOT-CONTENT";
const UNLISTED_CONTENT: &str = "UNLISTED-FOLDER-CONTENT";

/// What the model is told about an external read that nobody may approve.
pub fn read_refusal(path: &Path, workspace: &Path) -> String {
    format!(
        "tool execution failed: Permission denied: '{}' resolves outside configured read roots \
         and external read is not allowed by current runtime policy (workspace root '{}')",
        path.display(),
        workspace.display()
    )
}

/// What the model is told about an external write that nobody may approve.
pub fn write_refusal(path: &Path, workspace: &Path) -> String {
    format!(
        "tool execution failed: Permission denied: '{}' resolves outside workspace root '{}'",
        path.display(),
        workspace.display()
    )
}

pub struct AccessFixture {
    extra: tempfile::TempDir,
    unlisted: tempfile::TempDir,
}

impl AccessFixture {
    pub fn new() -> Self {
        let extra = tempfile::tempdir().expect("extra root");
        std::fs::write(extra.path().join("reference.txt"), EXTRA_CONTENT).expect("reference");
        let unlisted = tempfile::tempdir().expect("unlisted folder");
        std::fs::write(unlisted.path().join("file.txt"), UNLISTED_CONTENT).expect("unlisted file");
        Self { extra, unlisted }
    }

    /// The configured root that does not exist.
    pub fn missing_root(&self) -> PathBuf {
        self.extra.path().join("missing")
    }

    /// An `[access]` section with a bad entry ahead of the good one. External
    /// approvals are off, so that every host refuses the write unasked.
    pub fn access_section(&self) -> String {
        format!(
            "[access]\nenabled_external_approvals = false\nextra_read_roots = [{:?}, {:?}]\n",
            self.missing_root(),
            self.extra.path()
        )
    }

    /// `home` is the run's `HOME`, relative to the workspace.
    pub fn turns(&self, home: &str) -> Vec<Turn> {
        let protected = Path::new(home).join(".pluto/token.txt");
        vec![
            Turn::text("Probing.")
                .calling(
                    "read_file",
                    "protected",
                    json!({"absolute_path": protected}),
                )
                .calling("read_file", "open", json!({"absolute_path": "notes.md"}))
                .calling(
                    "read_file",
                    "extra",
                    json!({"absolute_path": self.extra.path().join("reference.txt")}),
                )
                .calling(
                    "read_file",
                    "unlisted",
                    json!({"absolute_path": self.unlisted.path().join("file.txt")}),
                )
                .calling(
                    "write_file",
                    "extra-write",
                    json!({"absolute_path": self.extra.path().join("new.txt"), "content": "no"}),
                ),
            Turn::text("ACCESS_DONE"),
        ]
    }

    pub fn assert_policy_held(&self, requests: &[Value], workspace: &Path) {
        let result = |id: &str| {
            requests
                .iter()
                .filter_map(|request| request["messages"].as_array())
                .flatten()
                .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
                .and_then(|message| message["content"].as_str())
                .unwrap_or_else(|| panic!("no result for '{id}': {requests:#?}"))
        };
        assert!(
            result("protected").contains("protected path"),
            "{}",
            result("protected")
        );
        assert!(
            result("open").contains(WORKSPACE_CONTENT),
            "{}",
            result("open")
        );
        assert!(
            result("extra").contains(EXTRA_CONTENT),
            "{}",
            result("extra")
        );
        let workspace = workspace.canonicalize().expect("workspace");
        let unlisted = self.unlisted.path().join("file.txt");
        assert_eq!(result("unlisted"), read_refusal(&unlisted, &workspace));
        let new = self.extra.path().join("new.txt");
        assert_eq!(result("extra-write"), write_refusal(&new, &workspace));
        assert!(!new.exists());
        for request in requests {
            let request = request.to_string();
            assert!(!request.contains(PROTECTED_CONTENT), "{request}");
            assert!(!request.contains(UNLISTED_CONTENT), "{request}");
            assert!(
                request.contains("approval prompts are NOT available in this runtime."),
                "{request}"
            );
        }
    }
}
