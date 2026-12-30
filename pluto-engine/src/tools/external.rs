//! What a filesystem call would touch beyond the paths it may already use.
//!
//! A request names files and gives no access to them. Access is the
//! [`ExecutionGrant`](super::ExecutionGrant) the runner makes by moving the
//! request the user approved into it.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use super::{ApprovalReason, ExecutionContext, ExecutionRequirement, Result};
use crate::access::ExternalAccessMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalOperation {
    Read,
    Write,
}

impl From<ExternalOperation> for ApprovalReason {
    fn from(operation: ExternalOperation) -> Self {
        match operation {
            ExternalOperation::Read => Self::ExternalFileRead,
            ExternalOperation::Write => Self::ExternalFileWrite,
        }
    }
}

/// How a tool uses the paths it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathAccess {
    Read,
    /// Writes a file that must already exist.
    Edit,
    /// Writes a file, creating it if needed.
    Write,
}

impl From<PathAccess> for ExternalOperation {
    fn from(access: PathAccess) -> Self {
        match access {
            PathAccess::Read => Self::Read,
            PathAccess::Edit | PathAccess::Write => Self::Write,
        }
    }
}

/// Which argument of a call holds a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathArgument {
    Named(&'static str),
    /// The `absolute_path` of this entry of `files`.
    InFiles(usize),
}

impl fmt::Display for PathArgument {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named(name) => formatter.write_str(name),
            Self::InFiles(index) => write!(formatter, "files[{index}].absolute_path"),
        }
    }
}

/// Where a path leads once every link in it is followed.
///
/// Holds plain paths, not a [`TargetPath`](super::TargetPath): the file workers
/// accept only the latter, so a request cannot be passed to one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalTarget {
    Existing(PathBuf),
    /// Nothing is there yet. If `parent` is missing too, it is the canonical
    /// nearest existing directory followed by the missing names.
    New {
        parent: PathBuf,
        file_name: OsString,
    },
}

impl CanonicalTarget {
    pub fn to_path_buf(&self) -> PathBuf {
        match self {
            Self::Existing(path) => path.clone(),
            Self::New { parent, file_name } => parent.join(file_name),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExternalTarget {
    argument: PathArgument,
    raw: String,
    canonical: CanonicalTarget,
}

impl ExternalTarget {
    pub fn argument(&self) -> PathArgument {
        self.argument
    }

    /// The argument as the model wrote it.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn canonical(&self) -> &CanonicalTarget {
        &self.canonical
    }
}

/// Every external path of one call, in argument order.
///
/// Paths the call may use without approval are not listed. In a mixed call,
/// [`ExternalTarget::argument`] tells which paths are. Two requests are equal
/// only if they name the same operation and the same targets for the same
/// arguments in the same order.
///
/// Not `Clone`: the request the user was asked about moves into the grant.
#[derive(Debug, PartialEq, Eq)]
pub struct ExternalFilesystemRequest {
    operation: ExternalOperation,
    /// Never empty.
    targets: Vec<ExternalTarget>,
}

impl ExternalFilesystemRequest {
    pub fn operation(&self) -> ExternalOperation {
        self.operation
    }

    pub fn targets(&self) -> &[ExternalTarget] {
        &self.targets
    }

    pub fn approval_reason(&self) -> ApprovalReason {
        self.operation.into()
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        operation: ExternalOperation,
        targets: Vec<(PathArgument, &str, CanonicalTarget)>,
    ) -> Self {
        let targets = targets
            .into_iter()
            .map(|(argument, raw, canonical)| ExternalTarget {
                argument,
                raw: raw.to_string(),
                canonical,
            })
            .collect();
        Self { operation, targets }
    }
}

/// What a filesystem call needs before it may use `paths`.
///
/// Where nobody can be asked, this costs nothing: `paths` is not called, and
/// the tool itself refuses external paths. Otherwise each path is resolved
/// once, and an external one takes a few more metadata lookups per component
/// to rule out protected directories. No file is opened and nothing is created.
pub(crate) fn external_requirement(
    ctx: &ExecutionContext,
    access: PathAccess,
    paths: impl FnOnce() -> Result<Vec<(PathArgument, String)>>,
) -> Result<ExecutionRequirement> {
    match ctx.external_access() {
        ExternalAccessMode::RejectOutsideConfiguredRoots => {
            return Ok(ExecutionRequirement::Sandboxed);
        }
        ExternalAccessMode::ScopedApprovalInteractive => {}
    }
    let mut targets = Vec::new();
    for (argument, raw) in paths()? {
        if let Some(canonical) = ctx.resolve_external(access, &raw)? {
            targets.push(ExternalTarget {
                argument,
                raw,
                canonical,
            });
        }
    }
    if targets.is_empty() {
        return Ok(ExecutionRequirement::Sandboxed);
    }
    Ok(ExecutionRequirement::ExternalFilesystem(
        ExternalFilesystemRequest {
            operation: access.into(),
            targets,
        },
    ))
}
