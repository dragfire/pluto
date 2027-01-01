use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use crate::access::{
    ExternalAccessMode, ReadScopeDisplay, contains, lies_in_any, normalize_protected_root,
    normalize_protected_roots,
};
use crate::identity::{SubagentId, WriterId};
use crate::pinned::{EntryKind, FileIdentity};

use super::TouchedFile;
use super::background::BackgroundCommandManager;
use super::external::{
    Anchor, CanonicalTarget, ExternalOperation, ExternalPath, ExternalReadGrant,
    ExternalReadScopes, PathAccess,
};
use super::lookup::PathLookups;
use super::plan::{PlanLedger, PlanLedgerHandle};
use super::reach::ApprovedFile;
use super::sandbox::{ExternalRunnerConfig, SandboxBackend, credential_paths};
use super::session_changes::{ChangeLedger, ChangeLedgerHandle};

const DEFAULT_MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum time a tracked filesystem mutation waits for a path lock by default.
pub const DEFAULT_MUTATION_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// The static policy for calls that require host execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Ask the user before every call unless a live session grant covers it.
    #[default]
    Ask,
    /// Resolve every host-approval requirement without prompting.
    AutoApprove,
}

#[derive(Debug, Clone)]
pub struct ExecutionPolicy {
    command_timeout: Duration,
    mutation_lock_timeout: Duration,
    max_output_bytes: usize,
    max_file_bytes: usize,
    /// Shared with every clone, like `approval`, because a provider added
    /// mid-session starts reading a credential that the policy built at launch
    /// does not hide. See [`Self::exclude_environment`].
    excluded_environment: Arc<RwLock<BTreeSet<String>>>,
    sandbox: SandboxBackend,
    approval: Arc<RwLock<ApprovalPolicy>>,
}

impl ExecutionPolicy {
    pub fn new(
        command_timeout: Duration,
        max_output_bytes: usize,
        excluded_environment: Vec<String>,
    ) -> Result<Self> {
        anyhow::ensure!(
            !command_timeout.is_zero(),
            "command timeout must be positive"
        );
        anyhow::ensure!(
            max_output_bytes >= 256,
            "maximum output must be at least 256 bytes"
        );
        Ok(Self {
            command_timeout,
            mutation_lock_timeout: DEFAULT_MUTATION_LOCK_TIMEOUT,
            max_output_bytes,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            excluded_environment: Arc::new(RwLock::new(excluded_environment.into_iter().collect())),
            sandbox: SandboxBackend::Unavailable,
            approval: Arc::new(RwLock::new(ApprovalPolicy::Ask)),
        })
    }

    pub fn with_max_file_bytes(mut self, max_file_bytes: usize) -> Result<Self> {
        anyhow::ensure!(max_file_bytes > 0, "maximum file size must be positive");
        self.max_file_bytes = max_file_bytes;
        Ok(self)
    }

    /// Set the maximum time spent acquiring the filesystem mutation locks.
    pub fn with_mutation_lock_timeout(mut self, timeout: Duration) -> Result<Self> {
        anyhow::ensure!(!timeout.is_zero(), "mutation lock timeout must be positive");
        self.mutation_lock_timeout = timeout;
        Ok(self)
    }

    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    pub fn mutation_lock_timeout(&self) -> Duration {
        self.mutation_lock_timeout
    }

    pub fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    pub fn max_file_bytes(&self) -> usize {
        self.max_file_bytes
    }

    /// The credential variables removed from every tool environment.
    ///
    /// Returns owned names rather than a slice: the set is shared and can grow
    /// while a tool is being spawned, so a borrow would either hold the lock
    /// across the spawn or hand out a stale view of it.
    pub fn excluded_environment(&self) -> Vec<String> {
        self.excluded_environment
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Hide additional credential variables from subsequent tool calls.
    ///
    /// Union only, deliberately: a name is never dropped. A reload can retire
    /// a provider whose request is still streaming, and the credential that
    /// request authenticates with must stay hidden until the process exits.
    /// Growth is bounded by the number of providers a session configures.
    ///
    /// Publish this *before* the registry that reads the new credential, or
    /// there is a window in which a provider is live and its variable is not
    /// yet hidden.
    pub fn exclude_environment(&self, names: impl IntoIterator<Item = String>) {
        self.excluded_environment
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(names);
    }

    /// Select the boundary for sandboxed commands.
    ///
    /// Taking the whole backend rather than an optional runner is what keeps
    /// "what confines this" a single classified value: every consumer matches
    /// it exhaustively, so a new platform cannot be silently missed at a call
    /// site that only asked "is a runner configured?".
    pub fn with_sandbox(mut self, sandbox: SandboxBackend) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Convenience for the configured-external-program case.
    pub fn with_external_runner(self, runner: ExternalRunnerConfig) -> Self {
        self.with_sandbox(SandboxBackend::External(runner))
    }

    pub fn sandbox(&self) -> &SandboxBackend {
        &self.sandbox
    }

    pub fn with_approval(self, approval: ApprovalPolicy) -> Self {
        *self
            .approval
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = approval;
        self
    }

    pub fn approval(&self) -> ApprovalPolicy {
        *self
            .approval
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Change the approval policy for subsequent tool-call resolution.
    ///
    /// The policy is shared by clones because the live runner and its
    /// execution context must observe a slash-command change without
    /// rebuilding the runner or interrupting an in-flight turn.
    pub fn set_approval(&self, approval: ApprovalPolicy) {
        *self
            .approval
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = approval;
    }
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(15),
            mutation_lock_timeout: DEFAULT_MUTATION_LOCK_TIMEOUT,
            max_output_bytes: 4_096,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            excluded_environment: Arc::new(RwLock::new(BTreeSet::new())),
            sandbox: SandboxBackend::Unavailable,
            approval: Arc::new(RwLock::new(ApprovalPolicy::Ask)),
        }
    }
}

/// What this session knows about one path.
///
/// Two facts, deliberately separate, because a single "has been read" bit
/// answers two different questions wrongly. `digest`/`lines` are *revision
/// evidence*: Pluto scanned the file through EOF and knows what it hashed to,
/// which is what makes an anchor-based mutation safe. `visible` is *content
/// visibility*: the complete current contents were actually delivered into the
/// conversation, which is the only thing that licenses answering a later read
/// with "unchanged since you read it" instead of the bytes.
///
/// A ranged read with `include_metadata` produces the first without the second.
/// Conflating them either blocks a legitimate edit or suppresses content the
/// model has never seen; the second is the worse failure, because it looks like
/// a successful read.
#[derive(Debug, Clone)]
pub struct ReadRecord {
    pub digest: String,
    pub lines: usize,
    pub visible: bool,
}

/// What a call establishes about a path when it records into the ledger.
///
/// Separate from [`ReadRecord`] because the *carried* case is not a value a
/// caller can state — it depends on what the ledger already held — so it cannot
/// be a bare `visible: bool` parameter without every call site reimplementing
/// the lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadEvidence<'a> {
    /// The complete current contents reached the model: a natural whole-file
    /// read, or a write whose full text the caller authored.
    Whole,
    /// Pluto walked the file to EOF and knows the revision, but the model was
    /// shown only part of it. `include_metadata` on a ranged read.
    ///
    /// This never *removes* visibility that the same bytes already had — a read
    /// cannot make the session forget what it was shown. It only declines to
    /// grant visibility the file does not already have, and loses it when the
    /// digest moved, because then the visible bytes are not these bytes.
    RevisionOnly,
    /// The caller authored the change and therefore knows the post-image as
    /// well as a read would have told it — but only as well as it knew the
    /// pre-image. Visibility carries forward rather than being claimed: an
    /// append to a file never read whole must not assert that the bytes it
    /// never saw are now visible.
    ///
    /// `pre_image` is the digest of what the mutation actually started from,
    /// and carrying is conditional on it matching what was visible. Without
    /// that check the carry is transitive through content nobody saw: read a
    /// file whole, let another process rewrite it, append — and the appended
    /// result would inherit visibility from a record describing bytes that are
    /// gone, so the next read answers "unchanged" and withholds the
    /// substitution. `expected_sha256` opens the same path through `edit_file`,
    /// since it satisfies the trust gate for content the session never read.
    Carried { pre_image: &'a str },
}

