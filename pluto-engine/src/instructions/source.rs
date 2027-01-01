//! Finding and reading one directory's `AGENTS.md`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::InstructionFailureKind;
use crate::access::lies_in_any;
use crate::bounded_file::{self, ReadError};

pub(super) const FILE_NAME: &str = "AGENTS.md";

pub(super) enum Located {
    Absent,
    Invalid {
        path: PathBuf,
        kind: InstructionFailureKind,
    },
    Found {
        /// The `AGENTS.md` path itself, which names the directory it governs.
        path: PathBuf,
        /// The canonical file to open.
        target: PathBuf,
    },
}

/// `directory` and `protected` must be canonical.
pub(super) fn locate(directory: &Path, protected: &[PathBuf]) -> Located {
    let path = directory.join(FILE_NAME);
    let resolved = match path.symlink_metadata() {
        Ok(_) => std::fs::canonicalize(&path),
        Err(error) if error.kind() == ErrorKind::NotFound => return Located::Absent,
        Err(error) => Err(error),
    };
    let target = match resolved {
        Ok(target) => target,
        Err(error) => {
            let kind = InstructionFailureKind::Unreadable(error.kind());
            return Located::Invalid { path, kind };
        }
    };
    let kind = if !target.starts_with(directory) {
        InstructionFailureKind::OutsideRoot
    } else if lies_in_any(&target, protected) {
        InstructionFailureKind::Protected
    } else {
        return Located::Found { path, target };
    };
    Located::Invalid { path, kind }
}

pub(super) struct Contents {
    pub(super) text: String,
    /// The file is longer than the limit and `text` is only its beginning.
    pub(super) cut: bool,
}

/// Reads at most one byte past `max_bytes`. A FIFO or device is refused without
/// waiting on it.
pub(super) fn read(target: &Path, max_bytes: usize) -> Result<Contents, InstructionFailureKind> {
    let mut bytes = bounded_file::read_prefix(target, max_bytes).map_err(|error| match error {
        ReadError::NotRegularFile => InstructionFailureKind::NotRegularFile,
        ReadError::Io(kind) => InstructionFailureKind::Unreadable(kind),
    })?;
    let cut = bytes.len() > max_bytes;
    if cut {
        bytes.truncate(max_bytes);
        if let Some(newline) = bytes.iter().rposition(|byte| *byte == b'\n') {
            bytes.truncate(newline + 1);
        }
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        // No length means the bytes end inside a character, which only the
        // limit can excuse.
        Err(error) if cut && error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).map_err(|_| InstructionFailureKind::NotUtf8)?
        }
        Err(_) => return Err(InstructionFailureKind::NotUtf8),
    };
    Ok(Contents { text, cut })
}
