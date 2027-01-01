//! Filesystem tools, and the machinery they share.
//!
//! One module per tool — [`read`], [`write`], [`edit`], [`list`] — over the common
//! guarantees that make a mutation safe: a per-path lock, a re-validation of
//! the target against its [`TargetBoundary`] immediately before the rename, and
//! the digest check that turns a stale edit into an error instead of a silent
//! overwrite. Those live here because the invariant is shared, not per-tool.
//!
//! # External files
//!
//! A file the user approved outside the workspace takes the same path through
//! these workers. Its boundary opens, creates, and renames through directories
//! that are held open, and it compares the file with the approved one. One gap
//! remains, because no rename can be conditional on what it replaces: a file
//! that another process puts at the target between the last look at it and the
//! rename right after is overwritten. A file approved as new is never replaced.
//!
//! # What the workspace checks do not guarantee
//!
//! Every workspace check resolves a *pathname* and then acts on that pathname
//! later. Between the two, another process can replace a directory in the
//! path with a symlink, so a name that resolved inside the workspace can name
//! something else by the time it is opened or renamed over. Re-validating
//! immediately before the rename narrows that window; it does not close it,
//! and repeated path checks are not an atomic compare-and-swap.
//!
//! What actually bounds the exposure today:
//!
//! - the per-path mutation lock, which orders Pluto's *own* concurrent calls
//!   and says nothing about another process;
//! - the digest check, which turns a pre-image that moved into an error
//!   rather than a silent overwrite;
//! - `revalidate_target`, which rejects a target whose parent has come to
//!   resolve outside the workspace.
//!
//! Closing the gap needs operations anchored in opened directory handles
//! (`openat`-style) or the tools running inside an OS confinement boundary —
//! these tools run in the host process, outside the `bash` sandbox. Until
//! then the honest statement is: a cooperating workspace is assumed, and a
//! concurrent adversarial writer is not defended against.

mod edit;
#[cfg(test)]
mod edit_invariants;
mod list;
#[cfg(test)]
mod model_invariants;
mod read;
#[cfg(test)]
mod regression_seeds;
mod write;

pub use edit::EditFileTool;
pub use list::ListDirectoryTool;
pub use read::ReadFileTool;
pub use write::WriteFileTool;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::sync::Condvar;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::context::TargetBoundary;
use crate::access::lies_in_any;
use crate::identity::WriterId;
use crate::tools::diff;

/// The JSON result shared by `write_file` and `edit_file`: what changed, where,
/// and the unified diff of the change. The diff is the payload the CLI renders
/// as a colored diff block, and it is what lets the model confirm its own edit
/// landed where it meant it to without a follow-up `read_file`.
fn mutation_report(
    operation: &str,
    target: &Path,
    workspace: &Path,
    previous: &str,
    updated: &str,
    extra: serde_json::Value,
) -> String {
    let diff = diff::unified_diff(previous, updated);
    let path = target.strip_prefix(workspace).unwrap_or(target);
    let mut report = serde_json::json!({
        "operation": operation,
        "path": path.display().to_string(),
        "final_size": updated.len(),
        "sha256": sha256_bytes(updated.as_bytes()),
        "lines_added": diff.lines_added,
        "lines_removed": diff.lines_removed,
        "diff": diff.text,
        "diff_truncated": diff.truncated,
    });
    if let (Some(report), Some(extra)) = (report.as_object_mut(), extra.as_object()) {
        report.extend(
            extra
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    report.to_string()
}

/// What a blocking mutation worker needs besides the request itself.
///
/// Bundled because every one of these travels to every mutation worker, and
/// passed separately they make the parameter lists unreadable.
pub(crate) struct MutationEnv {
    pub(crate) limit: usize,
    pub(crate) lock_timeout: Duration,
    pub(crate) ledger: crate::tools::context::ReadLedgerHandle,
    pub(crate) changes: crate::tools::session_changes::ChangeLedgerHandle,
    /// Cancelled when the prompt turn is halted; checked immediately before
    /// the irreversible step. See `MutationSupervisor`.
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) writer: WriterId,
    pub(crate) progress: Option<crate::tools::context::MutationProgressObserver>,
}

impl MutationEnv {
    pub(crate) fn from_context(ctx: &crate::tools::ExecutionContext) -> Self {
        Self {
            limit: ctx.policy().max_file_bytes(),
            lock_timeout: ctx.policy().mutation_lock_timeout(),
            ledger: ctx.read_ledger_handle(),
            changes: ctx.change_handle(),
            cancel: tokio_util::sync::CancellationToken::new(),
            writer: ctx.writer_id().clone(),
            progress: ctx.mutation_progress_observer(),
        }
    }

    pub(crate) fn with_cancel_token(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
}

/// Content written and fsynced beside its target, waiting to be renamed over
/// it.
///
/// Split out of [`atomic_persist`] so a batch spanning several files can do all
/// of its fallible work — writing, fsyncing, revalidating, digest-checking —
/// before any of it becomes visible. Everything that can reasonably fail
/// happens in [`stage`]; [`Staged::commit`] is renames, which is as close to
/// all-or-nothing across files as a filesystem without transactions gets.
///
/// Dropping a `Staged` without committing deletes the temporary file, so an
/// error partway through staging a batch leaves nothing behind.
#[derive(Debug)]
struct Staged<'a> {
    target: &'a Path,
    temporary: NamedTempFile,
    create_new: bool,
    boundary: TargetBoundary,
    expected_sha256: Option<String>,
}

/// Write `content` beside `target` and check everything that guards the rename.
///
/// The digest check lands here rather than in `commit` on purpose: the expensive
/// part (rehashing the file) and the part that can legitimately fail belongs in
/// the phase that is allowed to. Commit repeats the target-boundary revalidation
/// and digest check immediately before the rename so the gap between check and
/// rename stays minimal for both workspace and externally authorized targets.
fn stage<'a>(
    target: &'a Path,
    content: &[u8],
    permissions: Option<fs::Permissions>,
    create_new: bool,
    boundary: &TargetBoundary,
    expected_sha256: Option<&str>,
) -> Result<Staged<'a>> {
    let parent = target.parent().context("target has no parent directory")?;
    // Before the temporary exists, so a swapped parent never receives content.
    revalidate_target(boundary, target)?;
    let mut temporary = match boundary {
        TargetBoundary::WorkspaceRoot { .. } => NamedTempFile::new_in(parent)?,
        TargetBoundary::ExternalFile(file) => file.create_staged()?,
    };
    temporary.write_all(content)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.as_file().sync_all()?;
    revalidate_target(boundary, target)?;
    check_expected_digest(boundary, target, expected_sha256)?;
    Ok(Staged {
        target,
        temporary,
        create_new,
        boundary: boundary.clone(),
        expected_sha256: expected_sha256.map(str::to_string),
    })
}

/// Where a failed [`Staged::commit`] left the target.
///
/// The rename and the durability barrier that follows it fail in opposite
/// directions, and collapsing both into one `Err` makes the caller's report
/// wrong in the second case: the file on disk has already changed. Keeping the
/// distinction in the type is what lets `commit_all` name every file that
/// actually landed.
#[derive(Debug)]
enum CommitFailure {
    /// The rename did not happen. The target still holds its pre-image.
    NotApplied(anyhow::Error),
    /// The rename landed, and only the fsync of the parent directory failed.
    /// The new content is visible; it may not survive a power loss.
    AppliedNotDurable(anyhow::Error),
}

impl CommitFailure {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::NotApplied(error) | Self::AppliedNotDurable(error) => error,
        }
    }
}

