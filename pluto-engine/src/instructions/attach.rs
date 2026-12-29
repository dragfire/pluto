//! Nested `AGENTS.md` files, appended to the result of a call that worked on a
//! file they govern.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use super::source::{self, Located};
use super::{InstructionScope, escape_path, format_block};
use crate::tools::TouchedFile;

const NOTE: &str = "Pluto attached the nested repository instructions below; the system message's rules for <repo_instructions> apply.";

/// The nested files a session may attach: exactly those the startup search
/// found.
#[derive(Debug, Clone, Default)]
pub(crate) struct NestedInstructions {
    files: Vec<PathBuf>,
    protected: Vec<PathBuf>,
    max_bytes: usize,
}

/// Which files one history already carries, by the call whose result carries
/// each. One per runner.
#[derive(Debug, Clone, Default)]
pub(crate) struct Deliveries(Arc<Mutex<HashMap<PathBuf, String>>>);

impl Deliveries {
    /// The result of `call_id` has left the history.
    pub(crate) fn release(&self, call_id: &str) {
        self.records().retain(|_, holder| holder != call_id);
    }

    fn claim(&self, path: &Path, call_id: &str) -> bool {
        let mut records = self.records();
        if records.contains_key(path) {
            return false;
        }
        records.insert(path.to_path_buf(), call_id.to_string());
        true
    }

    fn records(&self) -> MutexGuard<'_, HashMap<PathBuf, String>> {
        self.0.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("instruction delivery lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }
}

/// Files held for one result. Dropping it uncommitted releases them, so a
/// result that is cancelled or cannot be saved delivers nothing.
#[derive(Debug)]
#[must_use]
pub(crate) struct Claim {
    deliveries: Deliveries,
    paths: Vec<PathBuf>,
}

impl Claim {
    pub(crate) fn commit(mut self) {
        self.paths.clear();
    }

    fn take(&mut self, path: &Path, call_id: &str) -> bool {
        let taken = self.deliveries.claim(path, call_id);
        if taken {
            self.paths.push(path.to_path_buf());
        }
        taken
    }

    fn give_back(&mut self, path: &Path) {
        self.deliveries.records().remove(path);
        self.paths.retain(|held| held != path);
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.paths.is_empty() {
            return;
        }
        let mut records = self.deliveries.records();
        for path in &self.paths {
            records.remove(path);
        }
    }
}

#[derive(Debug)]
pub(crate) struct Attachment {
    /// Absent when the result only has to be recorded as showing a file.
    pub(crate) text: Option<String>,
    /// To commit once the result is saved.
    pub(crate) claim: Claim,
}

impl NestedInstructions {
    pub(super) fn new(files: Vec<PathBuf>, protected: Vec<PathBuf>, max_bytes: usize) -> Self {
        Self {
            files,
            protected,
            max_bytes,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// What the result of `call_id` should carry for the files it touched.
    /// Blocking.
    pub(crate) fn attach(
        &self,
        touched: &[TouchedFile],
        call_id: &str,
        deliveries: &Deliveries,
    ) -> Option<Attachment> {
        let mut claim = Claim {
            deliveries: deliveries.clone(),
            paths: Vec::new(),
        };
        // Before anything is attached, so a call never repeats what it shows.
        for file in touched.iter().filter(|file| file.shown_whole) {
            for path in self
                .files
                .iter()
                .filter(|path| is_same_file(path, &file.path))
            {
                claim.take(path, call_id);
            }
        }
        // Keyed by directory, whose order puts outer before inner.
        let governing: BTreeSet<(&Path, &Path)> = self
            .files
            .iter()
            .filter_map(|path| Some((path.parent()?, path.as_path())))
            .filter(|(directory, _)| touched.iter().any(|f| f.path.starts_with(directory)))
            .collect();

        let mut sections = Vec::new();
        let mut attached_bytes = 0usize;
        for (directory, path) in governing {
            if !claim.take(path, call_id) {
                continue;
            }
            match self.block(directory) {
                Block::Text(block) => match attached_bytes.checked_add(block.len()) {
                    Some(total) if total <= self.max_bytes => {
                        attached_bytes = total;
                        sections.push(block);
                    }
                    Some(_) | None => {
                        claim.give_back(path);
                        sections.push(too_large(path));
                    }
                },
                Block::TooLarge => {
                    claim.give_back(path);
                    sections.push(too_large(path));
                }
                Block::Empty => claim.give_back(path),
                Block::Unusable(reason) => {
                    tracing::warn!(path = %path.display(), %reason, "could not attach nested instructions");
                    sections.push(format!(
                        "{} also governs this file but could not be attached: {reason}.",
                        escape_path(path)
                    ));
                }
            }
        }
        if sections.is_empty() && claim.paths.is_empty() {
            return None;
        }
        let text = (!sections.is_empty()).then(|| {
            sections.insert(0, NOTE.to_string());
            sections.join("\n")
        });
        Some(Attachment { text, claim })
    }

    fn block(&self, directory: &Path) -> Block {
        let (path, target) = match source::locate(directory, &self.protected) {
            Located::Absent => return Block::Unusable("it no longer exists".to_string()),
            Located::Invalid { kind, .. } => return Block::Unusable(kind.to_string()),
            Located::Found { path, target } => (path, target),
        };
        match source::read(&target, self.max_bytes) {
            Err(kind) => Block::Unusable(kind.to_string()),
            Ok(contents) if contents.cut => Block::TooLarge,
            Ok(contents) if contents.text.trim().is_empty() => Block::Empty,
            Ok(contents) => Block::Text(format_block(&path, InstructionScope::Nested, &contents)),
        }
    }
}

enum Block {
    Text(String),
    TooLarge,
    Empty,
    Unusable(String),
}

fn too_large(path: &Path) -> String {
    format!(
        "{} also governs this file but is too large to attach. Read it with read_file.",
        escape_path(path)
    )
}

/// Whether `shown`, a canonical path, is what `path` resolves to.
fn is_same_file(path: &Path, shown: &Path) -> bool {
    path == shown || std::fs::canonicalize(path).is_ok_and(|target| target == shown)
}
