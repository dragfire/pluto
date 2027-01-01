//! The files one call may reach, taken from its grant.
//!
//! The file workers accept a [`ReadTarget`], or a [`TargetPath`] with its
//! [`TargetBoundary`]. For a path outside the workspace and the configured
//! roots, only [`FileAuthority`] makes them, and only from a target that the
//! grant holds.
//!
//! What a check found and what is then opened are the same file: an external
//! path is walked through open directories without following a link, and the
//! opened file is compared with the one that was looked up.

use std::fs::{File, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use tempfile::NamedTempFile;

use super::context::{TargetBoundary, TargetPath};
use super::external::{
    Anchor, CanonicalTarget, ExternalFilesystemRequest, ExternalOperation, ExternalTarget,
    PathArgument,
};
#[cfg(test)]
use super::race;
use super::walk::{Walk, WalkOptions, Withheld};
use super::{ExecutionContext, TouchedFile};
use crate::access::lies_in_any;
use crate::bounded_file::ReadError;
use crate::pinned::{self, EntryKind, FileIdentity, PinnedDir};

/// What a filesystem call may do beyond its configured roots.
#[derive(Debug, Default)]
pub(crate) struct FileAuthority {
    external: Option<ExternalFilesystemRequest>,
}

impl FileAuthority {
    /// Only for the request in a grant.
    pub(super) fn external(request: ExternalFilesystemRequest) -> Self {
        Self {
            external: Some(request),
        }
    }

    pub(crate) fn read_target(
        &self,
        ctx: &ExecutionContext,
        argument: PathArgument,
        raw: &str,
    ) -> Result<ReadTarget> {
        let Some(target) = self.granted(ExternalOperation::Read, argument, raw) else {
            return ReadTarget::configured(ctx, raw);
        };
        Ok(ReadTarget {
            canonical: target.canonical().to_path_buf(),
            reach: ReadReach::External {
                file: target.anchor().identity,
                protected_roots: ctx.protected_roots().to_vec(),
                credentials: ctx.credentials().to_vec(),
            },
        })
    }

    pub(crate) fn write_target(
        &self,
        ctx: &ExecutionContext,
        argument: PathArgument,
        raw: &str,
    ) -> Result<(TargetPath, TargetBoundary)> {
        let Some(target) = self.granted(ExternalOperation::Write, argument, raw) else {
            return ctx.resolve_authorized_write_target(raw);
        };
        let file = ApprovedFile::new(target, ctx.protected_roots());
        Ok((TargetPath::from(&file), TargetBoundary::ExternalFile(file)))
    }

    /// The target granted for exactly this argument. Any other path is held to
    /// the configured roots.
    fn granted(
        &self,
        operation: ExternalOperation,
        argument: PathArgument,
        raw: &str,
    ) -> Option<&ExternalTarget> {
        self.external
            .as_ref()
            .filter(|request| request.operation() == operation)?
            .targets()
            .iter()
            .find(|target| target.argument() == argument && target.raw() == raw)
    }
}

/// A file or folder one call may read.
#[derive(Debug)]
pub(crate) struct ReadTarget {
    canonical: PathBuf,
    reach: ReadReach,
}

#[derive(Debug)]
enum ReadReach {
    Configured {
        protected_roots: Vec<PathBuf>,
    },
    External {
        file: FileIdentity,
        protected_roots: Vec<PathBuf>,
        credentials: Vec<PathBuf>,
    },
}

impl ReadTarget {
    /// `raw` in the workspace or a configured read root. Anything else fails.
    pub(crate) fn configured(ctx: &ExecutionContext, raw: &str) -> Result<Self> {
        Ok(Self {
            canonical: ctx.resolve_configured_read_target(raw)?,
            reach: ReadReach::Configured {
                protected_roots: ctx.protected_roots().to_vec(),
            },
        })
    }

    /// A folder chosen by a benchmark, not by a model.
    pub(super) fn for_benchmark(root: PathBuf) -> Self {
        Self {
            canonical: root,
            reach: ReadReach::Configured {
                protected_roots: Vec::new(),
            },
        }
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.canonical
    }

    /// What the result says it read. An external file is left out, so that no
    /// instruction file outside the workspace is attached for it.
    pub(crate) fn touched(&self, shown_whole: bool) -> Vec<TouchedFile> {
        match self.reach {
            ReadReach::Configured { .. } => vec![TouchedFile {
                path: self.canonical.clone(),
                shown_whole,
            }],
            ReadReach::External { .. } => Vec::new(),
        }
    }

    /// The file, or `None` if it is not a regular one.
    pub(crate) fn open(&self) -> Result<Option<(File, Metadata)>> {
        let path = &self.canonical;
        match &self.reach {
            ReadReach::Configured { .. } => {
                let metadata = std::fs::metadata(path)?;
                if !metadata.is_file() {
                    return Ok(None);
                }
                let file = File::open(path).with_context(|| unreadable(path))?;
                Ok(Some((file, metadata)))
            }
            ReadReach::External { file, .. } => {
                #[cfg(test)]
                race::reached(race::Moment::Open, path);
                open_expected(pinned::open_file(path), *file, path)
            }
        }
    }

    pub(crate) fn is_dir(&self) -> bool {
        match &self.reach {
            ReadReach::Configured { .. } => self.canonical.is_dir(),
            ReadReach::External { .. } => PinnedDir::open(&self.canonical).is_ok(),
        }
    }

    /// Whether a walk may have to say that it left something out.
    pub(crate) fn may_leave_out(&self) -> bool {
        match self.reach {
            ReadReach::Configured { .. } => false,
            ReadReach::External { .. } => true,
        }
    }

    /// Everything below the folder, or the file itself.
    pub(crate) fn walk(&self, options: WalkOptions) -> Result<Walk> {
        match &self.reach {
            ReadReach::Configured { protected_roots } => {
                Ok(Walk::configured(&self.canonical, options, protected_roots))
            }
            ReadReach::External {
                file,
                protected_roots,
                credentials,
            } => {
                // Approval of a credential store by its own name covers it.
                let credentials = credentials
                    .iter()
                    .filter(|store| !lies_in_any(&self.canonical, &[store]));
                let withheld = Withheld::new(protected_roots.iter().chain(credentials));
                #[cfg(test)]
                race::reached(race::Moment::Open, &self.canonical);
                Walk::external(&self.canonical, *file, options, withheld)
            }
        }
    }
}

/// `opened` if it is the file that was looked up, or `None` if that is not a
/// regular file.
pub(super) fn open_expected(
    opened: Result<File, ReadError>,
    expected: FileIdentity,
    path: &Path,
) -> Result<Option<(File, Metadata)>> {
    let file = match opened {
        Ok(file) => file,
        Err(ReadError::NotRegularFile) => return Ok(None),
        Err(ReadError::Io(kind)) => {
            return Err(std::io::Error::from(kind)).with_context(|| unreadable(path));
        }
    };
    let metadata = file.metadata()?;
    ensure!(FileIdentity::of(&metadata)? == expected, replaced(path));
    Ok(Some((file, metadata)))
}

fn unreadable(path: &Path) -> String {
    format!("Failed to read file {}", path.display())
}

pub(super) fn replaced(path: &Path) -> String {
    format!(
        "Permission denied: '{}' was replaced by something else after it was checked. Issue the \
         call again to ask for approval",
        path.display()
    )
}

/// One external file that the user approved for writing by one call.
///
/// Made only from the target in a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedFile {
    path: PathBuf,
    /// The file to replace, or for a new one the nearest directory above it
    /// that existed when it was approved.
    anchor: Anchor,
    is_new: bool,
    protected_roots: Vec<PathBuf>,
}