impl Staged<'_> {
    /// Rename the staged content over the target.
    ///
    /// A failure here is genuinely exceptional — the checks are done and the
    /// bytes are on disk — which is what makes committing a batch of these in
    /// sequence an acceptable stand-in for a transaction. The caller reports
    /// what did and did not land; see `commit_all`.
    fn commit(self) -> std::result::Result<(), CommitFailure> {
        #[cfg(test)]
        super::race::reached(super::race::Moment::Commit, self.target);
        revalidate_target(&self.boundary, self.target).map_err(CommitFailure::NotApplied)?;
        check_expected_digest(&self.boundary, self.target, self.expected_sha256.as_deref())
            .map_err(CommitFailure::NotApplied)?;
        // Past the rename the target has changed. Anything that fails from
        // there is a durability problem, never an "it did not happen" —
        // reporting it as the latter tells the model to re-read a file it
        // already changed.
        let synced = match &self.boundary {
            TargetBoundary::WorkspaceRoot { .. } => {
                let parent = self
                    .target
                    .parent()
                    .context("target has no parent directory")
                    .map_err(CommitFailure::NotApplied)?;
                if self.create_new {
                    self.temporary
                        .persist_noclobber(self.target)
                        .map_err(|error| CommitFailure::NotApplied(error.into()))?;
                } else {
                    self.temporary
                        .persist(self.target)
                        .map_err(|error| CommitFailure::NotApplied(error.into()))?;
                }
                sync_directory(parent)
            }
            TargetBoundary::ExternalFile(file) => file
                .persist(self.temporary)
                .map_err(CommitFailure::NotApplied)?
                .sync(),
        };
        synced.map_err(|error| {
            CommitFailure::AppliedNotDurable(anyhow::Error::new(error).context(
                "the rename landed but the parent directory could not be fsynced; the new \
                 content is visible but may not survive a power loss",
            ))
        })
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// A directory cannot be synced on these platforms.
#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Commit a whole batch, naming precisely what landed if one rename fails.
///
/// The honest failure report matters more than the impossible guarantee: this
/// cannot roll back a rename that already succeeded, so when the improbable
/// happens the model is told which files changed rather than being left to
/// infer it from a bare error.
fn commit_all(staged: Vec<Staged<'_>>) -> Result<()> {
    let mut committed: Vec<String> = Vec::new();
    for entry in staged {
        let target = entry.target.display().to_string();
        if let Err(failure) = entry.commit() {
            // A durability failure still changed the file, so it belongs in the
            // list of what landed rather than in the list of what to retry.
            if matches!(failure, CommitFailure::AppliedNotDurable(_)) {
                committed.push(target);
            }
            let error = failure.into_error();
            if committed.is_empty() {
                return Err(error);
            }
            return Err(error.context(format!(
                "the batch was applied to {}, and those writes are not rolled back; re-read them \
                 before editing further",
                committed.join(", ")
            )));
        }
        committed.push(target);
    }
    Ok(())
}

fn atomic_persist(
    target: &Path,
    content: &[u8],
    permissions: Option<fs::Permissions>,
    create_new: bool,
    boundary: &TargetBoundary,
    expected_sha256: Option<&str>,
) -> Result<()> {
    stage(
        target,
        content,
        permissions,
        create_new,
        boundary,
        expected_sha256,
    )?
    // The single-file path has nothing to report a partial commit *against*,
    // so both failure kinds collapse to the error here; the distinction only
    // buys anything for a batch.
    .commit()
    .map_err(CommitFailure::into_error)
}

fn revalidate_target(boundary: &TargetBoundary, target: &Path) -> Result<()> {
    match boundary {
        TargetBoundary::WorkspaceRoot {
            root,
            protected_roots,
        } => revalidate_within_root(root, protected_roots, target),
        TargetBoundary::ExternalFile(file) => file.revalidate(target).map(drop),
    }
}

/// Whether the write replaces something. An external file is held to what the
/// user was told, whatever is there now.
fn is_occupied(boundary: &TargetBoundary, target: &Path) -> bool {
    match boundary {
        TargetBoundary::WorkspaceRoot { .. } => target.exists(),
        TargetBoundary::ExternalFile(file) => !file.is_new(),
    }
}

/// The file to change, or `None` if it is not a regular one.
fn open_existing(boundary: &TargetBoundary, target: &Path) -> Result<Option<(File, fs::Metadata)>> {
    match boundary {
        TargetBoundary::WorkspaceRoot { .. } => {
            let metadata = fs::metadata(target)?;
            if !metadata.is_file() {
                return Ok(None);
            }
            Ok(Some((File::open(target)?, metadata)))
        }
        TargetBoundary::ExternalFile(file) => file.open(),
    }
}

fn current_digest(boundary: &TargetBoundary, target: &Path) -> Result<String> {
    match boundary {
        TargetBoundary::WorkspaceRoot { .. } => sha256_file(target),
        TargetBoundary::ExternalFile(file) => {
            let (file, _) = file.open()?.context("the target is not a regular file")?;
            sha256_reader(file)
        }
    }
}

fn revalidate_within_root(
    workspace: &Path,
    protected_roots: &[PathBuf],
    target: &Path,
) -> Result<()> {
    let parent = target.parent().context("target has no parent")?;
    let canonical_parent = fs::canonicalize(parent)
        .with_context(|| format!("unable to resolve target parent {}", parent.display()))?;
    ensure!(
        canonical_parent.starts_with(workspace),
        "target parent resolves outside workspace"
    );
    let expected = canonical_parent.join(target.file_name().context("target has no file name")?);
    ensure_unprotected(protected_roots, &expected, target)?;
    if target.exists() {
        let canonical_target = fs::canonicalize(target)?;
        ensure!(
            canonical_target.starts_with(workspace),
            "target resolves outside workspace"
        );
        ensure!(
            canonical_target == expected,
            "target changed during operation"
        );
    }
    Ok(())
}

fn ensure_unprotected(protected_roots: &[PathBuf], resolved: &Path, target: &Path) -> Result<()> {
    ensure!(
        !lies_in_any(resolved, protected_roots),
        "Permission denied: '{}' is inside a protected path",
        target.display()
    );
    Ok(())
}

fn ensure_within_root(
    root: &Path,
    protected_roots: &[PathBuf],
    resolved: &Path,
    target: &Path,
) -> Result<()> {
    ensure!(
        resolved.starts_with(root),
        "target parent resolves outside workspace"
    );
    ensure_unprotected(protected_roots, resolved, target)
}

/// Creates the missing directories above `target`, refusing before the first
/// one if the path no longer stays inside the boundary.
///
/// In the workspace, a swap between a check and its `mkdir` is still possible:
/// closing that needs `openat`-relative creation.
fn create_parent_dirs(boundary: &TargetBoundary, target: &Path) -> Result<()> {
    let (root, protected_roots) = match boundary {
        TargetBoundary::WorkspaceRoot {
            root,
            protected_roots,
        } => (root, protected_roots),
        TargetBoundary::ExternalFile(file) => return file.create_parent_dirs(),
    };
    let parent = target.parent().context("target has no parent")?;
    let mut ancestor = parent;
    let mut missing = Vec::new();
    while !ancestor.exists() {
        missing.push(
            ancestor
                .file_name()
                .context("target has no existing ancestor")?,
        );
        ancestor = ancestor
            .parent()
            .context("target has no existing ancestor")?;
    }
    let canonicalize = |path: &Path| {
        fs::canonicalize(path)
            .with_context(|| format!("unable to resolve target parent {}", path.display()))
    };
    // The whole destination first, so a refusal below creates nothing above it.
    let mut destination = canonicalize(ancestor)?;
    destination.extend(missing.iter().rev());
    destination.push(target.file_name().context("target has no file name")?);
    ensure_within_root(root, protected_roots, &destination, target)?;

    let mut current = ancestor.to_path_buf();
    for name in missing.iter().rev() {
        current = canonicalize(&current)?.join(name);
        ensure_within_root(root, protected_roots, &current, target)?;
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("unable to create directory {}", current.display()));
            }
        }
    }
    Ok(())
}

fn validate_digest(digest: Option<&str>) -> Result<()> {
    if let Some(digest) = digest {
        ensure!(
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "expected_sha256 must be 64 hexadecimal characters"
        );
    }
    Ok(())
}

/// The commit-time digest check, run inside [`atomic_persist`] immediately
/// before the rename.
///
/// `expected` is not only the caller's digest: a read-modify-write tool passes
/// the digest of the pre-image it derived its output from, so this fires for a
/// concurrent external write as well as for a mistyped argument. The message
/// therefore names the window rather than blaming the caller — reaching it
/// means the file changed after this operation read it, which is exactly the
/// write that must not be silently discarded.
fn check_expected_digest(
    boundary: &TargetBoundary,
    path: &Path,
    expected: Option<&str>,
) -> Result<()> {
    if let Some(expected) = expected {
        let actual = current_digest(boundary, path)?;
        ensure!(
            actual.eq_ignore_ascii_case(expected),
            "SHA-256 conflict on {}: expected {expected}, found {actual}. The file changed \
             between this operation reading it and writing it back, so nothing was written and \
             the other change is intact. Re-read the file and redo this edit against it.",
            path.display()
        );
    }
    Ok(())
}

