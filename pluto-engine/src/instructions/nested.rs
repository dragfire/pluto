//! The `AGENTS.md` files below the roots, and their list in the system message.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use super::source::{self, Located};
use super::{InstructionFailure, InstructionFailureKind, InstructionRoots, escape_path};
use crate::config::InstructionsConfig;

const HEADING: &str = "Nested AGENTS.md files are not included above. One is attached to a tool result when a file in its directory or below is read or edited. Before creating files there, read it with read_file.";
/// Held back from the path lines for the lines that say what was left out.
const SUMMARY_RESERVE_BYTES: usize = 256;
const SKIPPED_DIRECTORIES: [&str; 3] = [".git", "node_modules", "target"];

pub(super) fn manifest(
    roots: &InstructionRoots,
    limits: &InstructionsConfig,
    seen: &mut HashSet<PathBuf>,
    failures: &mut Vec<InstructionFailure>,
) -> (Vec<PathBuf>, Option<String>) {
    let (directories, stopped) = search(roots, limits.max_walk_entries);
    let mut paths = Vec::new();
    for directory in &directories {
        match source::locate(directory, &roots.protected) {
            Located::Absent => {}
            Located::Invalid { path, kind } => failures.push(InstructionFailure { path, kind }),
            Located::Found { path, target } => {
                if !seen.insert(target.clone()) {
                    continue;
                }
                if target.is_file() {
                    paths.push(path);
                } else {
                    let kind = InstructionFailureKind::NotRegularFile;
                    failures.push(InstructionFailure { path, kind });
                }
            }
        }
    }
    let manifest = (!paths.is_empty() || stopped).then(|| format_manifest(&paths, stopped, limits));
    (paths, manifest)
}

/// Directories below the roots that hold an `AGENTS.md`, and whether the entry
/// limit cut the search short.
fn search(roots: &InstructionRoots, max_entries: usize) -> (BTreeSet<PathBuf>, bool) {
    let mut directories = BTreeSet::new();
    let mut visited = 0;
    let walked = std::iter::once(&roots.workspace)
        .chain(&roots.extra_roots)
        .filter(|root| !is_within(root, &roots.protected));
    for root in walked {
        let protected = roots.protected.clone();
        let caches = roots.caches.clone();
        let mut builder = WalkBuilder::new(root);
        // The user's global gitignore is ambient state the host did not supply.
        builder.git_global(false);
        builder.sort_by_file_path(Path::cmp);
        builder.filter_entry(move |entry| {
            let skipped = entry.file_type().is_some_and(|kind| kind.is_dir())
                && SKIPPED_DIRECTORIES
                    .iter()
                    .any(|name| entry.file_name() == *name);
            !skipped
                && !is_within(entry.path(), &protected)
                && !caches.iter().any(|cache| entry.path() == cache)
        });
        for result in builder.build() {
            let entry = match result {
                Ok(entry) => entry,
                Err(error) => {
                    // The error's text can quote an ignore file.
                    let kind = error.io_error().map(std::io::Error::kind);
                    tracing::warn!(root = %root.display(), ?kind, "skipped an entry while searching for nested AGENTS.md");
                    continue;
                }
            };
            if entry.depth() == 0 {
                continue;
            }
            if visited == max_entries {
                return (directories, true);
            }
            visited += 1;
            if entry.depth() > 1
                && entry.file_name() == source::FILE_NAME
                && !entry.file_type().is_some_and(|kind| kind.is_dir())
                && let Some(directory) = entry.path().parent()
            {
                directories.insert(directory.to_path_buf());
            }
        }
    }
    (directories, false)
}

fn is_within(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

fn format_manifest(paths: &[PathBuf], stopped: bool, limits: &InstructionsConfig) -> String {
    let budget = limits
        .max_manifest_bytes
        .saturating_sub(SUMMARY_RESERVE_BYTES);
    let mut manifest = HEADING.to_string();
    let mut listed = 0;
    for path in paths.iter().take(limits.max_nested_files) {
        let line = format!("\n- {}", escape_path(path));
        if manifest.len() + line.len() > budget {
            break;
        }
        manifest.push_str(&line);
        listed += 1;
    }
    let omitted = paths.len() - listed;
    if omitted > 0 {
        manifest.push_str(&format!("\nNested AGENTS.md files not listed: {omitted}."));
    }
    if stopped {
        manifest.push_str(&format!(
            "\nThe search stopped after {} entries, so there may be other nested AGENTS.md files.",
            limits.max_walk_entries
        ));
    }
    manifest
}