impl ApprovedFile {
    fn new(target: &ExternalTarget, protected_roots: &[PathBuf]) -> Self {
        Self {
            path: target.canonical().to_path_buf(),
            anchor: target.anchor().clone(),
            is_new: match target.canonical() {
                CanonicalTarget::Existing(_) => false,
                CanonicalTarget::New { .. } => true,
            },
            protected_roots: protected_roots.to_vec(),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the user was told that nothing is there yet.
    pub(super) fn is_new(&self) -> bool {
        self.is_new
    }

    /// The file to replace, or `None` if it is not a regular one.
    pub(super) fn open(&self) -> Result<Option<(File, Metadata)>> {
        ensure!(!self.is_new, replaced(&self.path));
        #[cfg(test)]
        race::reached(race::Moment::Open, &self.path);
        let opened = pinned::open_file(&self.path);
        open_expected(opened, self.anchor.identity, &self.path)
    }

    /// Checks that `target` is the approved file and that the approval still
    /// describes what is there. The directory of the file comes back open.
    pub(super) fn revalidate(&self, target: &Path) -> Result<PinnedDir> {
        ensure!(
            target == self.path,
            "Permission denied: '{}' is not the file that was approved",
            target.display()
        );
        ensure!(
            !lies_in_any(&self.path, &self.protected_roots),
            "Permission denied: '{}' is inside a protected path",
            self.path.display()
        );
        let (parent, name) = pinned::split(&self.path)?;
        let directory = if self.is_new {
            let anchor = self.open_anchor()?;
            self.names_to(parent)?
                .try_fold(anchor, |directory, name| directory.subdir(name.as_os_str()))
        } else {
            PinnedDir::open(parent)
        }
        .with_context(|| format!("unable to resolve target parent {}", parent.display()))?;
        match directory.stat(name) {
            Ok(found) => ensure!(
                !self.is_new && found.id == self.anchor.identity.id(),
                replaced(&self.path)
            ),
            Err(error) if error.kind() == ErrorKind::NotFound && self.is_new => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("unable to look at the target {}", self.path.display())
                });
            }
        }
        Ok(directory)
    }

    /// Creates the directories missing between the approved anchor and the
    /// file, never through a link.
    pub(super) fn create_parent_dirs(&self) -> Result<()> {
        if !self.is_new {
            return Ok(());
        }
        let (parent, _) = pinned::split(&self.path)?;
        #[cfg(test)]
        race::reached(race::Moment::CreateParents, &self.path);
        let mut directory = self.open_anchor()?;
        for name in self.names_to(parent)? {
            let name = name.as_os_str();
            let failed = || format!("unable to create directory {}", parent.display());
            match directory.create_subdir(name) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).with_context(failed),
            }
            directory = directory.subdir(name).with_context(failed)?;
        }
        Ok(())
    }

    /// An empty temporary file in the directory of the file, created through the
    /// open directory so that a swapped path receives nothing.
    pub(super) fn create_staged(&self) -> Result<NamedTempFile> {
        let directory = self.revalidate(&self.path)?;
        let (parent, _) = pinned::split(&self.path)?;
        #[cfg(test)]
        race::reached(race::Moment::Stage, &self.path);
        tempfile::Builder::new()
            .make_in(parent, |path| directory.create_file(pinned::split(path)?.1))
            .with_context(|| format!("unable to write in {}", parent.display()))
    }

    /// Moves `staged` to the file's name in the directory it was checked in,
    /// which comes back so that the caller can make the rename durable.
    pub(super) fn persist(&self, staged: NamedTempFile) -> Result<PinnedDir> {
        let directory = self.revalidate(&self.path)?;
        self.staged_in(&directory, &staged)?;
        let (_, from) = pinned::split(staged.path())?;
        let (_, to) = pinned::split(&self.path)?;
        #[cfg(test)]
        race::reached(race::Moment::Rename, &self.path);
        if self.is_new {
            directory.rename_new(from, to)
        } else {
            directory.replace(from, to)
        }
        .with_context(|| format!("unable to write {}", self.path.display()))?;
        // The temporary name is gone, so there is nothing left to delete.
        if let Err(error) = staged.into_temp_path().keep() {
            tracing::warn!(%error, "could not release the name of a staged file");
        }
        Ok(directory)
    }

    fn staged_in(&self, directory: &PinnedDir, staged: &NamedTempFile) -> Result<()> {
        let (_, name) = pinned::split(staged.path())?;
        let written = FileIdentity::of(&staged.as_file().metadata()?)?.id();
        ensure!(
            directory
                .stat(name)
                .is_ok_and(|found| found.kind == EntryKind::File && found.id == written),
            replaced(&self.path)
        );
        Ok(())
    }

    fn open_anchor(&self) -> Result<PinnedDir> {
        let directory = PinnedDir::open(&self.anchor.path).with_context(|| {
            format!(
                "unable to resolve target parent {}",
                self.anchor.path.display()
            )
        })?;
        ensure!(
            directory.identity()? == self.anchor.identity,
            replaced(&self.anchor.path)
        );
        Ok(directory)
    }

    /// The names from the anchor down to `parent`.
    fn names_to<'a>(&self, parent: &'a Path) -> Result<std::path::Components<'a>> {
        Ok(parent.strip_prefix(&self.anchor.path)?.components())
    }
}
