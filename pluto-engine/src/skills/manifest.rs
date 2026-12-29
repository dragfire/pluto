//! The list of files a skill ships beside its `SKILL.md`.

use std::fs::DirEntry;
use std::path::{Path, PathBuf};

use super::{MAX_MANIFEST_BYTES, MAX_MANIFEST_FILES, MAX_MANIFEST_WALK_ENTRIES};

/// Held back from the path lines for the lines that say what was left out.
const SUMMARY_RESERVE_BYTES: usize = 160;

/// Regular files below the canonical `root`, one relative path a line, in path
/// order. Links are neither followed nor listed.
pub(super) fn build(root: &Path, refused: impl Fn(&Path) -> bool) -> String {
    let mut files = Vec::new();
    let mut visited = 0;
    let mut stopped = false;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = %directory.display(), kind = ?error.kind(), "leaving a directory out of a skill's file list");
                continue;
            }
        };
        let remaining = MAX_MANIFEST_WALK_ENTRIES - visited;
        let mut entries: Vec<DirEntry> =
            entries.filter_map(Result::ok).take(remaining + 1).collect();
        if entries.len() > remaining {
            entries.truncate(remaining);
            stopped = true;
        }
        visited += entries.len();
        entries.sort_by_key(DirEntry::file_name);
        let mut below = Vec::new();
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            if kind.is_dir() {
                if !refused(&path) {
                    below.push(path);
                }
            } else if kind.is_file()
                && path != root.join(super::load::FILE_NAME)
                && let Ok(relative) = path.strip_prefix(root)
            {
                files.push(relative.to_path_buf());
            }
        }
        pending.extend(below.into_iter().rev());
    }
    files.sort();
    format(&files, stopped)
}

fn format(files: &[PathBuf], stopped: bool) -> String {
    let mut lines = String::new();
    let mut listed = 0;
    // A name that is not text, or would break the line, cannot be asked for.
    let printable = files
        .iter()
        .filter_map(|file| file.to_str())
        .filter(|file| !file.contains(char::is_control));
    for file in printable.take(MAX_MANIFEST_FILES) {
        if lines.len() + file.len() + 1 > MAX_MANIFEST_BYTES - SUMMARY_RESERVE_BYTES {
            break;
        }
        lines.push_str(file);
        lines.push('\n');
        listed += 1;
    }
    let omitted = files.len() - listed;
    if omitted > 0 {
        lines.push_str(&format!("... {omitted} more files omitted\n"));
    }
    if stopped {
        lines.push_str(&format!(
            "... the search stopped after {MAX_MANIFEST_WALK_ENTRIES} entries\n"
        ));
    }
    lines.truncate(lines.trim_end_matches('\n').len());
    lines
}
