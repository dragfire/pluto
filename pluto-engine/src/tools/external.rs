//! What a filesystem call would touch beyond the paths it may already use.
//!
//! A request names files and gives no access to them. Access is the
//! [`ExecutionGrant`](super::ExecutionGrant) the runner makes by moving the
//! request the user approved into it, or a session read scope the user allowed.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use super::{ApprovalReason, ExecutionContext, ExecutionRequirement, Result};
use crate::access::ExternalAccessMode;
use crate::pinned::{EntryKind, FileIdentity};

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
    ReadFile,
    /// Reads a folder and everything below it, or one file.
    ReadTree,
    /// Changes part of a file that must already exist.
    Edit,
    /// Works out an edit and leaves the file as it is.
    PreviewEdit,
    /// Writes a file that must not exist yet.
    Create,
    /// Writes a whole file, creating it if needed.
    Overwrite,
    /// Adds to the end of a file.
    Append,
}

impl PathAccess {
    /// Whether the path may lead to something that is not there yet.
    pub(super) fn allows_missing(self) -> bool {
        match self {
            Self::Create | Self::Overwrite | Self::Append => true,
            Self::ReadFile | Self::ReadTree | Self::Edit | Self::PreviewEdit => false,
        }
    }
}

impl From<PathAccess> for ExternalOperation {
    fn from(access: PathAccess) -> Self {
        match access {
            PathAccess::ReadFile | PathAccess::ReadTree => Self::Read,
            PathAccess::Edit
            | PathAccess::PreviewEdit
            | PathAccess::Create
            | PathAccess::Overwrite
            | PathAccess::Append => Self::Write,
        }
    }
}

/// What a call does with the external files it names, as the user is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalAction {
    ReadFile,
    /// Reads a folder and everything below it.
    ReadFolder,
    Create,
    Replace,
    Append,
    Edit,
    /// Reads a file to work out an edit, and changes nothing.
    PreviewEdit,
}

impl From<ExternalAction> for ExternalOperation {
    fn from(action: ExternalAction) -> Self {
        match action {
            ExternalAction::ReadFile | ExternalAction::ReadFolder => Self::Read,
            ExternalAction::Create
            | ExternalAction::Replace
            | ExternalAction::Append
            | ExternalAction::Edit
            | ExternalAction::PreviewEdit => Self::Write,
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

/// The nearest thing that existed on the way to a target when it was looked up:
/// the target itself, or the directory above everything that is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Anchor {
    pub(super) path: PathBuf,
    pub(super) identity: FileIdentity,
    pub(super) kind: EntryKind,
}

/// One external path, looked up.
#[derive(Debug)]
pub(super) struct ExternalPath {
    pub(super) canonical: CanonicalTarget,
    pub(super) anchor: Anchor,
    /// The path is a credential store or lies in one.
    pub(super) credential: bool,
    pub(super) scope: Option<ExternalReadGrant>,
}

#[derive(Debug)]
pub struct ExternalTarget {
    argument: PathArgument,
    raw: String,
    canonical: CanonicalTarget,
    anchor: Anchor,
    credential: bool,
}

/// Equal if approval of one is approval of the other: the same argument leads
/// to the same path, and what exists there is the same file or folder.
///
/// For a path where nothing exists yet the anchors may differ, because another
/// approved call can create a missing folder in between. The write itself
/// checks the approved anchor.
impl PartialEq for ExternalTarget {
    fn eq(&self, other: &Self) -> bool {
        let same_file = match self.canonical {
            CanonicalTarget::Existing(_) => self.anchor == other.anchor,
            CanonicalTarget::New { .. } => true,
        };
        same_file
            && self.argument == other.argument
            && self.raw == other.raw
            && self.canonical == other.canonical
    }
}

impl Eq for ExternalTarget {}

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

    pub(super) fn anchor(&self) -> &Anchor {
        &self.anchor
    }

    /// Whether the path is a credential store or lies in one.
    pub fn is_credential(&self) -> bool {
        self.credential
    }

    /// How many folders on the way to the target are not there yet.
    pub fn missing_folders(&self) -> usize {
        match &self.canonical {
            CanonicalTarget::Existing(_) => 0,
            CanonicalTarget::New { parent, .. } => parent
                .components()
                .count()
                .saturating_sub(self.anchor.path.components().count()),
        }
    }
}

/// Every external path of one call, in argument order.
///
/// Paths the call may use without approval are not listed. In a mixed call,
/// [`ExternalTarget::argument`] tells which paths are. Two requests are equal
/// only if they use the same targets in the same way, for the same arguments in
/// the same order.
///
/// Not `Clone`: the request the user was asked about moves into the grant.
#[derive(Debug, PartialEq, Eq)]
pub struct ExternalFilesystemRequest {
    access: PathAccess,
    /// Never empty.
    targets: Vec<ExternalTarget>,
    scope: Option<ExternalReadGrant>,
}

impl ExternalFilesystemRequest {
    pub fn operation(&self) -> ExternalOperation {
        self.access.into()
    }