/// Paths already read whole in this session, keyed by canonical path.
///
/// Shared rather than owned because tool calls run concurrently and each gets
/// only `&ExecutionContext`; the ledger is the one piece of context that has to
/// accumulate across calls.
type ReadLedger = Arc<Mutex<HashMap<PathBuf, ReadRecord>>>;

/// The read ledger detached from its [`ExecutionContext`], so a blocking file
/// worker can consult and update it inside the mutation lock it already holds.
/// See [`ExecutionContext::read_ledger_handle`] for why that placement matters.
#[derive(Debug, Clone)]
pub struct ReadLedgerHandle(ReadLedger);

impl ReadLedgerHandle {
    fn ledger(&self) -> MutexGuard<'_, HashMap<PathBuf, ReadRecord>> {
        self.0.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("read ledger lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }

    pub fn previous_read(&self, path: &Path) -> Option<ReadRecord> {
        self.ledger().get(path).cloned()
    }

    pub fn note_read(&self, path: &Path, digest: String, lines: usize, evidence: ReadEvidence<'_>) {
        let mut ledger = self.ledger();
        let visible = resolve_visibility(ledger.get(path), &digest, evidence);
        ledger.insert(
            path.to_path_buf(),
            ReadRecord {
                digest,
                lines,
                visible,
            },
        );
    }
}

/// Whether the record a call is about to write claims whole-file visibility.
///
/// Free function rather than a method on either ledger type because both the
/// handle and the context write records and neither owns the rule.
///
/// `digest` is the revision being recorded, which `RevisionOnly` needs: without
/// it, a ranged `include_metadata` read of a file the session had just written
/// whole would erase its own visibility.
fn resolve_visibility(previous: Option<&ReadRecord>, digest: &str, evidence: ReadEvidence) -> bool {
    // Both non-`Whole` arms ask the same question — "is the content that was
    // visible the content this call is speaking about?" — and differ only in
    // which digest answers it: the one being recorded for a read that changed
    // nothing, the pre-image for a mutation that did.
    let carries_from = match evidence {
        ReadEvidence::Whole => return true,
        ReadEvidence::RevisionOnly => digest,
        ReadEvidence::Carried { pre_image } => pre_image,
    };
    previous
        .is_some_and(|record| record.visible && record.digest.eq_ignore_ascii_case(carries_from))
}

/// Tool-call ids whose result carries a re-fetchable artifact, keyed by the
/// id the provider assigned the call that produced it.
///
/// Populated by the runner right after a tool executes (from
/// `ToolOutput::metadata`), and consulted when a history trim elides a tool
/// result: the trim only ever learns *which call* it removed, never what the
/// call was for, so this is what lets `forget_call` turn a bare id into a
/// ledger entry to drop.
/// Every path one call's result vouches for.
///
/// A `Vec`, not a single path: `edit_file` refreshes the read ledger for every
/// file in a multi-file batch, so a ledger that could hold only one of them
/// left the rest authorized after a trim elided the result that showed them.
type ArtifactLedger = Arc<Mutex<HashMap<String, Vec<String>>>>;

/// The user's home directory and the credential stores in it.
#[derive(Debug, Clone)]
struct Home {
    directory: PathBuf,
    credentials: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct ExecutionContext {
    /// Private: holding a `&Path` to the root is not a capability over it, and
    /// a public field invited callers to build paths by concatenation instead
    /// of through the resolvers. See [`Self::workspace_root`].
    workspace_root: PathBuf,
    policy: ExecutionPolicy,
    read_roots: Vec<PathBuf>,
    protected_roots: Vec<PathBuf>,
    /// Without it, no external folder is read and no session scope is offered,
    /// because the credential stores to leave out are unknown.
    home: Option<Home>,
    external_access: ExternalAccessMode,
    read_scope_display: ReadScopeDisplay,
    read_scopes: ExternalReadScopes,
    lookups: PathLookups,
    read_ledger: ReadLedger,
    artifact_ledger: ArtifactLedger,
    changes: ChangeLedger,
    plan: PlanLedger,
    mutations: MutationSupervisor,
    background: BackgroundCommandManager,
    writer_id: WriterId,
    mutation_progress: Option<MutationProgressObserver>,
}

/// Provider-neutral information about one writer waiting on a tracked path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MutationLockContention {
    pub(crate) path: String,
    pub(crate) waiter: WriterId,
    pub(crate) holder: WriterId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MutationLockUpdate {
    Waiting(MutationLockContention),
    WaitingEnded { path: String, waiter: WriterId },
    Released { path: String, writer: WriterId },
}

#[derive(Clone)]
pub(crate) struct MutationProgressObserver(Arc<dyn Fn(MutationLockUpdate) + Send + Sync + 'static>);

impl MutationProgressObserver {
    pub(crate) fn new(observer: impl Fn(MutationLockUpdate) + Send + Sync + 'static) -> Self {
        Self(Arc::new(observer))
    }

    pub(crate) fn notify(&self, update: MutationLockUpdate) {
        (self.0)(update);
    }
}

impl std::fmt::Debug for MutationProgressObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MutationProgressObserver")
            .finish_non_exhaustive()
    }
}

/// Ownership of the blocking workers that change files.
///
/// `spawn_blocking` closures cannot be aborted — the pinned Tokio source says
/// so — so aborting a tool call's async wrapper leaves the worker running: a
/// turn could report cancelled while a rename is still to come. This gives those
/// workers a token to stop at and a place to be waited on.
#[derive(Debug, Clone)]
pub struct MutationSupervisor {
    state: Arc<Mutex<MutationSupervisorState>>,
    drain_serial: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug)]
struct MutationSupervisorState {
    tracker: tokio_util::task::TaskTracker,
    /// Replaced rather than reset on settle: a `CancellationToken` cannot be
    /// un-cancelled, and the next prompt turn must not be born cancelled.
    cancel: tokio_util::sync::CancellationToken,
    admission_closed: bool,
    draining: bool,
}

impl Default for MutationSupervisor {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(MutationSupervisorState {
                tracker: tokio_util::task::TaskTracker::new(),
                cancel: tokio_util::sync::CancellationToken::new(),
                admission_closed: false,
                draining: false,
            })),
            drain_serial: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

