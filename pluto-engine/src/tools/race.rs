//! Lets a test change the disk between two steps of a filesystem call.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// What a call is about to do with a path that it has checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moment {
    /// Look at the first missing name on the way to a new file.
    LookUp,
    /// Open a file.
    Open,
    /// Open a folder of a walk.
    Enter,
    /// Create the missing folders above a new file.
    CreateParents,
    /// Create the temporary file beside the target.
    Stage,
    /// Check the target for the last time.
    Commit,
    /// Rename over the target.
    Rename,
}

struct Change {
    moment: Moment,
    path: PathBuf,
    run: Box<dyn FnOnce() + Send>,
}

impl fmt::Debug for Change {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?} {}", self.moment, self.path.display())
    }
}

static CHANGES: Mutex<Vec<Change>> = Mutex::new(Vec::new());

/// Runs `run` once, when a call reaches `moment` for the canonical `path`.
pub(crate) fn at(moment: Moment, path: &Path, run: impl FnOnce() + Send + 'static) {
    let change = Change {
        moment,
        path: path.to_path_buf(),
        run: Box::new(run),
    };
    changes().push(change);
}

pub(crate) fn reached(moment: Moment, path: &Path) {
    let change = {
        let mut changes = changes();
        changes
            .iter()
            .position(|change| change.moment == moment && change.path == path)
            .map(|index| changes.remove(index))
    };
    if let Some(change) = change {
        (change.run)();
    }
}

/// Whether a change below `root` still waits for its moment, which means that
/// the test did not test it.
pub(crate) fn is_waiting(root: &Path) -> bool {
    changes().iter().any(|change| change.path.starts_with(root))
}

fn changes() -> std::sync::MutexGuard<'static, Vec<Change>> {
    CHANGES.lock().unwrap_or_else(PoisonError::into_inner)
}