    /// What the call does with the targets, given what is there now.
    pub fn action(&self) -> ExternalAction {
        match self.access {
            PathAccess::ReadFile => ExternalAction::ReadFile,
            PathAccess::ReadTree => {
                let names_folder = self
                    .targets
                    .iter()
                    .any(|target| target.anchor.kind == EntryKind::Directory);
                if names_folder {
                    ExternalAction::ReadFolder
                } else {
                    ExternalAction::ReadFile
                }
            }
            PathAccess::Edit => ExternalAction::Edit,
            PathAccess::PreviewEdit => ExternalAction::PreviewEdit,
            PathAccess::Create => ExternalAction::Create,
            PathAccess::Overwrite => {
                let replaces = self
                    .targets
                    .iter()
                    .any(|target| matches!(target.canonical, CanonicalTarget::Existing(_)));
                if replaces {
                    ExternalAction::Replace
                } else {
                    ExternalAction::Create
                }
            }
            PathAccess::Append => ExternalAction::Append,
        }
    }

    pub fn targets(&self) -> &[ExternalTarget] {
        &self.targets
    }

    /// What allowing this read for the session would cover, if the user may be
    /// offered that.
    pub fn session_scope(&self) -> Option<&ExternalReadGrant> {
        self.scope.as_ref()
    }

    pub fn approval_reason(&self) -> ApprovalReason {
        self.operation().into()
    }

    /// Targets that are not on disk. Such a request equals only another one
    /// made here.
    #[cfg(test)]
    pub(crate) fn for_test(
        access: PathAccess,
        targets: Vec<(PathArgument, &str, CanonicalTarget)>,
        scope: Option<ExternalReadGrant>,
    ) -> Self {
        let targets = targets
            .into_iter()
            .map(|(argument, raw, canonical)| ExternalTarget {
                argument,
                raw: raw.to_string(),
                canonical,
                anchor: Anchor {
                    path: PathBuf::from("/"),
                    identity: FileIdentity::at(std::path::Path::new("/")).unwrap(),
                    kind: EntryKind::Directory,
                },
                credential: false,
            })
            .collect();
        Self {
            access,
            targets,
            scope,
        }
    }
}

/// What the user may allow to be read for the rest of the session.
///
/// Holds canonical paths. It never covers a write, a protected path, or a
/// credential store, whatever it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalReadGrant {
    File { canonical: PathBuf },
    DirSubtree { canonical_dir: PathBuf },
}

impl ExternalReadGrant {
    fn covers(&self, target: &ExternalTarget) -> bool {
        let CanonicalTarget::Existing(path) = &target.canonical else {
            return false;
        };
        if target.credential {
            return false;
        }
        match self {
            Self::File { canonical } => target.anchor.kind == EntryKind::File && path == canonical,
            Self::DirSubtree { canonical_dir } => path.starts_with(canonical_dir),
        }
    }
}

/// The external reads the user allowed for this session, shared with child
/// agents. They are kept in memory only and never shown to the model.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExternalReadScopes(Arc<RwLock<Vec<ExternalReadGrant>>>);

impl ExternalReadScopes {
    /// Records the scope that `request` carries, which is the one the user saw.
    pub(crate) fn allow(&self, request: &ExternalFilesystemRequest) {
        let Some(scope) = request.session_scope() else {
            tracing::warn!("a session answer came for a request that carries no scope");
            return;
        };
        let mut scopes = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !scopes.contains(scope) {
            scopes.push(scope.clone());
        }
    }

    /// Whether every target of `request`, which must be a fresh lookup, may be
    /// read without asking.
    pub(crate) fn cover(&self, request: &ExternalFilesystemRequest) -> bool {
        let scopes = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match request.operation() {
            ExternalOperation::Read => request
                .targets
                .iter()
                .all(|target| scopes.iter().any(|scope| scope.covers(target))),
            ExternalOperation::Write => false,
        }
    }
}

/// How a call uses its paths, and the paths by argument.
pub(crate) type CallPaths = (PathAccess, Vec<(PathArgument, String)>);

/// What a filesystem call needs before it may use `paths`.
///
/// Where nobody can be asked, this costs nothing: `paths` is not called, and
/// the tool itself refuses external paths. Otherwise each path is resolved
/// once, and an external one takes a few more metadata lookups per component
/// and per protected or credential path. No file is opened and nothing is
/// created.
///
/// A path that a session scope covers is still named, so that the decision is
/// made in one place and not by each tool.
pub(crate) fn external_requirement(
    ctx: &ExecutionContext,
    paths: impl FnOnce() -> Result<CallPaths>,
) -> Result<ExecutionRequirement> {
    match ctx.external_access() {
        ExternalAccessMode::RejectOutsideConfiguredRoots => {
            return Ok(ExecutionRequirement::Sandboxed);
        }
        ExternalAccessMode::ScopedApprovalInteractive => {}
    }
    let mut targets = Vec::new();
    let mut scopes = Vec::new();
    let (access, paths) = paths()?;
    for (argument, raw) in paths {
        if let Some(path) = ctx.resolve_external(access, &raw)? {
            let ExternalPath {
                canonical,
                anchor,
                credential,
                scope,
            } = path;
            scopes.push(scope);
            targets.push(ExternalTarget {
                argument,
                raw,
                canonical,
                anchor,
                credential,
            });
        }
    }
    if targets.is_empty() {
        return Ok(ExecutionRequirement::Sandboxed);
    }
    // One answer records one scope, so only a call with one target carries one.
    let scope = if scopes.len() == 1 {
        scopes.pop().flatten()
    } else {
        None
    };
    Ok(ExecutionRequirement::ExternalFilesystem(
        ExternalFilesystemRequest {
            access,
            targets,
            scope,
        },
    ))
}