impl MutationSupervisor {
    /// Whether every mutation worker currently registered with this supervisor
    /// has completed. This is an observation only; it does not close admission
    /// or wait for the worker set to drain.
    pub fn is_settled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tracker
            .is_empty()
    }

    /// The token a worker checks before an irreversible step.
    pub fn token(&self) -> tokio_util::sync::CancellationToken {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel
            .clone()
    }

    /// Run a file mutation on the blocking pool, tracked so [`Self::settle`]
    /// can wait for it.
    pub fn spawn<F, T>(&self, work: F) -> Result<tokio::task::JoinHandle<T>, MutationAdmissionError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.admission_closed {
            return Err(MutationAdmissionError::Closed);
        }
        if state.draining {
            return Err(MutationAdmissionError::Draining);
        }
        Ok(state.tracker.spawn_blocking(work))
    }

    /// Register a mutation worker and give it the cancellation token from the
    /// same admission critical section. A concurrent drain cannot close the
    /// tracker between admission and registration, and a permanent close
    /// cannot be undone by a later per-turn drain.
    pub(crate) fn spawn_with_token<F, T>(
        &self,
        work: F,
    ) -> Result<tokio::task::JoinHandle<T>, MutationAdmissionError>
    where
        F: FnOnce(tokio_util::sync::CancellationToken) -> T + Send + 'static,
        T: Send + 'static,
    {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.admission_closed {
            return Err(MutationAdmissionError::Closed);
        }
        if state.draining {
            return Err(MutationAdmissionError::Draining);
        }
        let cancel = state.cancel.clone();
        Ok(state.tracker.spawn_blocking(move || work(cancel)))
    }

    /// Permanently reject new mutation workers and cancel those already
    /// registered. This one-way latch is independent of the tracker's
    /// per-turn close/reopen cycle.
    pub fn close_admission(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.admission_closed = true;
        state.draining = true;
        state.cancel.cancel();
        state.tracker.close();
    }

    /// Permanently close mutation admission, then wait for workers within a
    /// bound. `StillRunning` means a blocking commit may still touch files.
    pub async fn close_admission_and_settle_within(&self, deadline: Duration) -> MutationDrain {
        self.close_admission();
        self.wait_closed_within(deadline).await
    }

    /// Ask every in-flight mutation to stop and wait until none is left.
    ///
    /// A worker past its cancellation check finishes its commit rather than
    /// being torn apart mid-rename; the wait is what keeps that commit ordered
    /// before the caller reports the turn over.
    pub async fn settle(&self) {
        self.drain(None).await;
    }

    /// [`Self::settle`] under a deadline, reporting whether the drain actually
    /// finished.
    ///
    /// The return value is the point. A `spawn_blocking` closure cannot be
    /// aborted, so dropping the future that waits on it proves nothing about
    /// the worker; a caller that needs a bounded shutdown has to be told that
    /// a commit may still be in flight rather than infer completion from
    /// having stopped waiting.
    pub async fn settle_within(&self, deadline: Duration) -> MutationDrain {
        self.drain(Some(deadline)).await
    }

    async fn drain(&self, deadline: Option<Duration>) -> MutationDrain {
        let started = tokio::time::Instant::now();
        let _drain = match deadline {
            Some(deadline) => {
                match tokio::time::timeout(deadline, self.drain_serial.lock()).await {
                    Ok(guard) => guard,
                    Err(_elapsed) => return MutationDrain::StillRunning,
                }
            }
            None => self.drain_serial.lock().await,
        };
        let tracker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.cancel.cancel();
            state.draining = true;
            state.tracker.close();
            state.tracker.clone()
        };
        let _reset = MutationDrainReset {
            state: Arc::clone(&self.state),
        };
        match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_sub(started.elapsed());
                match tokio::time::timeout(remaining, tracker.wait()).await {
                    Ok(()) => MutationDrain::Settled,
                    Err(_elapsed) => MutationDrain::StillRunning,
                }
            }
            None => {
                tracker.wait().await;
                MutationDrain::Settled
            }
        }
    }

    async fn wait_closed_within(&self, deadline: Duration) -> MutationDrain {
        let started = tokio::time::Instant::now();
        let _drain = match tokio::time::timeout(deadline, self.drain_serial.lock()).await {
            Ok(guard) => guard,
            Err(_elapsed) => return MutationDrain::StillRunning,
        };
        let tracker = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tracker
            .clone();
        let remaining = deadline.saturating_sub(started.elapsed());
        match tokio::time::timeout(remaining, tracker.wait()).await {
            Ok(()) => MutationDrain::Settled,
            Err(_elapsed) => MutationDrain::StillRunning,
        }
    }
}

struct MutationDrainReset {
    state: Arc<Mutex<MutationSupervisorState>>,
}

impl Drop for MutationDrainReset {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.admission_closed {
            // Reopen even when a blocking worker outlives the wait. That worker
            // retains the cancelled generation's token; the new generation
            // tracks later mutations without reviving the old one.
            state.tracker.reopen();
            state.cancel = tokio_util::sync::CancellationToken::new();
            state.draining = false;
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum MutationAdmissionError {
    #[error("filesystem mutation admission is closed")]
    Closed,
    #[error("filesystem mutations are draining")]
    Draining,
}

/// Whether a bounded [`MutationSupervisor::settle_within`] observed every
/// tracked mutation finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationDrain {
    /// No tracked mutation is left; nothing can still touch the filesystem.
    Settled,
    /// The deadline elapsed first. At least one blocking commit may still be
    /// running, and no amount of aborting will stop it.
    StillRunning,
}

/// An absolute path that has been resolved against the workspace root.
///
/// Constructible only by [`ExecutionContext`]'s resolvers, so *holding* one is
/// proof of the two properties its consumers would otherwise each have to
/// re-check: the path is canonical, and it lies inside the workspace root.
/// Canonical matters more than it looks — on macOS the temp and home trees are
/// symlinked (`/var` -> `/private/var`), so a path that reads correctly can
/// still fail to share the root's prefix.
///
/// The workspace-relative form is computed once here rather than by
/// `strip_prefix` at each display site, which is what lets the change ledger
/// drop its "this should never happen" branch entirely.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspacePath {
    absolute: PathBuf,
    relative: PathBuf,
}

impl WorkspacePath {
    /// The absolute, canonical path.
    pub fn as_path(&self) -> &Path {
        &self.absolute
    }

    /// The path relative to the workspace root — what a user should see.
    pub fn relative(&self) -> &Path {
        &self.relative
    }

    /// The workspace-relative path as a display string.
    pub fn display_relative(&self) -> String {
        self.relative.to_string_lossy().into_owned()
    }

    /// Consume into the owned absolute path, for callers that need a `PathBuf`
    /// to walk from.
    pub fn into_path_buf(self) -> PathBuf {
        self.absolute
    }
}

/// Derefs to `Path` the way `PathBuf` does, so a resolved path is usable
/// anywhere a `&Path` is expected. This costs nothing in safety: the guarantee
/// lives in *construction*, which stays private to `ExecutionContext`, not in
/// withholding read access to the bytes.
impl std::ops::Deref for WorkspacePath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.absolute
    }
}

impl AsRef<Path> for WorkspacePath {
    fn as_ref(&self) -> &Path {
        &self.absolute
    }
}

/// Canonical file target used by internal filesystem workers. Unlike
/// [`WorkspacePath`], a `TargetPath` may represent an externally authorized
/// target, so labels are computed against a workspace root at call sites.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TargetPath {
    canonical: PathBuf,
}

impl TargetPath {
    pub fn as_path(&self) -> &Path {
        &self.canonical
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.canonical
    }

    pub fn display_label(&self, workspace_root: &Path) -> String {
        match self.canonical.strip_prefix(workspace_root) {
            Ok(relative) => relative.display().to_string(),
            Err(_) => self.canonical.display().to_string(),
        }
    }
}

impl From<WorkspacePath> for TargetPath {
    fn from(path: WorkspacePath) -> Self {
        Self {
            canonical: path.absolute,
        }
    }
}

/// The one way to a target outside the workspace.
impl From<&ApprovedFile> for TargetPath {
    fn from(file: &ApprovedFile) -> Self {
        Self {
            canonical: file.path().to_path_buf(),
        }
    }
}

