//! Filesystem tools, and the machinery they share.
//!
//! One module per tool — [`read`], [`write`], [`edit`], [`list`] — over the common
//! guarantees that make a mutation safe: a per-path lock, a re-validation of
//! the target against the workspace immediately before the rename, and the
//! digest check that turns a stale edit into an error instead of a silent
//! overwrite. Those live here because the invariant is shared, not per-tool.
//!
//! # What the path checks do not guarantee
//!
//! Every check here resolves a *pathname* and then acts on that pathname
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
use tempfile::NamedTempFile;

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
/// `cancel` was the argument that pushed the parameter lists past readable.
pub(crate) struct MutationEnv {
    pub(crate) limit: usize,
    pub(crate) ledger: crate::tools::context::ReadLedgerHandle,
    pub(crate) changes: crate::tools::session_changes::ChangeLedgerHandle,
    /// Cancelled when the prompt turn is halted; checked immediately before
    /// the irreversible step. See `MutationSupervisor`.
    pub(crate) cancel: tokio_util::sync::CancellationToken,
}

impl MutationEnv {
    pub(crate) fn from_context(ctx: &crate::tools::ExecutionContext) -> Self {
        Self {
            limit: ctx.policy().max_file_bytes(),
            ledger: ctx.read_ledger_handle(),
            changes: ctx.change_handle(),
            cancel: ctx.mutations().token(),
        }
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
}

/// Write `content` beside `target` and check everything that guards the rename.
///
/// The digest check lands here rather than in `commit` on purpose: it is the
/// expensive part (it rehashes the file) and the part that can legitimately
/// fail, so it belongs in the phase that is allowed to.
fn stage<'a>(
    target: &'a Path,
    content: &[u8],
    permissions: Option<fs::Permissions>,
    create_new: bool,
    workspace: &Path,
    expected_sha256: Option<&str>,
) -> Result<Staged<'a>> {
    let parent = target.parent().context("target has no parent directory")?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(content)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.as_file().sync_all()?;
    revalidate_target(workspace, target)?;
    check_expected_digest(target, expected_sha256)?;
    Ok(Staged {
        target,
        temporary,
        create_new,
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
        // Past this point the rename has landed and the target has changed.
        // Anything that fails from here is a durability problem, never an
        // "it did not happen" — reporting it as the latter tells the model to
        // re-read a file it already changed.
        #[cfg(unix)]
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                CommitFailure::AppliedNotDurable(anyhow::Error::new(error).context(
                    "the rename landed but the parent directory could not be fsynced; the new \
                     content is visible but may not survive a power loss",
                ))
            })?;
        #[cfg(not(unix))]
        let _ = parent;
        Ok(())
    }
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
    workspace: &Path,
    expected_sha256: Option<&str>,
) -> Result<()> {
    stage(
        target,
        content,
        permissions,
        create_new,
        workspace,
        expected_sha256,
    )?
    // The single-file path has nothing to report a partial commit *against*,
    // so both failure kinds collapse to the error here; the distinction only
    // buys anything for a batch.
    .commit()
    .map_err(CommitFailure::into_error)
}

fn revalidate_target(workspace: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().context("target has no parent")?;
    let canonical_parent = fs::canonicalize(parent)
        .with_context(|| format!("unable to resolve target parent {}", parent.display()))?;
    ensure!(
        canonical_parent.starts_with(workspace),
        "target parent resolves outside workspace"
    );
    let expected = canonical_parent.join(target.file_name().context("target has no file name")?);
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
fn check_expected_digest(path: &Path, expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected {
        let actual = sha256_file(path)?;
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
/// caller's copy of the digest. Two incident failures were single adjacent
/// transpositions of a correct digest; both were reported as concurrent edits,
/// and both sent the agent looking for a writer that did not exist.
///
/// `known` is the ledger's digest for the path, read under the same mutation
/// lock as `path` itself, so "unchanged" is a claim about one instant.
fn check_expected_digest_preflight(
    path: &Path,
    expected: Option<&str>,
    known: Option<&str>,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = sha256_file(path)?;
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

fn sha256_file(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(File::open(path)?);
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
fn read_within_limit(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "file exceeds maximum size of {limit} bytes"
    );
    Ok(bytes)
}

/// The exclusion one in-place file mutation holds against another on the same
/// path. Handed out by [`MutationLocks::acquire`] and locked by the caller.
type MutationMutex = Arc<Mutex<()>>;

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
        // from under one. Without this the map only ever grew, retaining an
        // entry for every path ever mutated for the life of the process.
        // O(n) per acquisition, where n is bounded by the mutations in flight
        // plus those since the last sweep — a handful.
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(path.to_path_buf()).or_default())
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

    /// Shared by every tool's test module: a workspace plus a policy whose
    /// output and file limits are set per test.
    pub(crate) fn context(output: usize, file: usize) -> (TempDir, ExecutionContext) {
        let root = TempDir::new().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(1), output, Vec::new())
            .unwrap()
            .with_max_file_bytes(file)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        (root, ctx)
    }

    /// R08. A cancelled turn must not leave a rename behind it.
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

    /// The leak the sweep exists to stop: as first written, every path ever
    /// mutated retained an entry for the life of the process. An entry no
    /// caller holds is swept, so mutating many paths in sequence costs one
    /// entry, not one per path.
    #[test]
    fn a_released_mutation_lock_is_not_retained() {
        let locks = MutationLocks::default();

        for index in 0..64 {
            let lock = locks.acquire(Path::new(&format!("/tmp/file-{index}")));
            let _guard = lock.lock().unwrap();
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
        let _guard = held.lock().unwrap();

        let other = locks.acquire(Path::new("/tmp/other"));

        assert_eq!(locks.len(), 2);
        assert!(Arc::ptr_eq(&held, &locks.acquire(Path::new("/tmp/held"))));
        assert!(!Arc::ptr_eq(&held, &other));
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
    /// constructing a `CommitFailure`: the defect was that the caller ignored
    /// the distinction, so supplying the variant would assume the answer. The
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
            stage(&first, b"ONE", None, false, &workspace, None).unwrap(),
            stage(&second, b"TWO", None, false, &workspace, None).unwrap(),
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
