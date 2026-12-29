//! Finding and reading one directory's `AGENTS.md`.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use super::InstructionFailureKind;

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
    } else if protected.iter().any(|root| target.starts_with(root)) {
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
    let unreadable = |error: std::io::Error| InstructionFailureKind::Unreadable(error.kind());
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(target).map_err(unreadable)?;
    if !file.metadata().map_err(unreadable)?.is_file() {
        return Err(InstructionFailureKind::NotRegularFile);
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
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