impl std::ops::Deref for TargetPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.canonical
    }
}

impl AsRef<Path> for TargetPath {
    fn as_ref(&self) -> &Path {
        &self.canonical
    }
}

/// What a write is held to, from the first look at its target to the rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetBoundary {
    WorkspaceRoot {
        root: PathBuf,
        protected_roots: Vec<PathBuf>,
    },
    /// Exactly the external file the user approved.
    ExternalFile(ApprovedFile),
}

impl TargetBoundary {
    /// What a result says it changed. An external file is left out, so that no
    /// instruction file outside the workspace is attached for it.
    pub(super) fn touched(&self, target: &TargetPath) -> Option<TouchedFile> {
        match self {
            Self::WorkspaceRoot { .. } => Some(TouchedFile {
                path: target.as_path().to_path_buf(),
                shown_whole: false,
            }),
            Self::ExternalFile(_) => None,
        }
    }
}

impl ExecutionContext {
    /// A context under `ExecutionPolicy::default()`, whose limits are sized
    /// for tests: a 4 KiB output budget truncates ordinary source files
    /// mid-read, and an empty exclusion list leaves provider credentials
    /// readable by `bash`. Named for its audience so production paths reach
    /// for [`Self::with_policy`] and a configured policy instead.
    pub fn with_test_policy(workspace_root: PathBuf) -> Self {
        Self::with_policy(workspace_root, ExecutionPolicy::default())
    }

    /// Build a context whose root is known to be canonical.
    ///
    /// Every path check in this module compares against the root, so a root
    /// that is not canonical silently weakens all of them — on macOS
    /// `/var/x` and `/private/var/x` are the same directory and only one of
    /// them shares a prefix with a resolved path. Production construction
    /// goes through here; [`Self::with_policy`] keeps the lenient fallback for
    /// tests, which build roots that may not exist yet.
    pub fn new(workspace_root: PathBuf, policy: ExecutionPolicy) -> Result<Self> {
        let workspace_root = std::fs::canonicalize(&workspace_root).with_context(|| {
            format!(
                "workspace root {} could not be resolved",
                workspace_root.display()
            )
        })?;
        Ok(Self::with_policy(workspace_root, policy))
    }

    pub fn with_policy(workspace_root: PathBuf, policy: ExecutionPolicy) -> Self {
        // Canonicalize eagerly so the root itself is a clean absolute path.
        // If the path doesn't exist yet, fall back to the original.
        let workspace_root = std::fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
        let read_roots = vec![workspace_root.clone()];
        Self {
            workspace_root,
            policy,
            read_roots,
            protected_roots: Vec::new(),
            home: None,
            external_access: ExternalAccessMode::RejectOutsideConfiguredRoots,
            read_scope_display: ReadScopeDisplay::default(),
            read_scopes: ExternalReadScopes::default(),
            lookups: PathLookups::default(),
            read_ledger: ReadLedger::default(),
            artifact_ledger: ArtifactLedger::default(),
            changes: ChangeLedger::default(),
            plan: PlanLedger::default(),
            mutations: MutationSupervisor::default(),
            background: BackgroundCommandManager::new(),
            writer_id: WriterId::Root,
            mutation_progress: None,
        }
    }

    /// Build an isolated child context for one subagent.
    ///
    /// A child shares the workspace policy, the session's external read scopes,
    /// and its change ledger, while read visibility, artifacts, plan state, and
    /// mutation admission remain local to its execution.
    pub fn child(&self, id: SubagentId) -> Self {
        Self {
            read_ledger: ReadLedger::default(),
            artifact_ledger: ArtifactLedger::default(),
            plan: PlanLedger::default(),
            mutations: MutationSupervisor::default(),
            writer_id: WriterId::Subagent(id),
            mutation_progress: None,
            ..self.same_context()
        }
    }

    /// This context again, for a thread that may outlive the borrow. Every
    /// ledger is the same one, so this is not a context for another agent.
    pub(super) fn same_context(&self) -> Self {
        Self {
            workspace_root: self.workspace_root.clone(),
            policy: self.policy.clone(),
            read_roots: self.read_roots.clone(),
            protected_roots: self.protected_roots.clone(),
            home: self.home.clone(),
            external_access: self.external_access,
            read_scope_display: self.read_scope_display,
            read_scopes: self.read_scopes.clone(),
            lookups: self.lookups.clone(),
            read_ledger: Arc::clone(&self.read_ledger),
            artifact_ledger: Arc::clone(&self.artifact_ledger),
            changes: Arc::clone(&self.changes),
            plan: Arc::clone(&self.plan),
            mutations: self.mutations.clone(),
            background: self.background.clone(),
            writer_id: self.writer_id.clone(),
            mutation_progress: self.mutation_progress.clone(),
        }
    }

    /// Mark this context as running on behalf of `writer`.
    pub fn with_writer_id(mut self, writer: WriterId) -> Self {
        self.set_writer_id(writer);
        self
    }

    pub(crate) fn set_writer_id(&mut self, writer: WriterId) {
        self.writer_id = writer;
        self.mutation_progress = None;
    }