/// The pre-flight digest check, which — unlike [`check_expected_digest`] — can
/// tell a mistyped digest from a real one.
///
/// A caller-supplied digest that disagrees with the file has two causes, and
/// the bare conflict message names only the rarer one. When the session's own
/// ledger holds exactly what the file hashes to right now, the file demonstrably
/// has *not* changed since Pluto scanned it, so the disagreement is in the
/// caller's copy of the digest — a transposed pair of characters is enough.
/// Reporting that as a concurrent edit sends the agent looking for a writer that
/// does not exist.
///
/// `known` is the ledger's digest for the path, read under the same mutation
/// lock as `path` itself, so "unchanged" is a claim about one instant.
fn check_expected_digest_preflight(
    boundary: &TargetBoundary,
    path: &Path,
    expected: Option<&str>,
    known: Option<&str>,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = current_digest(boundary, path)?;
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(());
    }
    let unchanged = known.is_some_and(|known| known.eq_ignore_ascii_case(&actual));
    if unchanged {
        anyhow::bail!(
            "expected_sha256 does not match {}: you passed {expected}, the file is {actual}. \
             The file has not changed since this session read it, so this is a mistyped digest, \
             not a concurrent edit — do not go looking for one. Omit expected_sha256 entirely; \
             this session already holds the file's revision and will check it for you.",
            path.display()
        );
    }
    anyhow::bail!(
        "SHA-256 conflict on {}: expected {expected}, found {actual}. This session has no \
         matching record of the file, so it may genuinely have changed — re-read it before \
         editing.",
        path.display()
    );
}

/// Authorize an overwrite of existing bytes against the current pre-image.
///
/// A caller-supplied digest can authorize an unread file. Without one, only
/// matching session revision evidence is sufficient; a missing or stale
/// record must not turn a serialized write into a silent lost update.
fn check_overwrite_revision(
    boundary: &TargetBoundary,
    path: &Path,
    expected: Option<&str>,
    known: Option<&str>,
    actual: &str,
) -> Result<()> {
    if expected.is_some() {
        return check_expected_digest_preflight(boundary, path, expected, known);
    }
    match known {
        Some(known) if known.eq_ignore_ascii_case(actual) => Ok(()),
        Some(known) => anyhow::bail!(
            "SHA-256 conflict on {}: this session recorded {known}, but the file is now {actual}. \
             Re-read the file before overwriting it.",
            path.display()
        ),
        None => anyhow::bail!(
            "write_file overwrite refused for existing file {}: this session has no revision \
             evidence. Read the file or pass expected_sha256 before overwriting it.",
            path.display()
        ),
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    sha256_reader(File::open(path)?)
}

fn sha256_reader(file: File) -> Result<String> {
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Read a file that must not exceed `limit` bytes, allocating no more than
/// that plus one.
///
/// A metadata check alone is not a bound: the file can grow between the check
/// and the read, and a mutation tool reads the pre-image of a file it does not
/// control. The extra byte is what distinguishes "exactly at the limit" from
/// "over it".
fn read_within_limit(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "file exceeds maximum size of {limit} bytes"
    );
    Ok(bytes)
}

/// The exclusion one in-place file mutation holds against another on the same
/// path. The holder is stored separately from the critical-section work so
/// waiters can report it without holding the state mutex during file I/O.
#[derive(Debug, Default)]
struct MutationLock {
    holder: Mutex<Option<WriterId>>,
    available: Condvar,
}

#[derive(Debug, Clone, Default)]
struct MutationMutex(Arc<MutationLock>);

impl MutationMutex {
    fn acquire(
        &self,
        writer: &WriterId,
        started_at: Instant,
        timeout: Duration,
        cancel: &CancellationToken,
        progress: Option<&crate::tools::context::MutationProgressObserver>,
        relative_path: &str,
    ) -> std::result::Result<MutationGuard, MutationLockError> {
        let path_text = relative_path.to_string();
        let mut holder = self
            .0
            .holder
            .lock()
            .map_err(|_| MutationLockError::Poisoned {
                path: path_text.clone(),
            })?;
        let mut announced_holder: Option<WriterId> = None;
        let mut contention = progress.map(|progress| MutationWaitProgress {
            progress: progress.clone(),
            path: path_text.clone(),
            waiter: writer.clone(),
            active: false,
        });
        loop {
            match holder.as_ref() {
                None => {
                    if cancel.is_cancelled() {
                        drop(holder);
                        end_mutation_wait(&mut contention);
                        return Err(MutationLockError::CancelledBeforeAcquire { path: path_text });
                    }
                    if timeout.saturating_sub(started_at.elapsed()).is_zero() {
                        drop(holder);
                        end_mutation_wait(&mut contention);
                        return Err(MutationLockError::DeadlineElapsed { path: path_text });
                    }
                    *holder = Some(writer.clone());
                    drop(holder);
                    end_mutation_wait(&mut contention);
                    return Ok(MutationGuard {
                        lock: Arc::clone(&self.0),
                        writer: writer.clone(),
                        path: path_text.clone(),
                        progress: progress.cloned(),
                    });
                }
                Some(current) => {
                    let current = current.clone();
                    if announced_holder.as_ref() != Some(&current) {
                        announced_holder = Some(current.clone());
                        if let Some(wait_progress) = contention.as_mut() {
                            let update = crate::tools::context::MutationLockContention {
                                path: path_text.clone(),
                                waiter: writer.clone(),
                                holder: current.clone(),
                            };
                            drop(holder);
                            wait_progress.update(update);
                            holder = match self.0.holder.lock() {
                                Ok(holder) => holder,
                                Err(poisoned) => {
                                    drop(poisoned.into_inner());
                                    end_mutation_wait(&mut contention);
                                    return Err(MutationLockError::Poisoned { path: path_text });
                                }
                            };
                            continue;
                        }
                    }
                    if cancel.is_cancelled() {
                        drop(holder);
                        end_mutation_wait(&mut contention);
                        return Err(MutationLockError::Cancelled {
                            path: path_text,
                            holder: current,
                        });
                    }
                    let remaining = timeout.saturating_sub(started_at.elapsed());
                    if remaining.is_zero() {
                        drop(holder);
                        end_mutation_wait(&mut contention);
                        return Err(MutationLockError::TimedOut {
                            path: path_text,
                            holder: current,
                        });
                    }
                    let poll = remaining.min(LOCK_CANCEL_POLL_INTERVAL);
                    holder = match self.0.available.wait_timeout(holder, poll) {
                        Ok((holder, _)) => holder,
                        Err(_poisoned) => {
                            tracing::error!(path = %path_text, "mutation lock state was poisoned while waiting");
                            let (holder, _) = _poisoned.into_inner();
                            drop(holder);
                            end_mutation_wait(&mut contention);
                            return Err(MutationLockError::Poisoned { path: path_text });
                        }
                    };
                }
            }
        }
    }
}

struct MutationWaitProgress {
    progress: crate::tools::context::MutationProgressObserver,
    path: String,
    waiter: WriterId,
    active: bool,
}

impl MutationWaitProgress {
    fn update(&mut self, contention: crate::tools::context::MutationLockContention) {
        self.active = true;
        self.progress
            .notify(crate::tools::context::MutationLockUpdate::Waiting(
                contention,
            ));
    }

    fn finish(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.progress
            .notify(crate::tools::context::MutationLockUpdate::WaitingEnded {
                path: self.path.clone(),
                waiter: self.waiter.clone(),
            });
    }
}

fn end_mutation_wait(wait: &mut Option<MutationWaitProgress>) {
    if let Some(wait) = wait.as_mut() {
        wait.finish();
    }
}

const LOCK_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug)]
struct MutationGuard {
    lock: Arc<MutationLock>,
    writer: WriterId,
    path: String,
    progress: Option<crate::tools::context::MutationProgressObserver>,
}

impl Drop for MutationGuard {
    fn drop(&mut self) {
        match self.lock.holder.lock() {
            Ok(mut holder) => {
                if holder.as_ref() == Some(&self.writer) {
                    *holder = None;
                } else {
                    tracing::error!(
                        holder = ?holder,
                        owner = %self.writer,
                        "mutation lock holder changed before its guard was dropped"
                    );
                    *holder = None;
                }
            }
            Err(poisoned) => {
                tracing::error!("mutation lock state was poisoned while releasing its guard");
                *poisoned.into_inner() = None;
            }
        }
        if let Some(progress) = &self.progress {
            progress.notify(crate::tools::context::MutationLockUpdate::Released {
                path: self.path.clone(),
                writer: self.writer.clone(),
            });
        }
        self.lock.available.notify_all();
    }
}

