//! Opening a file of a skill while the runtime runs. The directory is writable
//! by others after discovery, so everything is checked again here.

use std::fs::File;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use super::{SkillEntry, is_refused};
use crate::bounded_file::{self, ReadError};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SkillFileError {
    #[error("the path must be relative to the skill directory, without '..'")]
    NotRelative,
    #[error("the skill directory is no longer where it was at startup")]
    Moved,
    #[error("the path leads outside the skill directory")]
    OutsideRoot,
    #[error("the path resolves inside a protected path")]
    Protected,
    #[error("not a regular file")]
    NotRegularFile,
    #[error("could not be read: {0}")]
    Unreadable(ErrorKind),
}

impl From<ReadError> for SkillFileError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::NotRegularFile => Self::NotRegularFile,
            ReadError::Io(kind) => Self::Unreadable(kind),
        }
    }
}

impl SkillEntry {
    /// The regular file at `path` in this skill's directory, as it is now.
    /// Blocking.
    pub(crate) fn open_file(
        &self,
        path: &str,
        protected: &[PathBuf],
    ) -> Result<File, SkillFileError> {
        let path = Path::new(path);
        let relative = path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        if path.as_os_str().is_empty() || !relative {
            return Err(SkillFileError::NotRelative);
        }
        let canonical = |path: &Path| {
            std::fs::canonicalize(path).map_err(|error| SkillFileError::Unreadable(error.kind()))
        };
        if canonical(&self.root)? != self.root {
            return Err(SkillFileError::Moved);
        }
        let target = canonical(&self.root.join(path))?;
        let inside = target
            .strip_prefix(&self.root)
            .map_err(|_| SkillFileError::OutsideRoot)?;
        if is_refused(&target, protected, self.allowed.as_deref()) {
            return Err(SkillFileError::Protected);
        }
        // The skill directory itself has nothing below it to open.
        if inside.as_os_str().is_empty() {
            return Err(SkillFileError::NotRegularFile);
        }
        Ok(bounded_file::open_beneath(&self.root, inside)?)
    }
}