    /// The canonical workspace root every path check compares against.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn read_roots(&self) -> &[PathBuf] {
        &self.read_roots
    }

    pub fn protected_roots(&self) -> &[PathBuf] {
        &self.protected_roots
    }

    pub fn external_access(&self) -> ExternalAccessMode {
        self.external_access
    }

    pub fn with_read_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.read_roots = normalize_configured_roots(&self.workspace_root, roots);
        self
    }

    pub fn with_protected_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.protected_roots = normalize_protected_roots(&roots);
        self
    }

    pub fn with_external_access(mut self, mode: ExternalAccessMode) -> Self {
        self.external_access = mode;
        self
    }

    /// Tell the context which home directory holds the user's credential
    /// stores. The engine never looks for it itself.
    pub fn with_home_dir(mut self, home: &Path) -> Self {
        let directory = normalize_protected_root(home);
        let credentials = credential_paths(&directory).collect();
        self.home = Some(Home {
            directory,
            credentials,
        });
        self
    }

    pub fn with_read_scope_display(mut self, display: ReadScopeDisplay) -> Self {
        self.read_scope_display = display;
        self
    }

    pub(crate) fn read_scope_display(&self) -> ReadScopeDisplay {
        self.read_scope_display
    }

    /// The external reads allowed for this session.
    pub(crate) fn read_scopes(&self) -> &ExternalReadScopes {
        &self.read_scopes
    }

    pub(super) fn lookups(&self) -> &PathLookups {
        &self.lookups
    }

    /// The credential stores in the home directory, if that is known.
    pub(super) fn credentials(&self) -> &[PathBuf] {
        self.home
            .as_ref()
            .map_or(&[], |home| home.credentials.as_slice())
    }

    /// Whether `canonical` lies in a protected root under any name. Unless its
    /// own name says so, that takes one metadata lookup for each component and
    /// one or two for each root.
    pub fn is_protected(&self, canonical: &Path) -> bool {
        lies_in_any(canonical, &self.protected_roots)
    }

    /// The supervisor owning this context's file-mutation workers.
    pub fn mutations(&self) -> &MutationSupervisor {
        &self.mutations
    }

    /// Session-runtime background command supervisor, shared with child contexts.
    pub fn background_commands(&self) -> &BackgroundCommandManager {
        &self.background
    }

    /// The writer represented by this execution context.
    pub fn writer_id(&self) -> &WriterId {
        &self.writer_id
    }

    /// Install the runtime's observer for tracked write contention.
    pub(crate) fn set_mutation_progress_observer(
        &mut self,
        observer: impl Fn(MutationLockUpdate) + Send + Sync + 'static,
    ) {
        self.mutation_progress = Some(MutationProgressObserver::new(observer));
    }

    pub(crate) fn mutation_progress_observer(&self) -> Option<MutationProgressObserver> {
        self.mutation_progress.clone()
    }

    pub fn policy(&self) -> &ExecutionPolicy {
        &self.policy
    }

    /// What a previous whole-file read of `path` returned, if there was one.
    pub fn previous_read(&self, path: &Path) -> Option<ReadRecord> {
        self.ledger().get(path).cloned()
    }

    /// Record what a read of `path` established. See [`ReadEvidence`] for why
    /// the kind of evidence is a parameter rather than implied by the caller.
    pub fn note_read(&self, path: &Path, digest: String, lines: usize, evidence: ReadEvidence<'_>) {
        let mut ledger = self.ledger();
        let visible = resolve_visibility(ledger.get(path), &digest, evidence);
        ledger.insert(
            path.to_path_buf(),
            ReadRecord {
                digest,
                lines,
                visible,
            },
        );
    }

    /// Drop what the ledger knows about `raw_path`, so the next read returns
    /// content rather than a digest.
    ///
    /// Called when the earlier read has left the conversation — a trim elided
    /// it — at which point "unchanged since you read it" is no longer a useful
    /// answer, because the model can no longer see what it read.
    pub fn forget_read(&self, raw_path: &str) {
        match self.canonicalize_for_ledger_lookup(raw_path) {
            Some(path) => {
                self.ledger().remove(&path);
            }
            // A path that no longer resolves cannot be read either, so its
            // ledger entry is unreachable rather than wrong.
            None => {
                tracing::debug!(%raw_path, "not forgetting an unresolvable read");
            }
        }
    }

    /// Canonicalize a path for read-ledger or change-ledger key lookup ONLY.
    /// Never use this helper to authorize a read or write.
    pub(crate) fn canonicalize_for_ledger_lookup(&self, raw: &str) -> Option<PathBuf> {
        let candidate = self.candidate(raw).ok()?;
        std::fs::canonicalize(candidate).ok()
    }

    /// A handle to the read ledger that can cross into a blocking worker.
    ///
    /// `edit_file` both *checks* freshness and *refreshes* it after writing, and
    /// both have to happen while it holds the path's mutation lock. Reading the
    /// ledger on the async side instead leaves a window: two concurrent edits to
    /// one file each capture the pre-edit digest, and whichever serializes
    /// second is judged stale against a change its own sibling just made.
    pub fn read_ledger_handle(&self) -> ReadLedgerHandle {
        ReadLedgerHandle(Arc::clone(&self.read_ledger))
    }

    /// A handle to the change ledger, for the same placement reason as
    /// [`Self::read_ledger_handle`]: `write_file`/`edit_file` records a path's
    /// session change inside the mutation lock it already holds, and `/diff`
    /// reads it back under the same handle so capture and render share one
    /// accumulator rather than racing two.
    pub fn change_handle(&self) -> ChangeLedgerHandle {
        ChangeLedgerHandle::wrap(Arc::clone(&self.changes))
    }

    /// A handle to the session's plan.
    ///
    /// Shared for the same reason the other ledgers are: the tool tasks in one
    /// response run concurrently and each holds only `&ExecutionContext`, so
    /// the list has to accumulate behind the context rather than inside any one
    /// call. Unlike the others it is also *read* outside the tools layer — the
    /// context assembler states the current plan in each request — which is
    /// what keeps it alive after a trim removes the call that wrote it.
    pub fn plan_handle(&self) -> PlanLedgerHandle {
        PlanLedgerHandle::wrap(Arc::clone(&self.plan))
    }

    /// The ledger is a cache, so a panic in another thread must not take reads
    /// down with it — recover the guard rather than propagating the poison.
    fn ledger(&self) -> MutexGuard<'_, HashMap<PathBuf, ReadRecord>> {
        self.read_ledger.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("read ledger lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }

    /// Record that `call_id`'s result reflects `artifact_path`, so that if a
    /// later trim elides that result, [`Self::forget_call`] has something to
    /// act on.
    pub fn record_artifact(&self, call_id: &str, artifact_path: &str) {
        self.record_artifacts(call_id, [artifact_path.to_string()]);
    }

    /// The same, for a call whose result vouches for several paths at once.
    ///
    /// Replaces rather than extends: a call id is recorded once, and a second
    /// record for the same id is a re-execution rather than an addition.
    pub fn record_artifacts(&self, call_id: &str, paths: impl IntoIterator<Item = String>) {
        let paths: Vec<String> = paths.into_iter().collect();
        if paths.is_empty() {
            return;
        }
        self.artifacts().insert(call_id.to_string(), paths);
    }

    /// Forget everything `call_id`'s result established in the read ledger, if
    /// anything did.
    ///
    /// A no-op for a call that never recorded an artifact — which is most
    /// calls, and every call to a tool that doesn't deal in re-fetchable
    /// paths at all. This is the other half of the deadlock guard described
    /// on [`Self::forget_read`]: a trim reports *which calls* it elided by
    /// id, never what kind of call they were, and this is where that id is
    /// turned into the path-keyed forget.
    ///
    /// Every recorded path, not the first: a multi-file batch refreshed the
    /// ledger for all of them, and forgetting a subset leaves the remainder
    /// vouching for bytes the trim just removed from the model's view.
    pub fn forget_call(&self, call_id: &str) {
        let Some(paths) = self.artifacts().remove(call_id) else {
            return;
        };
        for path in paths {
            self.forget_read(&path);
        }
    }

    fn artifacts(&self) -> MutexGuard<'_, HashMap<String, Vec<String>>> {
        self.artifact_ledger.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("artifact ledger lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }

    /// The single place a [`WorkspacePath`] comes into existence. `absolute`
    /// must already have passed `ensure_in_workspace`, which is what makes the
    /// `strip_prefix` below infallible in practice; it is still handled rather
    /// than unwrapped, because a silent panic here would be a sandbox escape
    /// reported as a crash.
    fn workspace_path(&self, raw: &str, absolute: PathBuf) -> Result<WorkspacePath> {
        let relative = absolute
            .strip_prefix(&self.workspace_root)
            .map_err(|_| {
                anyhow::anyhow!(
                    "Permission denied: '{}' resolves outside workspace root '{}'",
                    raw,
                    self.workspace_root.display()
                )
            })?
            .to_path_buf();
        Ok(WorkspacePath { absolute, relative })
    }

    pub fn resolve_sandboxed(&self, raw: &str) -> Result<WorkspacePath> {
        self.resolve_existing(raw)
    }

    pub fn canonicalize_read_candidate(&self, raw: &str) -> Result<PathBuf> {
        let candidate = self.candidate(raw)?;
        std::fs::canonicalize(&candidate).map_err(|error| {
            anyhow::anyhow!(
                "Unable to resolve existing path '{}': {error}. Paths resolve \
                 against the workspace root '{}'.",
                candidate.display(),
                self.workspace_root.display()
            )
        })
    }

    pub fn resolve_configured_read_target(&self, raw: &str) -> Result<PathBuf> {
        let canonical = self.canonicalize_read_candidate(raw)?;
        self.ensure_unprotected(raw, &canonical)?;
        anyhow::ensure!(
            self.is_in_read_roots(&canonical),
            "Permission denied: '{}' resolves outside configured read roots and \
             external read is not allowed by current runtime policy (workspace root '{}')",
            raw,
            self.workspace_root.display()
        );
        Ok(canonical)
    }

    /// Write target and its commit boundary. Only workspace targets resolve.
    pub fn resolve_authorized_write_target(
        &self,
        raw: &str,
    ) -> Result<(TargetPath, TargetBoundary)> {
        let path = self.resolve_write_target(raw)?;
        self.ensure_unprotected(raw, path.as_path())?;
        Ok((TargetPath::from(path), self.write_boundary()))
    }

    /// What a staged write is revalidated against at commit.
    pub fn write_boundary(&self) -> TargetBoundary {
        TargetBoundary::WorkspaceRoot {
            root: self.workspace_root.clone(),
            protected_roots: self.protected_roots.clone(),
        }
    }

    pub fn resolve_existing(&self, raw: &str) -> Result<WorkspacePath> {
        let candidate = self.candidate(raw)?;
        // Names the root on failure. A caller that guessed the wrong absolute
        // path gets the right one here and recovers on its next call, rather
        // than learning it from a shell.
        let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
            anyhow::anyhow!(
                "Unable to resolve existing path '{}': {error}. Paths resolve \
                 against the workspace root '{}'; a relative path is taken from \
                 there.",
                candidate.display(),
                self.workspace_root.display()
            )
        })?;
        self.ensure_in_workspace(raw, &canonical)?;
        self.workspace_path(raw, canonical)
    }

    pub fn resolve_write_target(&self, raw: &str) -> Result<WorkspacePath> {
        let (mut resolved, missing) = self.nearest_existing(raw)?;
        self.ensure_in_workspace(raw, &resolved)?;
        resolved.extend(missing);
        self.ensure_in_workspace(raw, &resolved)?;
        self.workspace_path(raw, resolved)
    }

    /// The canonical nearest existing ancestor of `raw`, and the missing names
    /// below it, outermost first.
    fn nearest_existing(&self, raw: &str) -> Result<(PathBuf, Vec<OsString>)> {
        let candidate = self.candidate(raw)?;
        let mut ancestor = candidate.as_path();
        let mut missing = Vec::new();
        while !ancestor.exists() {
            let name = ancestor.file_name().ok_or_else(|| {
                anyhow::anyhow!("Permission denied: '{}' has no existing ancestor", raw)
            })?;
            missing.push(name.to_os_string());
            ancestor = ancestor.parent().ok_or_else(|| {
                anyhow::anyhow!("Permission denied: '{}' has no existing ancestor", raw)
            })?;
        }
        missing.reverse();
        Ok((std::fs::canonicalize(ancestor)?, missing))
    }

    /// Where `raw` leads if the call needs the user's approval to go there, or
    /// `None` if it may go there without.
    ///
    /// A protected path is an error, because no approval covers one.
    pub(super) fn resolve_external(
        &self,
        access: PathAccess,
        raw: &str,
    ) -> Result<Option<ExternalPath>> {
        let operation = ExternalOperation::from(access);
        let (existing, missing) = match operation {
            ExternalOperation::Read => (self.canonicalize_read_candidate(raw)?, Vec::new()),
            ExternalOperation::Write => self.nearest_existing(raw)?,
        };
        let mut path = existing.clone();
        path.extend(&missing);
        self.ensure_unprotected(raw, &path)?;
        let allowed = match operation {
            ExternalOperation::Read => self.is_in_read_roots(&path),
            ExternalOperation::Write => path.starts_with(&self.workspace_root),
        };
        if allowed {
            return Ok(None);
        }
        let canonical = self.external_target(access, raw, &existing, missing)?;
        let found = std::fs::symlink_metadata(&existing)
            .with_context(|| format!("Unable to look at '{}'", existing.display()))?;
        let is_folder = access == PathAccess::ReadTree && found.is_dir();
        anyhow::ensure!(
            !is_folder || self.home.is_some(),
            "Permission denied: '{raw}' is a folder outside the workspace, and the credential \
             files to leave out of it are not known, because there is no home directory"
        );
        let credential = lies_in_any(&path, self.credentials());
        let scope = self.home.as_ref().and_then(|home| match access {
            _ if credential => None,
            PathAccess::ReadFile | PathAccess::ReadTree if found.is_file() => {
                Some(ExternalReadGrant::File { canonical: path })
            }
            // `/` contains every home directory.
            PathAccess::ReadTree if is_folder && !contains(&path, &home.directory) => {
                Some(ExternalReadGrant::DirSubtree {
                    canonical_dir: path,
                })
            }
            PathAccess::ReadFile
            | PathAccess::ReadTree
            | PathAccess::Edit
            | PathAccess::PreviewEdit
            | PathAccess::Create
            | PathAccess::Overwrite
            | PathAccess::Append => None,
        });
        Ok(Some(ExternalPath {
            canonical,
            anchor: Anchor {
                path: existing,
                identity: FileIdentity::of(&found)
                    .context("files outside the workspace cannot be checked on this platform")?,
                kind: EntryKind::from(&found),
            },
            credential,
            scope,
        }))
    }

    /// The target below `existing`, or why nothing can be created there.
    fn external_target(
        &self,
        access: PathAccess,
        raw: &str,
        existing: &Path,
        mut missing: Vec<OsString>,
    ) -> Result<CanonicalTarget> {
        let Some(file_name) = missing.pop() else {
            return Ok(CanonicalTarget::Existing(existing.to_path_buf()));
        };
        // `Path::exists` is also false for a dangling link, a name below a
        // regular file, and a directory that may not be searched.
        let first_missing = existing.join(missing.first().unwrap_or(&file_name));
        #[cfg(test)]
        super::race::reached(super::race::Moment::LookUp, &first_missing);
        let obstacle = match std::fs::symlink_metadata(first_missing) {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && access.allows_missing() =>
            {
                None
            }
            Err(error) => Some(error.to_string()),
            // Created since the search for the nearest existing directory, for
            // example by another call for the same folder. The write checks what
            // is there then.
            Ok(found) if !found.is_symlink() && access.allows_missing() => None,
            Ok(_) => Some("part of it exists but cannot be followed".to_string()),
        };
        if let Some(obstacle) = obstacle {
            anyhow::bail!(
                "Unable to resolve path '{raw}': {obstacle}. Paths resolve against the \
                 workspace root '{}'.",
                self.workspace_root.display()
            );
        }
        let mut parent = existing.to_path_buf();
        parent.extend(missing);
        Ok(CanonicalTarget::New { parent, file_name })
    }

    fn is_in_read_roots(&self, canonical: &Path) -> bool {
        self.read_roots
            .iter()
            .any(|root| canonical.starts_with(root))
    }

    fn ensure_unprotected(&self, raw: &str, canonical: &Path) -> Result<()> {
        if self.is_protected(canonical) {
            return Err(protected_path_error(raw));
        }
        Ok(())
    }

    fn candidate(&self, raw: &str) -> Result<PathBuf> {
        anyhow::ensure!(!raw.is_empty(), "path must not be empty");
        let raw_path = PathBuf::from(raw);
        let candidate = if raw_path.is_absolute() {
            raw_path
        } else {
            self.workspace_root.join(raw_path)
        };
        anyhow::ensure!(
            !candidate
                .components()
                .any(|component| matches!(component, Component::ParentDir)),
            "Permission denied: '{}' contains parent traversal",
            raw
        );
        Ok(candidate)
    }

    fn ensure_in_workspace(&self, raw: &str, path: &Path) -> Result<()> {
        anyhow::ensure!(
            path.starts_with(&self.workspace_root),
            "Permission denied: '{}' resolves outside workspace root '{}'",
            raw,
            self.workspace_root.display()
        );
        Ok(())
    }
}