#[derive(Debug, Error)]
enum MutationLockError {
    #[error("timed out waiting to mutate {path}; the path is held by {holder}")]
    TimedOut { path: String, holder: WriterId },
    #[error("mutation lock acquisition deadline expired before {path} was acquired")]
    DeadlineElapsed { path: String },
    #[error("cancelled while waiting to mutate {path}; current holder is {holder}")]
    Cancelled { path: String, holder: WriterId },
    #[error("cancelled before acquiring mutation lock for {path}")]
    CancelledBeforeAcquire { path: String },
    #[error("mutation lock for {path} was poisoned")]
    Poisoned { path: String },
}

/// Per-path mutual exclusion for in-place file mutation, so two concurrent
/// `write_file`/`edit_file` calls cannot interleave a read-modify-write.
///
/// Process-wide, and deliberately so. A path is a process-wide resource: two
/// sessions in one process (`pluto-acp` hosts several) may have overlapping
/// workspaces, and two contexts that resolved to their own tables would hand
/// out different mutexes for one file and serialize nothing. The table is not
/// a contention point of its own — its guard is held only across a hash lookup,
/// and what a caller holds for the length of its critical section is the
/// per-path mutex, so unrelated paths never wait on each other.
#[derive(Debug, Default)]
struct MutationLocks {
    locks: Mutex<HashMap<PathBuf, MutationMutex>>,
}

impl MutationLocks {
    /// The lock guarding `path`, creating it if this is the first mutation of
    /// that path currently in flight.
    ///
    /// The caller must hold the returned handle for the whole critical section,
    /// not just long enough to lock it: an entry is retained precisely while
    /// some caller holds a second reference to it, which is what the sweep
    /// below reads to decide the entry is still needed.
    fn acquire(&self, path: &Path) -> MutationMutex {
        let mut locks = self.entries();
        // Sweep before inserting. The map holds one reference; any live caller
        // holds a second, so `> 1` keeps exactly the locks still in use. Both
        // the counts and the map are read under this one guard, and a caller
        // never drops its handle mid-section, so a lock cannot be swept out
        // from under one. Without this the map would only grow, retaining an
        // entry for every path ever mutated for the life of the process.
        // O(n) per acquisition, where n is bounded by the mutations in flight
        // plus those since the last sweep — a handful.
        locks.retain(|_, lock| Arc::strong_count(&lock.0) > 1);
        MutationMutex(Arc::clone(&locks.entry(path.to_path_buf()).or_default().0))
    }

    /// How many paths currently hold a lock. Test observability for the
    /// retention the sweep exists to bound.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries().len()
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<PathBuf, MutationMutex>> {
        self.locks.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("mutation lock table was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }
}

static MUTATION_LOCKS: OnceLock<MutationLocks> = OnceLock::new();

fn mutation_lock(path: &Path) -> MutationMutex {
    MUTATION_LOCKS
        .get_or_init(MutationLocks::default)
        .acquire(path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tools::{ExecutionContext, ExecutionPolicy, Tool};
    use std::time::Duration;
    use tempfile::TempDir;

    static MUTATION_TEST_CHECKPOINTS: OnceLock<
        Mutex<HashMap<PathBuf, Arc<MutationTestCheckpointHook>>>,
    > = OnceLock::new();

    struct MutationTestCheckpointHook {
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl MutationTestCheckpointHook {
        fn block(&self) -> Result<()> {
            if let Some(entered) = self
                .entered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                entered
                    .send(())
                    .map_err(|error| anyhow::anyhow!("test checkpoint receiver closed: {error}"))?;
            }
            self.release
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv()
                .map_err(|error| {
                    anyhow::anyhow!("test checkpoint release channel closed: {error}")
                })?;
            Ok(())
        }
    }

    pub(crate) struct MutationTestCheckpoint {
        path: PathBuf,
        entered: std::sync::mpsc::Receiver<()>,
        release: Option<std::sync::mpsc::Sender<()>>,
        hook: Arc<MutationTestCheckpointHook>,
    }

    impl MutationTestCheckpoint {
        pub(crate) fn install(path: &Path) -> Self {
            let path = fs::canonicalize(path).expect("test checkpoint target must exist");
            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel();
            let hook = Arc::new(MutationTestCheckpointHook {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(release_rx),
            });
            let checkpoints = MUTATION_TEST_CHECKPOINTS.get_or_init(Default::default);
            let previous = checkpoints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path.clone(), Arc::clone(&hook));
            assert!(
                previous.is_none(),
                "a checkpoint is already installed for this path"
            );
            Self {
                path,
                entered,
                release: Some(release),
                hook,
            }
        }

        pub(crate) fn wait_until_entered(&self) {
            self.entered
                .recv_timeout(Duration::from_secs(2))
                .expect("the mutation worker should reach the checkpoint");
        }

        pub(crate) fn release(&mut self) {
            if let Some(release) = self.release.take() {
                release
                    .send(())
                    .expect("the mutation worker should wait for checkpoint release");
            }
        }
    }

    impl Drop for MutationTestCheckpoint {
        fn drop(&mut self) {
            if let Some(release) = self.release.take()
                && let Err(error) = release.send(())
            {
                tracing::debug!(%error, "mutation test checkpoint was already released");
            }
            if let Some(checkpoints) = MUTATION_TEST_CHECKPOINTS.get() {
                let mut checkpoints = checkpoints
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if checkpoints
                    .get(&self.path)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.hook))
                {
                    checkpoints.remove(&self.path);
                }
            }
        }
    }

    pub(crate) fn mutation_test_checkpoint(path: &Path) -> Result<()> {
        let hook = MUTATION_TEST_CHECKPOINTS.get().and_then(|checkpoints| {
            checkpoints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(path)
                .cloned()
        });
        if let Some(hook) = hook {
            hook.block()?;
        }
        Ok(())
    }

    /// Shared by every tool's test module: a workspace plus a policy whose
    /// output and file limits are set per test.
    pub(crate) fn context(output: usize, file: usize) -> (TempDir, ExecutionContext) {
        context_with_lock_timeout(output, file, Duration::from_secs(5))
    }