fn protected_path_error(raw: &str) -> anyhow::Error {
    anyhow::anyhow!("Permission denied: '{raw}' is inside a protected path")
}

fn canonical_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = BTreeSet::new();
    for root in roots {
        match std::fs::canonicalize(&root) {
            Ok(canonical) => {
                out.insert(canonical);
            }
            Err(error) => {
                tracing::warn!(path = %root.display(), %error, "ignoring unresolvable path root");
            }
        }
    }
    out.into_iter().collect()
}

fn normalize_configured_roots(workspace_root: &Path, roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut extras = BTreeSet::new();
    for root in canonical_roots(roots) {
        if root != workspace_root {
            extras.insert(root);
        }
    }
    let mut out = Vec::with_capacity(extras.len() + 1);
    out.push(workspace_root.to_path_buf());
    out.extend(extras);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_protected_root_created_after_the_context_is_still_protected() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // Missing, and spelled through a symlinked ancestor.
        let context = ExecutionContext::with_test_policy(root.path().to_path_buf())
            .with_protected_roots(vec![link.join(".pluto/state")]);

        std::fs::create_dir_all(real.join(".pluto/state")).unwrap();
        let secret = real.join(".pluto/state/token");
        std::fs::write(&secret, "secret").unwrap();
        let secret = secret.to_str().unwrap();

        for error in [
            context.resolve_configured_read_target(secret).unwrap_err(),
            context.resolve_authorized_write_target(secret).unwrap_err(),
        ] {
            assert!(error.to_string().contains("protected path"), "{error}");
        }
    }
    use std::fs::{self, File};
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn setup_sandbox() -> (TempDir, ExecutionContext) {
        let temp_dir = TempDir::new().unwrap();
        let ctx = ExecutionContext::with_test_policy(temp_dir.path().to_path_buf());
        (temp_dir, ctx)
    }

    #[test]
    fn approval_policy_changes_are_visible_through_shared_policy_clones() {
        let policy = ExecutionPolicy::default();
        let shared = policy.clone();

        shared.set_approval(ApprovalPolicy::AutoApprove);

        assert_eq!(policy.approval(), ApprovalPolicy::AutoApprove);
    }

    #[test]
    fn mutation_lock_timeout_defaults_positive_and_rejects_zero() {
        assert_eq!(
            ExecutionPolicy::default().mutation_lock_timeout(),
            Duration::from_secs(5)
        );
        let error = ExecutionPolicy::new(Duration::from_secs(1), 4096, Vec::new())
            .unwrap()
            .with_mutation_lock_timeout(Duration::ZERO)
            .unwrap_err();
        assert!(error.to_string().contains("must be positive"));
    }

    #[tokio::test]
    async fn child_context_shares_policy_and_changes_but_isolates_ledgers_and_mutations() {
        let (dir, root) = setup_sandbox();
        let file = dir.path().join("tracked.txt");
        fs::write(&file, "session floor\n").unwrap();
        let path = root.resolve_existing("tracked.txt").unwrap();
        let child_id = SubagentId::try_from("sa_0123456789abcdef0123456789abcdef").unwrap();
        let child = root.child(child_id);

        root.note_read(
            path.as_path(),
            "root revision".to_string(),
            1,
            ReadEvidence::Whole,
        );
        root.record_artifact("root-call", path.as_path().to_string_lossy().as_ref());
        root.plan_handle().replace(vec![crate::tools::PlanItem {
            content: "root plan".to_string(),
            status: crate::tools::PlanStatus::InProgress,
        }]);

        assert!(child.previous_read(path.as_path()).is_none());
        assert!(child.plan_handle().snapshot().is_empty());
        child.forget_call("root-call");
        assert!(root.previous_read(path.as_path()).is_some());

        root.policy().set_approval(ApprovalPolicy::AutoApprove);
        assert_eq!(child.policy().approval(), ApprovalPolicy::AutoApprove);

        crate::tools::session_changes::record_change(
            root.change_handle(),
            root.writer_id(),
            &TargetPath::from(path.clone()),
            root.workspace_root(),
            "session floor\n",
            crate::tools::ChangeKind::Modified,
            "root change\n",
        );
        fs::write(&file, "root change\n").unwrap();
        let child_path = child.resolve_existing("tracked.txt").unwrap();
        crate::tools::session_changes::record_change(
            child.change_handle(),
            child.writer_id(),
            &TargetPath::from(child_path.clone()),
            child.workspace_root(),
            "root change\n",
            crate::tools::ChangeKind::Modified,
            "child change\n",
        );
        fs::write(&file, "child change\n").unwrap();

        let root_changes = root.change_handle().snapshot_for_writer(root.writer_id());
        let child_changes = root.change_handle().snapshot_for_writer(child.writer_id());
        assert_eq!(root_changes.tracked, ["tracked.txt"]);
        assert_eq!(root_changes.shared, ["tracked.txt"]);
        assert_eq!(child_changes.tracked, ["tracked.txt"]);
        assert_eq!(child_changes.shared, ["tracked.txt"]);
        let rendered = crate::tools::session_changes::render_change(
            child.change_handle(),
            "tracked.txt",
            Some(child_path.as_path().to_path_buf()),
        );
        let crate::tools::DiffOutcome::Rendered { diff, .. } = rendered else {
            panic!("shared change ledger did not render the session floor")
        };
        assert!(diff.text.contains("-session floor"));
        assert!(diff.text.contains("+child change"));
        assert!(!diff.text.contains("-root change"));

        let root_token = root.mutations().token();
        root.mutations().settle().await;
        assert!(root_token.is_cancelled());
        assert!(!child.mutations().token().is_cancelled());
    }

    /// The deadlock guard, exercised end to end through the structured path: a
    /// tool records an artifact for its call id, the runner's forget acts only
    /// on the id, and the ledger ends up forgotten without anyone re-parsing
    /// the call that produced it.
    #[test]
    fn forget_call_forgets_the_read_ledger_entry_its_call_id_recorded() {
        let (dir, ctx) = setup_sandbox();
        let path = fs::canonicalize(dir.path()).unwrap().join("test.txt");
        File::create(&path).unwrap();

        ctx.note_read(&path, "digest".to_string(), 3, ReadEvidence::Whole);
        assert!(ctx.previous_read(&path).is_some());

        ctx.record_artifact("call-1", path.to_str().unwrap());
        ctx.forget_call("call-1");

        assert!(
            ctx.previous_read(&path).is_none(),
            "forgetting the call did not forget the ledger entry"
        );
    }

    /// A call that never recorded an artifact — the common case, covering
    /// tools like `bash` that carry no re-fetchable identity — must not panic
    /// or disturb any ledger entry when it is forgotten.
    #[test]
    fn forget_call_is_a_no_op_when_the_call_never_recorded_an_artifact() {
        let (dir, ctx) = setup_sandbox();
        let path = fs::canonicalize(dir.path()).unwrap().join("test.txt");
        File::create(&path).unwrap();
        ctx.note_read(&path, "digest".to_string(), 3, ReadEvidence::Whole);

        ctx.forget_call("call-with-no-artifact");

        assert!(
            ctx.previous_read(&path).is_some(),
            "an unrelated ledger entry was disturbed"
        );
    }

    #[test]
    fn test_normal_relative_path() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed("test.txt").unwrap();
        assert_eq!(resolved.as_path(), fs::canonicalize(file_path).unwrap());
    }

    #[test]
    fn test_absolute_path_inside() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed(file_path.to_str().unwrap()).unwrap();
        assert_eq!(resolved.as_path(), fs::canonicalize(file_path).unwrap());
    }

    /// A caller that guessed the wrong root learns the right one from the
    /// error itself. Without this the model burns turns on rejected paths and
    /// then shells out to `pwd`.
    #[test]
    fn unresolvable_paths_report_the_workspace_root() {
        let (dir, ctx) = setup_sandbox();
        let error = ctx
            .resolve_existing("/home/user/pluto-engine")
            .unwrap_err()
            .to_string();
        assert!(error.contains("/home/user/pluto-engine"), "{error}");
        assert!(
            error.contains(&fs::canonicalize(dir.path()).unwrap().display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn test_absolute_path_outside() {
        let (_dir, ctx) = setup_sandbox();
        let res = ctx.resolve_sandboxed("/etc/passwd");
        assert!(res.is_err());
    }

    #[test]
    fn test_llm_relative_slash_hallucination_fails_securely() {
        let (dir, ctx) = setup_sandbox();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let res = ctx.resolve_sandboxed("/test.txt");
        assert!(res.is_err());
    }

    #[test]
    fn test_llm_absolute_slash_hallucination_non_existent() {
        let (_dir, ctx) = setup_sandbox();
        let res = ctx.resolve_sandboxed("/non_existent_file.txt");
        assert!(res.is_err());
    }

    #[test]
    fn test_path_traversal_safe() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let resolved = ctx.resolve_sandboxed("subdir/../test.txt");
        assert!(resolved.is_err());
    }

    #[test]
    fn test_path_traversal_escape() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let res = ctx.resolve_sandboxed("subdir/../../../etc/passwd");
        assert!(res.is_err());
    }

    #[test]
    #[cfg(unix)]
    fn test_symlink_escape() {
        let (dir, ctx) = setup_sandbox();
        let link_path = dir.path().join("evil_link");
        symlink("/etc/passwd", &link_path).unwrap();

        let res = ctx.resolve_sandboxed("evil_link");
        assert!(res.is_err());
    }

    #[test]
    fn test_uncreated_file_fallback() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let resolved = ctx.resolve_write_target("subdir/new_file.txt").unwrap();
        let expected = fs::canonicalize(&sub_dir).unwrap().join("new_file.txt");
        assert_eq!(resolved.as_path(), expected);
    }

    #[test]
    fn test_uncreated_file_with_traversal_escape() {
        let (dir, ctx) = setup_sandbox();
        let sub_dir = dir.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();

        let res = ctx.resolve_write_target("subdir/../../../new_file.txt");
        assert!(res.is_err());
    }

    #[test]
    #[cfg(unix)]
    fn internal_symlink_is_allowed_but_escaping_write_symlink_is_rejected() {
        let (dir, ctx) = setup_sandbox();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        symlink(&real, dir.path().join("internal")).unwrap();
        assert_eq!(
            ctx.resolve_write_target("internal/file").unwrap().as_path(),
            fs::canonicalize(&real).unwrap().join("file")
        );
        symlink("/tmp", dir.path().join("escape")).unwrap();
        assert!(ctx.resolve_write_target("escape/file").is_err());
    }

    /// A root that cannot be canonicalized is not a root: every path
    /// check compares against it, so keeping the unresolved path silently
    /// weakens all of them.
    #[test]
    fn a_workspace_root_that_cannot_be_resolved_is_rejected() {
        let missing = std::env::temp_dir().join("pluto-nonexistent-workspace-root");

        let error = ExecutionContext::new(missing.clone(), ExecutionPolicy::default())
            .expect_err("a root that does not exist cannot be canonical");

        assert!(
            error.to_string().contains("could not be resolved"),
            "{error}"
        );
        // The lenient constructor is test-only and keeps the unresolved root.
        assert_eq!(
            ExecutionContext::with_policy(missing.clone(), ExecutionPolicy::default())
                .workspace_root(),
            missing
        );
    }

    /// `settle` must not return while a blocking worker is still able to touch
    /// the filesystem. Aborting the async wrapper does not stop one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settle_waits_for_a_worker_that_has_already_started() {
        let context = ExecutionContext::with_test_policy(std::env::temp_dir());
        let supervisor = context.mutations().clone();
        let token = supervisor.token();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_committed = Arc::clone(&committed);

        let handle = supervisor
            .spawn(move || {
                started_tx.send(()).expect("report start");
                release_rx.recv().expect("barrier");
                // Stands for the rename: what must not happen after the caller
                // has been told the turn is over.
                worker_committed.store(true, std::sync::atomic::Ordering::SeqCst);
                token.is_cancelled()
            })
            .expect("worker admission");
        started_rx.recv().expect("the worker started");

        let observer = supervisor.token();
        let drain_supervisor = supervisor.clone();
        let mut settling = tokio::spawn(async move { drain_supervisor.settle().await });
        // Deterministic start: `settle` cancels before it waits, so this
        // resolves exactly once it has begun and not before.
        observer.cancelled().await;
        assert!(matches!(
            supervisor.spawn(|| ()),
            Err(MutationAdmissionError::Draining)
        ));
        // The worker is parked on the barrier and cannot finish, so a `settle`
        // that waits cannot return here. One that does not wait returns
        // immediately — the window is a formality, not a stabilization sleep.
        let returned_early =
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut settling).await;
        assert!(
            returned_early.is_err(),
            "settle returned while a mutation was still in flight"
        );
        assert!(!committed.load(std::sync::atomic::Ordering::SeqCst));

        release_tx.send(()).expect("release");
        settling.await.expect("settle");
        assert!(
            committed.load(std::sync::atomic::Ordering::SeqCst),
            "settle returned before the worker committed"
        );
        assert!(
            handle.await.expect("worker"),
            "the worker saw the cancellation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_a_regular_drain_reopens_admission_without_reviving_old_work() {
        let context = ExecutionContext::with_test_policy(std::env::temp_dir());
        let supervisor = context.mutations().clone();
        let old_token = supervisor.token();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let old_worker = supervisor
            .spawn_with_token(move |token| {
                started_tx.send(()).expect("report start");
                release_rx.recv().expect("worker-release barrier");
                token.is_cancelled()
            })
            .expect("first worker admission");
        started_rx.recv().expect("the worker started");

        let drain_supervisor = supervisor.clone();
        let draining = tokio::spawn(async move { drain_supervisor.settle().await });
        old_token.cancelled().await;
        draining.abort();
        assert!(
            draining
                .await
                .expect_err("drain task was cancelled")
                .is_cancelled()
        );

        let fresh_token = supervisor.token();
        assert!(!fresh_token.is_cancelled());
        assert!(
            !supervisor.is_settled(),
            "cancelling the wait must not claim the blocking worker finished"
        );
        let new_worker_token = fresh_token.clone();
        let new_worker = supervisor
            .spawn(move || new_worker_token.is_cancelled())
            .expect("cancelled regular drain restores admission");
        assert!(!new_worker.await.expect("new worker join"));

        release_tx.send(()).expect("release old worker");
        assert!(old_worker.await.expect("old worker join"));
        supervisor.settle().await;
        assert!(supervisor.is_settled());
        assert!(!supervisor.token().is_cancelled());
    }

    /// A settled supervisor is reusable: the next prompt turn must not be born
    /// cancelled.
    #[tokio::test]
    async fn a_settled_supervisor_hands_out_a_fresh_token() {
        let context = ExecutionContext::with_test_policy(std::env::temp_dir());

        context.mutations().settle().await;

        assert!(!context.mutations().token().is_cancelled());
        let ran = context
            .mutations()
            .spawn(|| 7)
            .expect("worker admission")
            .await
            .expect("worker join");
        assert_eq!(ran, 7);
    }
}