    pub(crate) fn context_with_lock_timeout(
        output: usize,
        file: usize,
        lock_timeout: Duration,
    ) -> (TempDir, ExecutionContext) {
        let root = TempDir::new().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(1), output, Vec::new())
            .unwrap()
            .with_max_file_bytes(file)
            .unwrap()
            .with_mutation_lock_timeout(lock_timeout)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        (root, ctx)
    }

    fn unprotected(workspace: &Path) -> TargetBoundary {
        TargetBoundary::WorkspaceRoot {
            root: workspace.to_path_buf(),
            protected_roots: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_swapped_into_a_protected_directory_is_refused_at_stage_and_commit() {
        let root = TempDir::new().unwrap();
        let workspace = fs::canonicalize(root.path()).unwrap();
        let directory = workspace.join("dir");
        let secret = workspace.join("secret");
        fs::create_dir(&directory).unwrap();
        let boundary = ExecutionContext::with_test_policy(workspace.clone())
            .with_protected_roots(vec![secret.clone()])
            .write_boundary();
        let target = directory.join("file");
        let staged = stage(&target, b"after", None, false, &boundary, None).unwrap();

        // Renaming carries the temporary along, so the commit rename would
        // succeed if nothing refused it.
        fs::rename(&directory, &secret).unwrap();
        std::os::unix::fs::symlink(&secret, &directory).unwrap();

        let CommitFailure::NotApplied(error) = staged.commit().unwrap_err() else {
            panic!("the rename must not happen");
        };
        assert!(error.to_string().contains("protected path"), "{error}");
        assert!(!secret.join("file").exists());
        let error = stage(&target, b"after", None, false, &boundary, None).unwrap_err();
        assert!(error.to_string().contains("protected path"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn staging_refuses_a_swapped_parent_before_creating_the_temporary() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().unwrap();
        let workspace = fs::canonicalize(root.path()).unwrap();
        let directory = workspace.join("dir");
        let secret = workspace.join("secret");
        fs::create_dir(&secret).unwrap();
        let boundary = ExecutionContext::with_test_policy(workspace.clone())
            .with_protected_roots(vec![secret.clone()])
            .write_boundary();
        std::os::unix::fs::symlink(&secret, &directory).unwrap();
        // Unwritable, so creating a temporary there first would fail with an OS
        // error in place of the refusal.
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o555)).unwrap();

        let target = directory.join("file");
        let error = stage(&target, b"after", None, false, &boundary, None).unwrap_err();

        fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(error.to_string().contains("protected path"), "{error}");
    }

    #[tokio::test]
    async fn read_tools_refuse_a_protected_directory_directly_and_from_its_parent() {
        let (root, ctx) = context(4096, 4096);
        let secret = root.path().join("secret");
        fs::create_dir(&secret).unwrap();
        fs::write(secret.join("token"), "NEEDLE-protected").unwrap();
        fs::write(root.path().join("open"), "NEEDLE-open").unwrap();
        let ctx = ctx.with_protected_roots(vec![secret.clone()]);
        let search = crate::tools::search::SearchFilesTool;
        let search_args = |path: Option<&Path>| serde_json::json!({ "pattern": "NEEDLE", "path": path, "glob": "**/*" });

        for (tool, args) in [
            (
                &ReadFileTool as &dyn Tool,
                serde_json::json!({ "absolute_path": secret.join("token") }),
            ),
            (
                &ListDirectoryTool,
                serde_json::json!({ "absolute_path": secret }),
            ),
            (&search, search_args(Some(&secret))),
        ] {
            let error = execute(tool, args, &ctx).await.unwrap_err().to_string();
            assert!(error.contains("protected path"), "{error}");
        }

        let listed = execute(
            &ListDirectoryTool,
            serde_json::json!({ "max_depth": 3, "include_ignored": true }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(listed.contains("open"), "{listed}");
        assert!(!listed.contains("secret"), "{listed}");
        let found = execute(&search, search_args(None), &ctx).await.unwrap();
        assert!(found.contains("NEEDLE-open"), "{found}");
        assert!(!found.contains("NEEDLE-protected"), "{found}");

        // A workspace that is itself protected, reached without a path.
        let inside = ctx.with_protected_roots(vec![root.path().to_path_buf()]);
        for (tool, args) in [
            (&ListDirectoryTool as &dyn Tool, serde_json::json!({})),
            (&search, search_args(None)),
        ] {
            let error = execute(tool, args, &inside).await.unwrap_err().to_string();
            assert!(error.contains("protected path"), "{error}");
        }
    }

    #[test]
    fn commit_refuses_content_that_changed_after_staging() {
        let root = TempDir::new().unwrap();
        let workspace = fs::canonicalize(root.path()).unwrap();
        let target = workspace.join("file");
        fs::write(&target, "before").unwrap();
        let digest = sha256_bytes(b"before");
        let staged = stage(
            &target,
            b"after",
            None,
            false,
            &unprotected(&workspace),
            Some(&digest),
        )
        .unwrap();

        fs::write(&target, "external").unwrap();

        assert!(matches!(staged.commit(), Err(CommitFailure::NotApplied(_))));
        assert_eq!(fs::read_to_string(&target).unwrap(), "external");
    }

    #[cfg(unix)]
    #[test]
    fn commit_refuses_a_target_swapped_for_an_outside_symlink_after_staging() {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let workspace = fs::canonicalize(root.path()).unwrap();
        let target = workspace.join("file");
        let elsewhere = outside.path().join("file");
        fs::write(&elsewhere, "outside").unwrap();
        let staged = stage(
            &target,
            b"after",
            None,
            false,
            &unprotected(&workspace),
            None,
        )
        .unwrap();

        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();

        assert!(matches!(staged.commit(), Err(CommitFailure::NotApplied(_))));
        assert!(fs::symlink_metadata(&target).unwrap().is_symlink());
    }

    /// A cancelled turn must not leave a rename behind it.
    ///
    /// The token is cancelled before the call, so the tools reach their
    /// pre-commit check with the same state a cancellation mid-turn leaves,
    /// and the assertion is on the filesystem rather than on the message.
    #[tokio::test]
    async fn a_cancelled_turn_commits_neither_a_write_nor_an_edit() {
        let (root, ctx) = context(4096, 4096);
        let written = root.path().join("write.txt");
        std::fs::write(&written, "original").unwrap();
        let edited = root.path().join("edit.txt");
        std::fs::write(&edited, "alpha beta").unwrap();
        // Read first, so the edit's freshness gate is satisfied and the only
        // thing left to stop it is the cancellation.
        execute(
            &crate::tools::fs::ReadFileTool,
            serde_json::json!({"absolute_path": edited}),
            &ctx,
        )
        .await
        .unwrap();

        ctx.mutations().token().cancel();

        let write_error = execute(
            &crate::tools::fs::WriteFileTool,
            serde_json::json!({"absolute_path": written, "content": "replaced"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        let edit_error = execute(
            &crate::tools::fs::EditFileTool,
            serde_json::json!({
                "absolute_path": edited,
                "edits": [{"old_text": "beta", "new_text": "gamma"}]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(write_error.contains("cancelled before"), "{write_error}");
        assert!(edit_error.contains("cancelled before"), "{edit_error}");
        assert_eq!(fs::read_to_string(&written).unwrap(), "original");
        assert_eq!(fs::read_to_string(&edited).unwrap(), "alpha beta");
    }

    pub(crate) async fn execute(
        tool: &dyn Tool,
        args: serde_json::Value,
        ctx: &ExecutionContext,
    ) -> Result<String> {
        Ok(tool
            .execute(
                &args.to_string(),
                ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .map(|output| output.content)?)
    }

    /// Seed the read ledger the way a caller must before editing: `edit_file`
    /// refuses a path this session has not read whole, so a test that sets up
    /// content with `fs::write` has to hand the tool the same evidence a model
    /// would have. Call it again after any out-of-band `fs::write`, which moves
    /// the digest and makes the ledger entry stale on purpose.
    pub(crate) async fn read_whole(ctx: &ExecutionContext, path: &Path) {
        execute(
            &ReadFileTool,
            serde_json::json!({ "absolute_path": path, "force": true }),
            ctx,
        )
        .await
        .unwrap();
    }

    fn acquire_for_test(lock: &MutationMutex, writer: &WriterId) -> MutationGuard {
        lock.acquire(
            writer,
            Instant::now(),
            Duration::from_secs(1),
            &CancellationToken::new(),
            None,
            "test-path",
        )
        .unwrap()
    }

    fn mutation_lock_for_test(path: &Path) -> MutationMutex {
        mutation_lock(&fs::canonicalize(path).expect("test lock target must exist"))
    }

    pub(crate) fn fs_tool_registry() -> crate::tools::ToolRegistry {
        let mut registry = crate::tools::ToolRegistry::new();
        registry.add(Arc::new(ReadFileTool));
        registry.add(Arc::new(WriteFileTool));
        registry.add(Arc::new(edit::EditFileTool));
        registry
    }

    pub(crate) async fn execute_registered(
        registry: &crate::tools::ToolRegistry,
        name: &str,
        args: serde_json::Value,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<String> {
        registry
            .execute_call(
                &crate::providers::ToolCall {
                    id: crate::providers::ToolCallId::from("test-call"),
                    name: name.to_string(),
                    args: args.to_string().into(),
                },
                ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .map(|output| output.content)
    }

    fn test_subagent_id() -> crate::identity::SubagentId {
        crate::identity::SubagentId::try_from("sa_0123456789abcdef0123456789abcdef")
            .expect("test id is canonical")
    }

    /// The leak the sweep exists to stop: as first written, every path ever
    /// mutated retained an entry for the life of the process. An entry no
    /// caller holds is swept, so mutating many paths in sequence costs one
    /// entry, not one per path.
    #[test]
    fn a_released_mutation_lock_is_not_retained() {
        let locks = MutationLocks::default();

        for index in 0..64 {
            let lock = locks.acquire(Path::new(&format!("/tmp/file-{index}")));
            let _guard = acquire_for_test(&lock, &WriterId::Root);
        }

        assert_eq!(locks.len(), 1, "only the last acquisition should remain");
    }

    /// A lock still held is not swept out from under its holder by a concurrent
    /// acquisition of another path, and one path resolves to one lock for as
    /// long as it is held — which is what makes a second writer block on the
    /// first.
    #[test]
    fn a_held_mutation_lock_survives_another_acquisition() {
        let locks = MutationLocks::default();
        let held = locks.acquire(Path::new("/tmp/held"));
        let _guard = acquire_for_test(&held, &WriterId::Root);

        let other = locks.acquire(Path::new("/tmp/other"));

        assert_eq!(locks.len(), 2);
        assert!(Arc::ptr_eq(
            &held.0,
            &locks.acquire(Path::new("/tmp/held")).0
        ));
        assert!(!Arc::ptr_eq(&held.0, &other.0));
    }

    #[test]
    fn a_free_path_is_not_acquired_after_the_batch_deadline() {
        let first = MutationMutex::default();
        let second = MutationMutex::default();
        let writer = WriterId::Root;
        let cancel = CancellationToken::new();
        let started_at = Instant::now();
        let _first_guard = first
            .acquire(
                &writer,
                started_at,
                Duration::from_millis(20),
                &cancel,
                None,
                "first",
            )
            .unwrap();
        let expired_start = started_at
            .checked_sub(Duration::from_millis(21))
            .expect("the monotonic clock has sufficient history");

        let error = second
            .acquire(
                &writer,
                expired_start,
                Duration::from_millis(20),
                &cancel,
                None,
                "second",
            )
            .unwrap_err();

        assert!(matches!(
            error,
            MutationLockError::DeadlineElapsed { path } if path == "second"
        ));
    }

    #[tokio::test]
    async fn write_and_edit_lock_timeouts_report_the_holder() {
        let (root, ctx) = context_with_lock_timeout(4096, 4096, Duration::from_millis(40));
        let write_path = root.path().join("write.txt");
        let edit_path = root.path().join("edit.txt");
        fs::write(&write_path, "original").unwrap();
        fs::write(&edit_path, "alpha beta").unwrap();
        read_whole(&ctx, &edit_path).await;
        let holder = WriterId::Subagent(test_subagent_id());
        let write_lock = mutation_lock_for_test(&write_path);
        let edit_lock = mutation_lock_for_test(&edit_path);
        let write_guard = acquire_for_test(&write_lock, &holder);
        let registry = fs_tool_registry();
        let write_error = execute_registered(
            &registry,
            "write_file",
            serde_json::json!({
                "absolute_path": write_path,
                "content": "replacement",
                "expected_sha256": sha256_bytes(b"original")
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        drop(write_guard);
        assert!(
            write_error.contains("timed out waiting to mutate"),
            "{write_error}"
        );
        assert!(
            write_error.contains(holder.to_string().as_str()),
            "{write_error}"
        );
        assert_eq!(fs::read_to_string(&write_path).unwrap(), "original");

        let edit_guard = acquire_for_test(&edit_lock, &holder);
        let edit_error = execute_registered(
            &registry,
            "edit_file",
            serde_json::json!({
                "absolute_path": edit_path,
                "edits": [{"old_text": "alpha", "new_text": "ALPHA"}]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        drop(edit_guard);
        assert!(
            edit_error.contains("timed out waiting to mutate"),
            "{edit_error}"
        );
        assert!(
            edit_error.contains(holder.to_string().as_str()),
            "{edit_error}"
        );
        assert_eq!(fs::read_to_string(&edit_path).unwrap(), "alpha beta");
    }

    #[tokio::test]
    async fn cancelling_a_waiter_stops_it_before_any_write() {
        let (root, mut ctx) = context_with_lock_timeout(4096, 4096, Duration::from_secs(5));
        let path = root.path().join("blocked.txt");
        fs::write(&path, "original").unwrap();
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(1);
        ctx.set_mutation_progress_observer(move |update| {
            if let crate::tools::context::MutationLockUpdate::Waiting(contention) = update {
                assert!(progress_tx.try_send(contention).is_ok());
            }
        });
        let lock = mutation_lock_for_test(&path);
        let held = acquire_for_test(&lock, &WriterId::Subagent(test_subagent_id()));
        let ctx = Arc::new(ctx);
        let registry = fs_tool_registry();
        let call_registry = registry.clone();
        let call_context = Arc::clone(&ctx);
        let call = crate::providers::ToolCall {
            id: "blocked-write".into(),
            name: "write_file".to_string(),
            args: serde_json::json!({
                "absolute_path": path,
                "content": "replacement",
                "expected_sha256": sha256_bytes(b"original")
            })
            .to_string()
            .into(),
        };
        let call_task = tokio::spawn(async move {
            call_registry
                .execute_call(
                    &call,
                    &call_context,
                    crate::tools::ExecutionGrant::sandboxed(),
                )
                .await
        });
        let contention = tokio::time::timeout(Duration::from_secs(1), progress_rx.recv())
            .await
            .expect("the waiter should report contention")
            .expect("the observer remains connected");
        assert_eq!(contention.path, "blocked.txt");

        ctx.mutations().token().cancel();
        let error = tokio::time::timeout(Duration::from_millis(200), call_task)
            .await
            .expect("cancellation should stop lock waiting promptly")
            .unwrap()
            .unwrap_err()
            .to_string();
        drop(held);

        assert!(error.contains("cancelled while waiting"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }

    #[tokio::test]
    async fn waiting_on_one_path_does_not_block_a_different_path() {
        let (root, ctx) = context_with_lock_timeout(4096, 4096, Duration::from_millis(40));
        let held_path = root.path().join("held.txt");
        let free_path = root.path().join("free.txt");
        fs::write(&held_path, "held").unwrap();
        let lock = mutation_lock_for_test(&held_path);
        let held = acquire_for_test(&lock, &WriterId::Subagent(test_subagent_id()));

        execute_registered(
            &fs_tool_registry(),
            "write_file",
            serde_json::json!({"absolute_path": free_path, "content": "free"}),
            &ctx,
        )
        .await
        .expect("a different path has an independent lock");

        drop(held);
        assert_eq!(fs::read_to_string(free_path).unwrap(), "free");
    }

    #[tokio::test]
    async fn permanently_closed_mutation_admission_rejects_the_filesystem_tool() {
        let (root, ctx) = context_with_lock_timeout(4096, 4096, Duration::from_secs(1));
        let path = root.path().join("closed.txt");
        let edit_path = root.path().join("closed-edit.txt");
        fs::write(&edit_path, "before").unwrap();
        let mutations = ctx.mutations().clone();
        mutations.close_admission();

        let error = execute_registered(
            &fs_tool_registry(),
            "write_file",
            serde_json::json!({"absolute_path": path, "content": "must not land"}),
            &ctx,
        )
        .await
        .expect_err("closed admission must fail before the worker is registered")
        .to_string();
        assert!(
            error.contains("filesystem mutation admission is closed"),
            "{error}"
        );
        assert!(!root.path().join("closed.txt").exists());

        let edit_error = execute_registered(
            &fs_tool_registry(),
            "edit_file",
            serde_json::json!({
                "absolute_path": edit_path,
                "edits": [{"old_text": "before", "new_text": "after"}]
            }),
            &ctx,
        )
        .await
        .expect_err("edit admission must fail before the worker is registered")
        .to_string();
        assert!(
            edit_error.contains("filesystem mutation admission is closed"),
            "{edit_error}"
        );
        assert_eq!(fs::read_to_string(&edit_path).unwrap(), "before");

        mutations.settle().await;
        assert!(mutations.spawn(|| ()).is_err());
    }

    #[tokio::test]
    async fn agent_runner_runtime_context_emits_progress_with_the_holder() {
        let (root, ctx) = context_with_lock_timeout(4096, 4096, Duration::from_millis(40));
        let path = root.path().join("runtime.txt");
        fs::write(&path, "original").unwrap();
        let registry = fs_tool_registry();
        execute_registered(
            &registry,
            "read_file",
            serde_json::json!({"absolute_path": path, "force": true}),
            &ctx,
        )
        .await
        .unwrap();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let (input_tx, _input_rx) = tokio::sync::mpsc::channel(1);
        let runner = crate::agent::AgentRunner::new(
            Arc::new(crate::history::History::in_memory().await.unwrap()),
            crate::providers::LlmProviderRegistry::new(),
            registry.clone(),
            ctx,
            event_tx,
            input_tx,
            Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "unused".to_string(),
                system_prompt: "test".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        );
        let holder = WriterId::Subagent(test_subagent_id());
        let lock = mutation_lock_for_test(&path);
        let held = acquire_for_test(&lock, &holder);

        let error = execute_registered(
            &registry,
            "write_file",
            serde_json::json!({
                "absolute_path": path,
                "content": "replacement",
                "expected_sha256": sha256_bytes(b"original")
            }),
            runner.execution_context(),
        )
        .await
        .unwrap_err()
        .to_string();
        let event = event_rx
            .recv()
            .await
            .expect("the runner progress sink emits contention");
        drop(held);

        assert!(error.contains(&holder.to_string()), "{error}");
        match event {
            crate::agent::AgentEvent::Progress(detail) => {
                assert!(detail.contains(&holder.to_string()), "{detail}");
                assert!(detail.contains("runtime.txt"), "{detail}");
            }
            other => panic!("expected mutation progress, received {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_full_runtime_event_channel_does_not_extend_lock_wait() {
        let (root, ctx) = context_with_lock_timeout(4096, 4096, Duration::from_millis(40));
        let path = root.path().join("full-channel.txt");
        fs::write(&path, "original").unwrap();
        let registry = fs_tool_registry();
        execute_registered(
            &registry,
            "read_file",
            serde_json::json!({"absolute_path": path, "force": true}),
            &ctx,
        )
        .await
        .unwrap();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(1);
        event_tx
            .send(crate::agent::AgentEvent::Notice(
                "already queued".to_string(),
            ))
            .await
            .unwrap();
        let (input_tx, _input_rx) = tokio::sync::mpsc::channel(1);
        let runner = crate::agent::AgentRunner::new(
            Arc::new(crate::history::History::in_memory().await.unwrap()),
            crate::providers::LlmProviderRegistry::new(),
            registry.clone(),
            ctx,
            event_tx,
            input_tx,
            Arc::new(crate::agent::AgentSpec {
                name: "test".to_string(),
                provider: "unused".to_string(),
                system_prompt: "test".to_string(),
                tools: crate::agent::ToolFilter::All,
                budget: crate::agent::PromptTurnBudget::default(),
                max_history_bytes: None,
            }),
        );
        let lock = mutation_lock_for_test(&path);
        let held = acquire_for_test(&lock, &WriterId::Subagent(test_subagent_id()));

        let error = tokio::time::timeout(
            Duration::from_millis(250),
            execute_registered(
                &registry,
                "write_file",
                serde_json::json!({
                    "absolute_path": path,
                    "content": "replacement",
                    "expected_sha256": sha256_bytes(b"original")
                }),
                runner.execution_context(),
            ),
        )
        .await
        .expect("full channel backpressure must not block mutation acquisition")
        .unwrap_err()
        .to_string();
        let queued = event_rx.recv().await.unwrap();
        drop(held);

        assert!(error.contains("timed out waiting to mutate"), "{error}");
        assert!(matches!(queued, crate::agent::AgentEvent::Notice(_)));
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
    }

    #[tokio::test]
    async fn multi_file_edit_locks_sorted_paths_and_reports_its_blocked_path() {
        let (root, mut ctx) = context_with_lock_timeout(4096, 4096, Duration::from_secs(2));
        let first = root.path().join("a.txt");
        let second = root.path().join("z.txt");
        fs::write(&first, "alpha").unwrap();
        fs::write(&second, "alpha").unwrap();
        read_whole(&ctx, &first).await;
        read_whole(&ctx, &second).await;
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(2);
        ctx.set_mutation_progress_observer(move |update| {
            if let crate::tools::context::MutationLockUpdate::Waiting(contention) = update {
                assert!(progress_tx.try_send(contention).is_ok());
            }
        });
        let second_lock = mutation_lock_for_test(&second);
        let held = acquire_for_test(&second_lock, &WriterId::Subagent(test_subagent_id()));
        let ctx = Arc::new(ctx);
        let registry = fs_tool_registry();
        let call_registry = registry.clone();
        let call_context = Arc::clone(&ctx);
        let call = crate::providers::ToolCall {
            id: "multi-edit".into(),
            name: "edit_file".to_string(),
            args: serde_json::json!({
                "files": [
                    {"absolute_path": second, "edits": [{"old_text": "alpha", "new_text": "ALPHA"}]},
                    {"absolute_path": first, "edits": [{"old_text": "alpha", "new_text": "ALPHA"}]}
                ]
            })
            .to_string()
            .into(),
        };
        let call_task = tokio::spawn(async move {
            call_registry
                .execute_call(
                    &call,
                    &call_context,
                    crate::tools::ExecutionGrant::sandboxed(),
                )
                .await
        });
        let contention = tokio::time::timeout(Duration::from_secs(1), progress_rx.recv())
            .await
            .expect("the batch should wait on its second sorted path")
            .expect("the observer remains connected");
        assert_eq!(contention.path, "z.txt");

        let earlier_lock = mutation_lock_for_test(&first);
        let order_error = earlier_lock
            .acquire(
                &WriterId::Subagent(test_subagent_id()),
                Instant::now(),
                Duration::from_millis(40),
                &CancellationToken::new(),
                None,
                "a.txt",
            )
            .unwrap_err();
        assert!(matches!(
            order_error,
            MutationLockError::TimedOut {
                holder: WriterId::Root,
                ..
            }
        ));
        drop(held);
        call_task
            .await
            .unwrap()
            .expect("the batch proceeds once its last path is released");
        assert_eq!(fs::read_to_string(first).unwrap(), "ALPHA");
        assert_eq!(fs::read_to_string(second).unwrap(), "ALPHA");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_file_edit_uses_one_deadline_for_the_whole_batch() {
        let timeout = Duration::from_secs(4);
        let (root, mut ctx) = context_with_lock_timeout(4096, 4096, timeout);
        let first = root.path().join("a.txt");
        let second = root.path().join("z.txt");
        fs::write(&first, "alpha").unwrap();
        fs::write(&second, "alpha").unwrap();
        read_whole(&ctx, &first).await;
        read_whole(&ctx, &second).await;
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(2);
        ctx.set_mutation_progress_observer(move |update| {
            if let crate::tools::context::MutationLockUpdate::Waiting(contention) = update {
                assert!(progress_tx.try_send(contention).is_ok());
            }
        });
        let first_lock = mutation_lock_for_test(&first);
        let second_lock = mutation_lock_for_test(&second);
        let first_guard = acquire_for_test(&first_lock, &WriterId::Subagent(test_subagent_id()));
        let second_holder = WriterId::Subagent(
            crate::identity::SubagentId::try_from("sa_abcdef0123456789abcdef0123456789").unwrap(),
        );
        let second_guard = acquire_for_test(&second_lock, &second_holder);
        let registry = fs_tool_registry();
        let call_registry = registry.clone();
        let call_context = Arc::new(ctx);
        let task_context = Arc::clone(&call_context);
        let call = crate::providers::ToolCall {
            id: "multi-edit-deadline".into(),
            name: "edit_file".to_string(),
            args: serde_json::json!({
                "files": [
                    {"absolute_path": second, "edits": [{"old_text": "alpha", "new_text": "ALPHA"}]},
                    {"absolute_path": first, "edits": [{"old_text": "alpha", "new_text": "ALPHA"}]}
                ]
            })
            .to_string()
            .into(),
        };
        let task = tokio::spawn(async move {
            call_registry
                .execute_call(
                    &call,
                    &task_context,
                    crate::tools::ExecutionGrant::sandboxed(),
                )
                .await
        });

        let first_contention = tokio::time::timeout(Duration::from_secs(1), progress_rx.recv())
            .await
            .expect("the batch should wait for its first sorted path")
            .expect("the observer remains connected");
        assert_eq!(first_contention.path, "a.txt");
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        drop(first_guard);

        let second_contention = tokio::time::timeout(Duration::from_secs(1), progress_rx.recv())
            .await
            .expect("the batch should proceed to its second sorted path")
            .expect("the observer remains connected");
        assert_eq!(second_contention.path, "z.txt");
        tokio::time::sleep(Duration::from_millis(2_400)).await;
        drop(second_guard);

        let error = task.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("timed out waiting to mutate"), "{error}");
        assert!(error.contains(&second_holder.to_string()), "{error}");
        assert_eq!(fs::read_to_string(first).unwrap(), "alpha");
        assert_eq!(fs::read_to_string(second).unwrap(), "alpha");
    }

    #[tokio::test]
    async fn aborted_async_wrapper_does_not_release_a_blocking_mutation_guard() {
        let lock = mutation_lock(Path::new("/tmp/aborted-wrapper-guard"));
        let worker_lock = lock.clone();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let supervisor = crate::tools::MutationSupervisor::default();
        let worker = supervisor
            .spawn(move || {
                let _guard = worker_lock
                    .acquire(
                        &WriterId::Root,
                        Instant::now(),
                        Duration::from_secs(1),
                        &CancellationToken::new(),
                        None,
                        "aborted-wrapper-guard",
                    )
                    .unwrap();
                acquired_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .expect("mutation admission is open in this fixture");
        let wrapper = tokio::spawn(worker);
        tokio::task::spawn_blocking(move || acquired_rx.recv_timeout(Duration::from_secs(1)))
            .await
            .unwrap()
            .expect("the blocking worker acquired its guard");
        wrapper.abort();
        assert!(wrapper.await.unwrap_err().is_cancelled());

        let error = lock
            .acquire(
                &WriterId::Subagent(test_subagent_id()),
                Instant::now(),
                Duration::from_millis(30),
                &CancellationToken::new(),
                None,
                "aborted-wrapper-guard",
            )
            .unwrap_err();
        assert!(matches!(
            error,
            MutationLockError::TimedOut {
                holder: WriterId::Root,
                ..
            }
        ));
        release_tx.send(()).unwrap();
        supervisor.settle().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborting_an_actual_write_call_keeps_the_worker_guard_until_commit() {
        let (root, ctx) = context_with_lock_timeout(4096, 4096, Duration::from_millis(120));
        let path = root.path().join("aborted-tool-call.txt");
        fs::write(&path, "original").unwrap();
        let mut checkpoint = MutationTestCheckpoint::install(&path);
        let registry = fs_tool_registry();
        let call_context = Arc::new(ctx);
        let task_context = Arc::clone(&call_context);
        let call_registry = registry.clone();
        let task_path = path.clone();
        let task = tokio::spawn(async move {
            execute_registered(
                &call_registry,
                "write_file",
                serde_json::json!({
                    "absolute_path": task_path,
                    "content": "replacement",
                    "expected_sha256": sha256_bytes(b"original")
                }),
                &task_context,
            )
            .await
        });

        checkpoint.wait_until_entered();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        let error = tokio::time::timeout(
            Duration::from_secs(1),
            execute_registered(
                &registry,
                "write_file",
                serde_json::json!({
                    "absolute_path": path,
                    "content": "second writer",
                    "expected_sha256": sha256_bytes(b"original")
                }),
                &call_context,
            ),
        )
        .await
        .expect("the real lock waiter must finish within the configured timeout")
        .unwrap_err()
        .to_string();
        assert!(error.contains("timed out waiting to mutate"), "{error}");
        assert!(error.contains("root agent"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");

        checkpoint.release();
        call_context.mutations().settle().await;
        assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
    }

    /// The property the per-path lock exists for, and the one thing the lock's
    /// own unit tests cannot show: two concurrent `edit_file` calls on one path
    /// must not lose an update.
    ///
    /// Each edit is a read-modify-write of the whole file. Unserialized, both
    /// read the same original bytes and the second write clobbers the first, so
    /// exactly one of the two replacements survives. Serialized, both land.
    ///
    /// Written against the tools rather than against `MutationLocks`, because
    /// a table that handed out a distinct mutex per caller would still pass
    /// every test that only inspects the table.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_edits_to_one_path_do_not_lose_an_update() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("contended.txt");

        // Repeated because the interleaving is not deterministic: one attempt
        // that happened to serialize by luck would pass without the lock.
        for attempt in 0..24 {
            std::fs::write(&path, "AAA BBB").unwrap();
            // `edit_file` refuses a path this session has not read, and the
            // direct write above moved the digest out from under the previous
            // attempt's ledger entry.
            read_whole(&ctx, &path).await;
            let target = path.to_string_lossy().to_string();

            let first = execute(
                &edit::EditFileTool,
                serde_json::json!({
                    "absolute_path": target,
                    "edits": [{ "old_text": "AAA", "new_text": "XXX" }],
                }),
                &ctx,
            );
            let second = execute(
                &edit::EditFileTool,
                serde_json::json!({
                    "absolute_path": target,
                    "edits": [{ "old_text": "BBB", "new_text": "YYY" }],
                }),
                &ctx,
            );
            let (first, second) = tokio::join!(first, second);
            first.unwrap_or_else(|error| panic!("attempt {attempt}: first edit: {error}"));
            second.unwrap_or_else(|error| panic!("attempt {attempt}: second edit: {error}"));

            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "XXX YYY",
                "attempt {attempt}: one edit was lost to the other"
            );
        }
    }

    #[tokio::test]
    async fn mutations_report_a_workspace_relative_path_and_a_unified_diff() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("nested/file.txt");
        let created = execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "alpha\nbeta\n", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();
        let created: serde_json::Value = serde_json::from_str(&created).unwrap();
        assert_eq!(created["path"], "nested/file.txt");
        assert_eq!(created["lines_added"], 2);
        assert_eq!(created["lines_removed"], 0);
        assert_eq!(created["diff_truncated"], false);
        assert!(created["diff"].as_str().unwrap().contains("+alpha"));

        let edited = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "beta", "new_text": "gamma" }]
            }),
            &ctx,
        )
        .await
        .unwrap();
        let edited: serde_json::Value = serde_json::from_str(&edited).unwrap();
        assert_eq!(edited["operation"], "edit");
        assert_eq!(edited["replacement_count"], 1);
        assert_eq!(
            (
                edited["lines_added"].clone(),
                edited["lines_removed"].clone()
            ),
            (1.into(), 1.into())
        );
        let diff = edited["diff"].as_str().unwrap();
        assert!(diff.contains("-beta"), "{diff}");
        assert!(diff.contains("+gamma"), "{diff}");
        // Untouched lines appear as context, never as changes.
        assert!(diff.contains(" alpha"), "{diff}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_mutations_with_one_digest_cannot_both_succeed() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "base").unwrap();
        let digest = sha256_file(&path).unwrap();
        let args = |suffix: &str| {
            serde_json::json!({
                "absolute_path": path, "content": suffix, "mode": "append",
                "expected_sha256": digest
            })
            .to_string()
        };
        let first_args = args("-one");
        let second_args = args("-two");
        let (first, second) = tokio::join!(
            WriteFileTool.execute(&first_args, &ctx, crate::tools::ExecutionGrant::sandboxed()),
            WriteFileTool.execute(
                &second_args,
                &ctx,
                crate::tools::ExecutionGrant::sandboxed()
            )
        );
        assert_ne!(first.is_ok(), second.is_ok());
    }

    /// A rename that landed must never be reported as one that did not.
    ///
    /// `commit` fsyncs the parent directory *after* persisting the temporary
    /// over the target. That fsync opening the directory can fail on its own,
    /// and the file has already changed by then — so classifying it as "not
    /// applied" tells the model to re-read a file it already wrote, and drops
    /// it from `commit_all`'s list of what landed.
    ///
    /// Driven through the real `stage`/`commit_all` pair rather than by
    /// constructing a `CommitFailure`: what is under test is that the caller
    /// honours the distinction, so supplying the variant would assume it. The
    /// parent is left writable and executable but unreadable, which is exactly
    /// the split that lets `rename` succeed and `File::open` fail.
    #[cfg(unix)]
    #[test]
    fn a_rename_that_landed_is_reported_as_applied_even_if_the_dir_fsync_fails() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().unwrap();
        let workspace = fs::canonicalize(root.path()).unwrap();
        let directory = workspace.join("sub");
        fs::create_dir(&directory).unwrap();
        let first = directory.join("first");
        let second = directory.join("second");
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();

        // Probe the environment *before* the real attempt, so "the failure did
        // not happen" can never be read as "the guard held". Under root, or on
        // a filesystem that ignores the mode bits, opening an unreadable
        // directory still succeeds and this test cannot induce its condition;
        // that is a skip, and it is decided here rather than inferred from the
        // outcome of the thing under test.
        let probe = workspace.join("probe");
        fs::create_dir(&probe).unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o300)).unwrap();
        let enforced = File::open(&probe).is_err();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            eprintln!("skipped: this environment does not enforce directory read permission");
            return;
        }

        let staged = vec![
            stage(&first, b"ONE", None, false, &unprotected(&workspace), None).unwrap(),
            stage(&second, b"TWO", None, false, &unprotected(&workspace), None).unwrap(),
        ];
        // Write + execute, no read: rename works, opening the directory does not.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o300)).unwrap();
        let outcome = commit_all(staged);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();

        // The probe said the condition is inducible, so a success here is the
        // defect — not an environment to shrug at.
        let report = format!(
            "{:#}",
            outcome.expect_err("the parent fsync was expected to fail but commit_all succeeded")
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "ONE", "{report}");
        assert!(
            report.contains(&first.display().to_string()),
            "the first file landed and must be named as applied: {report}"
        );
        assert!(
            report.contains("not rolled back"),
            "the failure must be reported as a partial commit: {report}"
        );
    }
}
