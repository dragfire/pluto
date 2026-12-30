//! Session-runtime background shell commands and their model-facing tools.
//!
//! Background jobs belong to the live runtime (`ExecutionContext` and its child
//! contexts share one supervisor), never to one prompt turn's FSM task map.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::agent::AgentEvent;
use crate::history::{Message, Role};
use crate::identity::{BackgroundTaskId, WriterId};
use crate::registry::Named;

use super::{ExecutionContext, ExecutionGrant, Tool, ToolError, ToolOutput, schema_json};

pub const BASH_OUTPUT: &str = "bash_output";
pub const BASH_KILL: &str = "bash_kill";
pub const BASH_COMPANION_TOOLS: [&str; 2] = [BASH_OUTPUT, BASH_KILL];

pub const MAX_NOTICE_BATCH: usize = 32;
/// Cap on unpinned terminal jobs whose completion notice is still undelivered.
pub const MAX_UNPINNED_PENDING_NOTICES: usize = 64;
const MAX_DETAIL_BYTES: usize = 512;
const MAX_PREVIEW_BYTES: usize = 120;
const MAX_LIST_PREVIEW_BYTES: usize = 60;
const MAX_COMMAND_STORE_BYTES: usize = 8 * 1024;
const MAX_LINE_BUFFER_LINES: usize = 200;
const MAX_LINE_TEXT_BYTES: usize = 512;
const MAX_PARTIAL_LINE_BYTES: usize = 1024;
pub const BACKGROUND_DETAIL_OUTPUT_LINES: usize = 10;
const FAR_FUTURE_SECS: u64 = 10 * 365 * 24 * 3600;

pub fn is_bash_companion_tool(name: &str) -> bool {
    BASH_COMPANION_TOOLS.contains(&name)
}

#[derive(Debug, Error)]
pub enum BackgroundCommandError {
    #[error("background command admission is closed (session is shutting down)")]
    AdmissionClosed,
    #[error("too many running background jobs ({active}/{max}); running: {ids}")]
    TooManyRunning {
        active: usize,
        max: usize,
        ids: String,
    },
    #[error(
        "unknown or evicted background task id {0}; call bash_output without task_id to list retained jobs"
    )]
    UnknownTask(String),
    #[error("invalid background task argument: {0}")]
    InvalidArgument(String),
    #[error(
        "too many finished background jobs awaiting notice or read ({pending}/{max}); read them with bash_output (task_id) or kill with bash_kill, or let the next model turn deliver completion notices"
    )]
    PendingNoticeBacklog { pending: usize, max: usize },
    #[error("failed to spawn background command: {0}")]
    Spawn(String),
    #[error("failed to allocate background task identity: {0}")]
    Identity(String),
    #[error("failed to serialize background command result: {0}")]
    Serialize(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackgroundLimits {
    pub max_running: usize,
    pub retained_finished: usize,
    pub stream_ring_bytes: usize,
    pub kill_grace: Duration,
    pub post_exit_reader_drain: Duration,
    pub bash_kill_wait_timeout: Duration,
    pub max_wait_secs: u64,
    pub default_output_cap: usize,
}

impl Default for BackgroundLimits {
    fn default() -> Self {
        Self {
            max_running: 8,
            retained_finished: 32,
            stream_ring_bytes: 256 * 1024,
            kill_grace: Duration::from_secs(3),
            post_exit_reader_drain: Duration::from_millis(500),
            bash_kill_wait_timeout: Duration::from_secs(10),
            max_wait_secs: 60,
            default_output_cap: 32 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    Running,
    Cancelling,
    Exited,
    Killed,
    TimedOut,
    Failed,
}

impl BackgroundTaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Exited | Self::Killed | Self::TimedOut | Self::Failed
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundDrain {
    Settled,
    StillRunning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundJobSummary {
    pub task_id: String,
    pub status: BackgroundTaskStatus,
    pub owner: String,
    pub command_preview: String,
    pub started_at: std::time::Instant,
    pub ended_at: Option<std::time::Instant>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundOutputLine {
    pub elapsed_secs: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundJobDetail {
    pub summary: BackgroundJobSummary,
    pub command: String,
    pub command_truncated: bool,
    pub lines: Vec<BackgroundOutputLine>,
    pub has_more_lines: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundUiSnapshot {
    pub jobs: Vec<BackgroundJobSummary>,
    pub detail: Option<BackgroundJobDetail>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KillMode {
    Graceful,
    Force,
}

struct ByteRing {
    capacity: usize,
    buf: VecDeque<u8>,
    start: u64,
}

impl ByteRing {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            buf: VecDeque::with_capacity(capacity.min(16 * 1024)),
            start: 0,
        }
    }

    fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes.iter().copied());
        let overflow = self.buf.len().saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.start += overflow as u64;
        }
    }

    fn slice(&self, from: u64, max_len: usize) -> (u64, Vec<u8>) {
        let start = self.start;
        let end = self.end();
        let from = from.clamp(start, end);
        let take = max_len.min((end - from) as usize);
        let bytes = self
            .buf
            .iter()
            .skip((from - start) as usize)
            .take(take)
            .copied()
            .collect();
        (from, bytes)
    }
}

struct LineTail {
    completed: VecDeque<BackgroundOutputLine>,
    partial_stdout: Vec<u8>,
    partial_stderr: Vec<u8>,
    partial_stdout_elapsed_secs: u64,
    partial_stderr_elapsed_secs: u64,
    dropped_completed: u64,
}

impl LineTail {
    fn new() -> Self {
        Self {
            completed: VecDeque::new(),
            partial_stdout: Vec::new(),
            partial_stderr: Vec::new(),
            partial_stdout_elapsed_secs: 0,
            partial_stderr_elapsed_secs: 0,
            dropped_completed: 0,
        }
    }

    // Split on b'\n' before capping so complete lines in large chunks are never
    // dropped into a partial-line buffer.
    fn push_bytes(&mut self, chunk: &[u8], is_stderr: bool, elapsed_secs: u64) {
        let mut start = 0usize;
        for (idx, &byte) in chunk.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let segment = &chunk[start..idx];
            start = idx + 1;
            let (partial, partial_elapsed) = if is_stderr {
                (
                    &mut self.partial_stderr,
                    &mut self.partial_stderr_elapsed_secs,
                )
            } else {
                (
                    &mut self.partial_stdout,
                    &mut self.partial_stdout_elapsed_secs,
                )
            };
            let line_start_secs = if partial.is_empty() {
                elapsed_secs
            } else {
                *partial_elapsed
            };
            if !segment.is_empty() {
                append_capped_partial(partial, segment);
            }
            let line = partial_output_line(partial, line_start_secs);
            partial.clear();
            *partial_elapsed = 0;
            self.completed.push_back(line);
            if self.completed.len() > MAX_LINE_BUFFER_LINES {
                self.completed.pop_front();
                self.dropped_completed += 1;
            }
        }
        if start < chunk.len() {
            let (partial, partial_elapsed) = if is_stderr {
                (
                    &mut self.partial_stderr,
                    &mut self.partial_stderr_elapsed_secs,
                )
            } else {
                (
                    &mut self.partial_stdout,
                    &mut self.partial_stdout_elapsed_secs,
                )
            };
            if partial.is_empty() {
                *partial_elapsed = elapsed_secs;
            }
            append_capped_partial(partial, &chunk[start..]);
        }
    }
}

fn append_capped_partial(partial: &mut Vec<u8>, bytes: &[u8]) {
    partial.extend_from_slice(bytes);
    if partial.len() > MAX_PARTIAL_LINE_BYTES {
        let excess = partial.len() - MAX_PARTIAL_LINE_BYTES;
        partial.drain(..excess);
    }
}

struct JobState {
    status: BackgroundTaskStatus,
    exit_code: Option<i32>,
    signal: Option<i32>,
    detail: Option<String>,
    ended_at: Option<Instant>,
    stdout: ByteRing,
    stderr: ByteRing,
    lines: LineTail,
}

struct JobShared {
    id: BackgroundTaskId,
    spawn_seq: u64,
    owner_label: String,
    command_preview: String,
    full_command: String,
    command_truncated: bool,
    started_at: Instant,
    limits: BackgroundLimits,
    state: Mutex<JobState>,
    watch_tx: watch::Sender<u64>,
    kill_tx: watch::Sender<Option<KillMode>>,
    group: Arc<GroupController>,
    abort_handle: Mutex<Option<tokio::task::AbortHandle>>,
    notice_pending: AtomicBool,
    notice_pinned: AtomicBool,
    finished_seq: AtomicU64,
    seq_counter: Arc<AtomicU64>,
    admission_open: Arc<AtomicBool>,
}

impl fmt::Debug for JobShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobShared")
            .field("id", &self.id.as_str())
            .field("spawn_seq", &self.spawn_seq)
            .finish_non_exhaustive()
    }
}

impl JobShared {
    fn lock_state(&self) -> MutexGuard<'_, JobState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn bump(&self) {
        self.watch_tx.send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    fn status(&self) -> BackgroundTaskStatus {
        self.lock_state().status
    }

    fn is_active(&self) -> bool {
        matches!(
            self.lock_state().status,
            BackgroundTaskStatus::Running | BackgroundTaskStatus::Cancelling
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_terminal(
        &self,
        status: BackgroundTaskStatus,
        exit_code: Option<i32>,
        signal: Option<i32>,
        detail: Option<String>,
    ) -> bool {
        {
            let mut st = self.lock_state();
            if st.status.is_terminal() {
                return false;
            }
            st.status = status;
            st.exit_code = exit_code;
            st.signal = signal;
            st.detail = detail.map(|d| bounded_text(&d, MAX_DETAIL_BYTES));
            st.ended_at = Some(Instant::now());
            publish_notice_under_lock(self, &self.seq_counter, &self.admission_open);
        }
        self.bump();
        true
    }
}

/// Guard constructed synchronously before `tracker.spawn` and moved into the
/// task future, so an abort before the first poll still runs `Drop`.
/// Must be called while holding the job's `state` lock, and readers that check
/// `notice_pending` alongside `st.status` must do so under that lock as well.
fn publish_notice_under_lock(
    job: &JobShared,
    seq_counter: &AtomicU64,
    admission_open: &AtomicBool,
) {
    if admission_open.load(Ordering::Acquire) {
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        job.finished_seq.store(seq, Ordering::Relaxed);
        job.notice_pending.store(true, Ordering::Release);
        if !admission_open.load(Ordering::Acquire) {
            job.notice_pending.store(false, Ordering::Release);
        }
    }
}

struct JobExitGuard {
    job: Arc<JobShared>,
    seq_counter: Arc<AtomicU64>,
    admission_open: Arc<AtomicBool>,
}

impl Drop for JobExitGuard {
    fn drop(&mut self) {
        let open = self.admission_open.load(Ordering::Acquire);
        {
            let mut st = self.job.lock_state();
            if st.status.is_terminal() {
                return;
            }
            st.status = if open {
                BackgroundTaskStatus::Failed
            } else {
                BackgroundTaskStatus::Killed
            };
            st.detail = Some(if open {
                "background worker exited before recording terminal status".to_string()
            } else {
                "session shutdown terminated background worker".to_string()
            });
            st.ended_at = Some(Instant::now());
            publish_notice_under_lock(&self.job, &self.seq_counter, &self.admission_open);
        }
        self.job.bump();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupPhase {
    Running,
    Terminating,
    FinalKilled,
    Disarmed,
}

/// Sole owner of Unix process-group signalling for one background job.
///
/// All group signals and disarm transitions serialize on one mutex and phase,
/// so neither worker cleanup nor shutdown can signal a PGID twice or after
/// disarm. No raw PGID signals occur outside this type.
struct GroupController {
    #[cfg(unix)]
    pgid: i32,
    phase: Mutex<GroupPhase>,
}

impl GroupController {
    fn new(child_id: Option<u32>) -> Self {
        #[cfg(unix)]
        let pgid = child_id
            .map(|id| i32::try_from(id).unwrap_or(i32::MAX))
            .unwrap_or(-1);
        Self {
            #[cfg(unix)]
            pgid,
            phase: Mutex::new(GroupPhase::Running),
        }
    }

    #[cfg(unix)]
    fn signal_locked(&self, signal: libc::c_int) {
        if self.pgid <= 0 {
            return;
        }
        // SAFETY: negative pid targets only the process group created for this
        // child (`process_group(0)`), and the lock prevents double/disarmed send.
        let rc = unsafe { libc::kill(-self.pgid, signal) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                tracing::debug!(%error, signal, "background process group signal failed");
            }
        }
    }

    fn graceful_term(&self) -> bool {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *phase {
            GroupPhase::Running => {
                #[cfg(unix)]
                self.signal_locked(libc::SIGTERM);
                *phase = GroupPhase::Terminating;
                true
            }
            GroupPhase::Terminating => true,
            GroupPhase::FinalKilled | GroupPhase::Disarmed => false,
        }
    }

    fn kill_final(&self) -> bool {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*phase, GroupPhase::FinalKilled | GroupPhase::Disarmed) {
            return false;
        }
        *phase = GroupPhase::FinalKilled;
        #[cfg(unix)]
        self.signal_locked(libc::SIGKILL);
        true
    }

    fn disarm_clean(&self) {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *phase != GroupPhase::FinalKilled {
            *phase = GroupPhase::Disarmed;
        }
    }

    fn on_worker_drop(&self) {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*phase, GroupPhase::Running | GroupPhase::Terminating) {
            *phase = GroupPhase::FinalKilled;
            #[cfg(unix)]
            self.signal_locked(libc::SIGKILL);
        }
    }
}

struct WorkerGroupToken(Arc<GroupController>);

impl Drop for WorkerGroupToken {
    fn drop(&mut self) {
        self.0.on_worker_drop();
    }
}

pub(crate) struct BackgroundSpawnRequest {
    pub(crate) command: tokio::process::Command,
    pub(crate) request_payload: Option<Vec<u8>>,
    pub(crate) command_label: String,
    pub(crate) handshake_timeout: Duration,
    pub(crate) timeout: Option<Duration>,
    pub(crate) owner: WriterId,
}

struct ManagerMap {
    jobs: HashMap<BackgroundTaskId, Arc<JobShared>>,
    admission_closed: bool,
}

type EventObserver = Arc<dyn Fn(AgentEvent) + Send + Sync>;

struct ManagerInner {
    map: Mutex<ManagerMap>,
    tracker: TaskTracker,
    shutdown_token: CancellationToken,
    limits: RwLock<BackgroundLimits>,
    seq_counter: Arc<AtomicU64>,
    next_spawn_seq: AtomicU64,
    admission_open: Arc<AtomicBool>,
    observer: RwLock<Option<EventObserver>>,
}

impl ManagerInner {
    fn lock_map(&self) -> MutexGuard<'_, ManagerMap> {
        self.map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn limits(&self) -> BackgroundLimits {
        *self
            .limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn evict_terminal_locked(&self, map: &mut ManagerMap, target: usize) {
        let mut unpinned_terminal: Vec<(u64, BackgroundTaskId)> = Vec::new();
        for (id, job) in &map.jobs {
            let st = job.lock_state();
            if job.notice_pinned.load(Ordering::Acquire)
                || job.notice_pending.load(Ordering::Acquire)
            {
                continue;
            }
            if st.status.is_terminal() {
                unpinned_terminal.push((job.finished_seq.load(Ordering::Relaxed), id.clone()));
            }
            drop(st);
        }
        unpinned_terminal.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut excess = unpinned_terminal.len().saturating_sub(target);
        for (_, id) in unpinned_terminal {
            if excess == 0 {
                break;
            }
            map.jobs.remove(&id);
            excess -= 1;
        }
    }

    fn after_job_terminal(&self, job: &Arc<JobShared>) {
        {
            let mut map = self.lock_map();
            self.evict_terminal_locked(&mut map, self.limits().retained_finished);
        }
        if !self.admission_open.load(Ordering::Acquire) {
            return;
        }
        let observer = self
            .observer
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(observer) = observer {
            let (status, code, signal, preview) = {
                let st = job.lock_state();
                (
                    st.status,
                    st.exit_code,
                    st.signal,
                    job.command_preview.clone(),
                )
            };
            let suffix = match (code, signal) {
                (Some(code), _) => format!("exit code {code}"),
                (None, Some(sig)) => format!("signal {sig}"),
                (None, None) => status_label(status).to_string(),
            };
            let message = format!(
                "Background command {} {suffix} ({}): {preview}",
                job.id.as_str(),
                status_label(status)
            );
            observer(AgentEvent::Progress(bounded_text(&message, 512)));
        }
    }
}

impl Drop for ManagerInner {
    fn drop(&mut self) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.admission_closed = true;
        self.admission_open.store(false, Ordering::Release);
        self.tracker.close();
        self.shutdown_token.cancel();
        let mut cleanup = Vec::new();
        for job in map.jobs.values() {
            job.notice_pending.store(false, Ordering::Release);
            let group = Arc::clone(&job.group);
            let handle = job
                .abort_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map(|h| h.clone());
            cleanup.push((group, handle));
        }
        drop(map);
        for (group, handle) in cleanup {
            group.kill_final();
            if let Some(handle) = handle {
                handle.abort();
            }
        }
    }
}

/// Session-runtime owner of background shell jobs. Cheap to clone; clones share
/// the same process table and admission gate.
#[derive(Clone)]
pub struct BackgroundCommandManager {
    inner: Arc<ManagerInner>,
}

impl fmt::Debug for BackgroundCommandManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let map = self.inner.lock_map();
        f.debug_struct("BackgroundCommandManager")
            .field("job_count", &map.jobs.len())
            .field("admission_closed", &map.admission_closed)
            .finish()
    }
}

impl Default for BackgroundCommandManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundCommandManager {
    pub fn new() -> Self {
        Self::with_limits(BackgroundLimits::default())
    }

    pub fn with_limits(limits: BackgroundLimits) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                map: Mutex::new(ManagerMap {
                    jobs: HashMap::new(),
                    admission_closed: false,
                }),
                tracker: TaskTracker::new(),
                shutdown_token: CancellationToken::new(),
                limits: RwLock::new(limits),
                seq_counter: Arc::new(AtomicU64::new(1)),
                next_spawn_seq: AtomicU64::new(1),
                admission_open: Arc::new(AtomicBool::new(true)),
                observer: RwLock::new(None),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_limits_for_tests(&self, limits: BackgroundLimits) {
        *self
            .inner
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = limits;
    }

    pub fn set_event_observer<F>(&self, observer: F)
    where
        F: Fn(AgentEvent) + Send + Sync + 'static,
    {
        *self
            .inner
            .observer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(observer));
    }

    pub(crate) fn spawn(
        &self,
        req: BackgroundSpawnRequest,
    ) -> Result<BackgroundTaskId, BackgroundCommandError> {
        if let Some(timeout) = req.timeout
            && (timeout.is_zero() || Instant::now().checked_add(timeout).is_none())
        {
            return Err(BackgroundCommandError::InvalidArgument(
                "timeout_secs must be positive and representable".to_string(),
            ));
        }
        let limits = self.inner.limits();
        if limits.stream_ring_bytes == 0 || limits.max_running == 0 {
            return Err(BackgroundCommandError::InvalidArgument(
                "background limits must be non-zero".to_string(),
            ));
        }
        let preview = bounded_text(&req.command_label, MAX_PREVIEW_BYTES);
        let (full_command, command_truncated) =
            clean_command_text(&req.command_label, MAX_COMMAND_STORE_BYTES);
        let owner_label = match &req.owner {
            WriterId::Root => "root".to_string(),
            WriterId::Subagent(id) => id.as_str().to_string(),
        };

        let mut map = self.inner.lock_map();
        if map.admission_closed || !self.inner.admission_open.load(Ordering::Acquire) {
            return Err(BackgroundCommandError::AdmissionClosed);
        }
        let mut active_ids = Vec::new();
        for job in map.jobs.values() {
            if job.is_active() {
                active_ids.push(job.id.as_str().to_string());
            }
        }
        if active_ids.len() >= limits.max_running {
            active_ids.sort();
            return Err(BackgroundCommandError::TooManyRunning {
                active: active_ids.len(),
                max: limits.max_running,
                ids: active_ids.join(", "),
            });
        }
        let pending_unpinned = map
            .jobs
            .values()
            .filter(|job| {
                job.notice_pending.load(Ordering::Acquire)
                    && !job.notice_pinned.load(Ordering::Acquire)
            })
            .count();
        if pending_unpinned >= MAX_UNPINNED_PENDING_NOTICES {
            return Err(BackgroundCommandError::PendingNoticeBacklog {
                pending: pending_unpinned,
                max: MAX_UNPINNED_PENDING_NOTICES,
            });
        }

        let mut command = req.command;
        let mut child = command
            .spawn()
            .map_err(|error| BackgroundCommandError::Spawn(error.to_string()))?;
        let group = Arc::new(GroupController::new(child.id()));
        let group_token = WorkerGroupToken(Arc::clone(&group));
        let stdin = child.stdin.take();
        let Some(stdout) = child.stdout.take() else {
            drop(group_token);
            return Err(BackgroundCommandError::Spawn(
                "background child process missing stdout pipe".to_string(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            drop(group_token);
            return Err(BackgroundCommandError::Spawn(
                "background child process missing stderr pipe".to_string(),
            ));
        };
        let id = BackgroundTaskId::generate()
            .map_err(|error| BackgroundCommandError::Identity(error.to_string()))?;
        let spawn_seq = self.inner.next_spawn_seq.fetch_add(1, Ordering::Relaxed);
        let (watch_tx, _) = watch::channel(0u64);
        let (kill_tx, kill_rx) = watch::channel::<Option<KillMode>>(None);
        let job = Arc::new(JobShared {
            id: id.clone(),
            spawn_seq,
            owner_label,
            command_preview: preview,
            full_command,
            command_truncated,
            started_at: Instant::now(),
            limits,
            state: Mutex::new(JobState {
                status: BackgroundTaskStatus::Running,
                exit_code: None,
                signal: None,
                detail: None,
                ended_at: None,
                stdout: ByteRing::new(limits.stream_ring_bytes),
                stderr: ByteRing::new(limits.stream_ring_bytes),
                lines: LineTail::new(),
            }),
            watch_tx,
            kill_tx,
            group: Arc::clone(&group),
            abort_handle: Mutex::new(None),
            notice_pending: AtomicBool::new(false),
            notice_pinned: AtomicBool::new(false),
            finished_seq: AtomicU64::new(0),
            seq_counter: Arc::clone(&self.inner.seq_counter),
            admission_open: Arc::clone(&self.inner.admission_open),
        });
        map.jobs.insert(id.clone(), Arc::clone(&job));

        // Constructed synchronously and moved into the future: dropping the
        // task before its first poll still drops the guard.
        let exit_guard = JobExitGuard {
            job: Arc::clone(&job),
            seq_counter: Arc::clone(&self.inner.seq_counter),
            admission_open: Arc::clone(&self.inner.admission_open),
        };
        let future = run_background_job(BackgroundWorkerParts {
            job: Arc::clone(&job),
            child,
            stdin,
            stdout,
            stderr,
            request_payload: req.request_payload,
            handshake_timeout: req.handshake_timeout,
            timeout: req.timeout,
            kill_rx,
            shutdown_token: self.inner.shutdown_token.clone(),
            weak_inner: Arc::downgrade(&self.inner),
            group_token,
            exit_guard,
        });
        let handle = self.inner.tracker.spawn(future);
        *job.abort_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle.abort_handle());
        self.inner
            .evict_terminal_locked(&mut map, limits.retained_finished);
        Ok(id)
    }

    pub fn close_admission(&self) {
        let jobs = {
            let mut map = self.inner.lock_map();
            map.admission_closed = true;
            self.inner.admission_open.store(false, Ordering::Release);
            self.inner.tracker.close();
            self.inner.shutdown_token.cancel();
            map.jobs.values().cloned().collect::<Vec<_>>()
        };
        for job in jobs {
            job.notice_pending.store(false, Ordering::Release);
            job.kill_tx.send_replace(Some(KillMode::Force));
        }
    }

    pub fn is_admission_closed(&self) -> bool {
        self.inner.lock_map().admission_closed
    }

    pub async fn drain_within(&self, timeout: Duration) -> BackgroundDrain {
        self.close_admission();
        if tokio::time::timeout(timeout, self.inner.tracker.wait())
            .await
            .is_ok()
        {
            return BackgroundDrain::Settled;
        }
        let handles: Vec<tokio::task::AbortHandle> = {
            let map = self.inner.lock_map();
            map.jobs
                .values()
                .filter_map(|job| {
                    job.abort_handle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .map(|h| h.clone())
                })
                .collect()
        };
        for handle in handles {
            handle.abort();
        }
        if tokio::time::timeout(Duration::from_secs(1), self.inner.tracker.wait())
            .await
            .is_ok()
        {
            BackgroundDrain::Settled
        } else {
            tracing::warn!(
                timeout_ms = timeout.as_millis(),
                "background command workers did not drain within deadline"
            );
            BackgroundDrain::StillRunning
        }
    }

    fn get_job(&self, id: &BackgroundTaskId) -> Option<Arc<JobShared>> {
        self.inner.lock_map().jobs.get(id).cloned()
    }

    // Read-only UI view: holds map once (never re-locks via get_job) and never
    // touches notice flags, pinning, or eviction.
    pub fn ui_snapshot(
        &self,
        detail_for: Option<&BackgroundTaskId>,
        max_lines: usize,
    ) -> BackgroundUiSnapshot {
        let map = self.inner.lock_map();
        let mut tagged: Vec<(u64, BackgroundJobSummary)> = Vec::with_capacity(map.jobs.len());
        for job in map.jobs.values() {
            let summary = {
                let st = job.lock_state();
                let is_active = matches!(
                    st.status,
                    BackgroundTaskStatus::Running | BackgroundTaskStatus::Cancelling
                );
                BackgroundJobSummary {
                    task_id: job.id.as_str().to_string(),
                    status: st.status,
                    owner: job.owner_label.clone(),
                    command_preview: job.command_preview.clone(),
                    started_at: job.started_at.into_std(),
                    ended_at: st.ended_at.map(Instant::into_std),
                    exit_code: st.exit_code,
                    signal: st.signal,
                    is_active,
                }
            };
            tagged.push((job.spawn_seq, summary));
        }
        tagged.sort_by(|a, b| {
            b.1.is_active
                .cmp(&a.1.is_active)
                .then_with(|| b.0.cmp(&a.0))
        });
        let jobs = tagged.into_iter().map(|(_, summary)| summary).collect();

        let detail = detail_for.and_then(|id| map.jobs.get(id)).map(|job| {
            let st = job.lock_state();
            let mut candidates: Vec<BackgroundOutputLine> =
                st.lines.completed.iter().cloned().collect();
            if !st.lines.partial_stdout.is_empty() {
                candidates.push(partial_output_line(
                    &st.lines.partial_stdout,
                    st.lines.partial_stdout_elapsed_secs,
                ));
            }
            if !st.lines.partial_stderr.is_empty() {
                candidates.push(partial_output_line(
                    &st.lines.partial_stderr,
                    st.lines.partial_stderr_elapsed_secs,
                ));
            }
            let has_more_lines = st.lines.dropped_completed > 0 || candidates.len() > max_lines;
            let lines = candidates.split_off(candidates.len().saturating_sub(max_lines));
            let summary = BackgroundJobSummary {
                task_id: job.id.as_str().to_string(),
                status: st.status,
                owner: job.owner_label.clone(),
                command_preview: job.command_preview.clone(),
                started_at: job.started_at.into_std(),
                ended_at: st.ended_at.map(Instant::into_std),
                exit_code: st.exit_code,
                signal: st.signal,
                is_active: matches!(
                    st.status,
                    BackgroundTaskStatus::Running | BackgroundTaskStatus::Cancelling
                ),
            };
            BackgroundJobDetail {
                summary,
                command: job.full_command.clone(),
                command_truncated: job.command_truncated,
                lines,
                has_more_lines,
                detail: st
                    .detail
                    .as_deref()
                    .map(|d| bounded_text(d, MAX_DETAIL_BYTES)),
            }
        });

        BackgroundUiSnapshot { jobs, detail }
    }

    pub fn request_kill_for_ui(&self, raw_task_id: &str, force: bool) -> bool {
        let Ok(id) = BackgroundTaskId::try_from(raw_task_id) else {
            return false;
        };
        let job = {
            let map = self.inner.lock_map();
            map.jobs.get(&id).cloned()
        };
        let Some(job) = job else {
            return false;
        };
        if job.status().is_terminal() {
            return true;
        }
        // Worker/GroupController owns all process-group signals; watch replace
        // never panics if the receiver is gone.
        job.kill_tx.send_replace(Some(if force {
            KillMode::Force
        } else {
            KillMode::Graceful
        }));
        true
    }

    pub(crate) fn prepare_notice_batch(
        &self,
        limit: usize,
    ) -> Vec<(BackgroundTaskId, u64, Message)> {
        if limit == 0 || self.inner.lock_map().admission_closed {
            return Vec::new();
        }
        let limit = limit.min(MAX_NOTICE_BATCH);
        let selected: Vec<Arc<JobShared>> = {
            let map = self.inner.lock_map();
            if map.admission_closed {
                return Vec::new();
            }
            let already_pinned = map
                .jobs
                .values()
                .filter(|job| job.notice_pinned.load(Ordering::Acquire))
                .count();
            let budget = MAX_NOTICE_BATCH.saturating_sub(already_pinned).min(limit);
            if budget == 0 {
                return Vec::new();
            }
            let mut candidates: Vec<Arc<JobShared>> = map
                .jobs
                .values()
                .filter(|job| {
                    job.notice_pending.load(Ordering::Acquire)
                        && !job.notice_pinned.load(Ordering::Acquire)
                })
                .cloned()
                .collect();
            candidates.sort_by_key(|job| job.finished_seq.load(Ordering::Relaxed));
            let mut chosen: Vec<Arc<JobShared>> = Vec::new();
            for job in candidates {
                if chosen.len() >= budget {
                    break;
                }
                // Re-check under map lock so only unpinned jobs are pinned once.
                if job.notice_pending.load(Ordering::Acquire)
                    && !job.notice_pinned.load(Ordering::Acquire)
                {
                    job.notice_pinned.store(true, Ordering::Release);
                    chosen.push(job);
                }
            }
            chosen
        };

        let mut out = Vec::with_capacity(selected.len());
        for job in selected {
            let seq = job.finished_seq.load(Ordering::Relaxed);
            let (status, code) = {
                let st = job.lock_state();
                (st.status, st.exit_code)
            };
            let status_text = match code {
                Some(code) => format!("{} (exit code {code})", status_label(status)),
                None => status_label(status).to_string(),
            };
            let content = format!(
                "Background command {} finished ({status_text}). Call bash_output with task_id=\"{}\" to inspect output.",
                job.id.as_str(),
                job.id.as_str()
            );
            out.push((
                job.id.clone(),
                seq,
                Message {
                    role: Role::System,
                    content,
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            ));
        }
        out
    }

    pub(crate) fn complete_notice_batch(&self, batch: &[(BackgroundTaskId, u64)], delivered: bool) {
        {
            let mut map = self.inner.lock_map();
            for (id, seq) in batch {
                if let Some(job) = map.jobs.get(id) {
                    if delivered && job.finished_seq.load(Ordering::Relaxed) == *seq {
                        job.notice_pending.store(false, Ordering::Release);
                    }
                    job.notice_pinned.store(false, Ordering::Release);
                }
            }
            self.inner
                .evict_terminal_locked(&mut map, self.inner.limits().retained_finished);
        }
    }

    fn clear_notice_for(&self, job: &Arc<JobShared>) {
        let mut map = self.inner.lock_map();
        job.notice_pending.store(false, Ordering::Release);
        self.inner
            .evict_terminal_locked(&mut map, self.inner.limits().retained_finished);
    }

    async fn output_tool(
        &self,
        args: &BashOutputArgs,
        policy_max_bytes: usize,
    ) -> Result<String, ToolError> {
        if let Some(wait) = args.wait_secs {
            let max_wait = self.inner.limits().max_wait_secs.min(60);
            if wait > max_wait {
                return Err(ToolError::InvalidArguments(format!(
                    "`wait_secs` must be at most {max_wait} seconds"
                )));
            }
        }
        let Some(raw_id) = args.task_id.as_deref() else {
            if args.stdout_offset.is_some()
                || args.stderr_offset.is_some()
                || args.wait_secs.is_some()
            {
                return Err(ToolError::InvalidArguments(
                    "`stdout_offset`, `stderr_offset`, and `wait_secs` require `task_id`"
                        .to_string(),
                ));
            }
            return self.list_jobs_json(args.max_bytes, policy_max_bytes);
        };

        let id = BackgroundTaskId::try_from(raw_id).map_err(|_| {
            ToolError::InvalidArguments(format!(
                "invalid `task_id` {raw_id:?}; expected bg_<32 lowercase hex>"
            ))
        })?;
        let job = self.get_job(&id).ok_or_else(|| {
            ToolError::InvalidArguments(format!(
                "unknown background task {id}: IDs are runtime-local and up to {} terminal jobs are retained before eviction; call bash_output without task_id to list current jobs",
                self.inner.limits().retained_finished
            ))
        })?;

        let wait_secs = args.wait_secs.unwrap_or(0);
        let mut wait_timed_out = false;
        let offsets = OutputOffsets {
            stdout: args.stdout_offset,
            stderr: args.stderr_offset,
        };
        let (mut rx, baseline, should_wait) = {
            let st = job.lock_state();
            let mut rx = job.watch_tx.subscribe();
            drop(rx.borrow_and_update());
            let baseline = (st.stdout.end(), st.stderr.end());
            let should_wait = if wait_secs == 0 || st.status.is_terminal() {
                false
            } else {
                let unread_explicit = offsets.stdout.is_some_and(|off| off < baseline.0)
                    || offsets.stderr.is_some_and(|off| off < baseline.1);
                !unread_explicit
            };
            (rx, baseline, should_wait)
        };

        if should_wait {
            let deadline = Instant::now()
                .checked_add(Duration::from_secs(wait_secs))
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            loop {
                let met = {
                    let st = job.lock_state();
                    st.status.is_terminal()
                        || st.stdout.end() > baseline.0
                        || st.stderr.end() > baseline.1
                };
                if met {
                    break;
                }
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    _ = &mut sleep => {
                        wait_timed_out = true;
                        break;
                    }
                }
            }
        }

        let (bytes, terminal) = {
            let st = job.lock_state();
            let terminal = st.status.is_terminal();
            let bytes = build_output_json(
                &job,
                &st,
                &offsets,
                args.max_bytes,
                policy_max_bytes,
                wait_timed_out,
            )
            .map_err(|message| ToolError::Execution {
                message: format!("serialize bash_output result: {message}"),
            })?;
            (bytes, terminal)
        };
        if terminal {
            self.clear_notice_for(&job);
        }
        String::from_utf8(bytes).map_err(|error| ToolError::Execution {
            message: format!("background output was not valid UTF-8: {error}"),
        })
    }

    fn list_jobs_json(
        &self,
        max_bytes: Option<usize>,
        policy_max_bytes: usize,
    ) -> Result<String, ToolError> {
        let jobs: Vec<Arc<JobShared>> = {
            let map = self.inner.lock_map();
            let mut jobs: Vec<Arc<JobShared>> = map.jobs.values().cloned().collect();
            jobs.sort_by_key(|job| std::cmp::Reverse(job.spawn_seq));
            jobs
        };
        let summaries: Vec<ListEntry> = jobs.iter().map(|job| ListEntry::from_job(job)).collect();
        let total_count = summaries.len();
        let cap = max_bytes.unwrap_or(policy_max_bytes).min(policy_max_bytes);

        let make = |count: usize| {
            serde_json::to_vec(&serde_json::json!({
                "tasks": &summaries[..count],
                "total_count": total_count,
                "returned_count": count,
            }))
        };
        let minimal = make(0).map_err(|e| ToolError::Execution {
            message: e.to_string(),
        })?;
        if minimal.len() > policy_max_bytes {
            return Err(ToolError::Execution {
                message: format!(
                    "configured max_output_bytes ({policy_max_bytes}) is too small for a bash_output list envelope ({} bytes minimum)",
                    minimal.len()
                ),
            });
        }

        let mut lo = 0usize;
        let mut hi = total_count;
        let mut best: Vec<u8> = minimal;
        while lo <= hi {
            let mid = (lo + hi) / 2;
            match make(mid) {
                Ok(bytes) if bytes.len() <= policy_max_bytes && bytes.len() <= cap => {
                    best = bytes;
                    lo = mid + 1;
                }
                _ => {
                    if mid == 0 {
                        break;
                    }
                    hi = mid - 1;
                }
            }
        }
        let bytes = best;
        String::from_utf8(bytes).map_err(|error| ToolError::Execution {
            message: error.to_string(),
        })
    }

    async fn kill_tool(
        &self,
        args: &BashKillArgs,
        policy_max_bytes: usize,
    ) -> Result<String, ToolError> {
        let id = BackgroundTaskId::try_from(args.task_id.as_str()).map_err(|_| {
            ToolError::InvalidArguments(format!(
                "invalid `task_id` {:?}; expected bg_<32 lowercase hex>",
                args.task_id
            ))
        })?;
        let job = self.get_job(&id).ok_or_else(|| {
            ToolError::InvalidArguments(format!(
                "unknown background task {id}; call bash_output without task_id to list retained jobs"
            ))
        })?;
        let already_terminal = job.status().is_terminal();
        if !already_terminal {
            job.kill_tx.send_replace(Some(if args.force {
                KillMode::Force
            } else {
                KillMode::Graceful
            }));
            let mut rx = job.watch_tx.subscribe();
            drop(rx.borrow_and_update());
            let timeout = job.limits.bash_kill_wait_timeout;
            let deadline = Instant::now()
                .checked_add(timeout)
                .unwrap_or_else(Instant::now);
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            loop {
                if job.status().is_terminal() {
                    break;
                }
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || job.status().is_terminal() {
                            break;
                        }
                    }
                    _ = &mut sleep => break,
                }
            }
        }

        let (status, code, signal, terminal) = {
            let st = job.lock_state();
            (st.status, st.exit_code, st.signal, st.status.is_terminal())
        };
        if terminal {
            self.clear_notice_for(&job);
        }
        let mut value = serde_json::json!({
            "task_id": id.as_str(),
            "status": status_label(status),
            "already_terminal": already_terminal,
        });
        if let Some(code) = code {
            value["exit_code"] = serde_json::json!(code);
        }
        if let Some(signal) = signal {
            value["signal"] = serde_json::json!(signal);
        }
        let bytes = serde_json::to_vec(&value).map_err(|error| ToolError::Execution {
            message: error.to_string(),
        })?;
        if bytes.len() > policy_max_bytes {
            return Err(ToolError::Execution {
                message: format!(
                    "configured max_output_bytes ({policy_max_bytes}) is too small for bash_kill result"
                ),
            });
        }
        String::from_utf8(bytes).map_err(|error| ToolError::Execution {
            message: error.to_string(),
        })
    }

    #[cfg(test)]
    pub(crate) fn active_count_for_tests(&self) -> usize {
        self.inner
            .lock_map()
            .jobs
            .values()
            .filter(|job| job.is_active())
            .count()
    }

    #[cfg(test)]
    pub(crate) fn job_status_for_tests(
        &self,
        id: &BackgroundTaskId,
    ) -> Option<BackgroundTaskStatus> {
        self.get_job(id).map(|job| job.status())
    }

    #[cfg(test)]
    pub(crate) fn test_job_ids(&self) -> Vec<BackgroundTaskId> {
        let mut ids: Vec<_> = self.inner.lock_map().jobs.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[cfg(unix)]
    #[cfg(test)]
    pub(crate) fn test_group_pgid(&self, id: &BackgroundTaskId) -> Option<i32> {
        self.get_job(id).map(|job| job.group.pgid)
    }

    #[cfg(test)]
    pub(crate) fn abort_job_for_tests(&self, id: &BackgroundTaskId) {
        if let Some(job) = self.get_job(id)
            && let Some(handle) = job
                .abort_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
        {
            handle.abort();
        }
    }
}

fn status_label(status: BackgroundTaskStatus) -> &'static str {
    match status {
        BackgroundTaskStatus::Running => "running",
        BackgroundTaskStatus::Cancelling => "cancelling",
        BackgroundTaskStatus::Exited => "exited",
        BackgroundTaskStatus::Killed => "killed",
        BackgroundTaskStatus::TimedOut => "timed_out",
        BackgroundTaskStatus::Failed => "failed",
    }
}

fn bounded_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

fn clean_command_text(raw: &str, max_bytes: usize) -> (String, bool) {
    let mut out = String::new();
    let mut truncated = false;
    for ch in raw.chars() {
        let mapped = match ch {
            '\r' | '\t' => ' ',
            '\n' => '\n',
            other if other.is_control() => continue,
            other => other,
        };
        if truncated || out.len() + mapped.len_utf8() > max_bytes {
            truncated = true;
            continue;
        }
        out.push(mapped);
    }
    (out, truncated)
}

fn clean_line_text(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        let mapped = if ch == '\t' {
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            ch
        };
        if out.len() + mapped.len_utf8() > MAX_LINE_TEXT_BYTES {
            break;
        }
        out.push(mapped);
    }
    out
}

fn partial_output_line(bytes: &[u8], elapsed_secs: u64) -> BackgroundOutputLine {
    let line_bytes = match bytes.iter().rposition(|&b| b == b'\r') {
        Some(pos) => &bytes[pos + 1..],
        None => bytes,
    };
    BackgroundOutputLine {
        elapsed_secs,
        text: clean_line_text(&String::from_utf8_lossy(line_bytes)),
    }
}

fn unix_signal(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

#[derive(Deserialize, JsonSchema)]
struct BashOutputArgs {
    /// Background task ID (bg_...). Omit to list all retained jobs with compact status summaries.
    #[serde(default)]
    task_id: Option<String>,
    /// Raw byte offset in stdout to read from. Omit for the newest stdout tail. Only valid with task_id.
    #[serde(default)]
    stdout_offset: Option<u64>,
    /// Raw byte offset in stderr to read from. Omit for the newest stderr tail. Only valid with task_id.
    #[serde(default)]
    stderr_offset: Option<u64>,
    /// Maximum total raw bytes across stdout and stderr (default min(32768, remaining budget); 0 returns metadata and offsets with empty streams). The serialized result is also capped to fit max_output_bytes.
    #[serde(default)]
    max_bytes: Option<usize>,
    /// With task_id: wait up to this many seconds (0..=60, default 0) until the job exits or new output arrives. Timeout returns the current snapshot with wait_timed_out=true. Only valid with task_id.
    #[serde(default)]
    wait_secs: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct BashKillArgs {
    /// Background task ID (bg_...) returned by bash with run_in_background=true. Never an OS PID.
    task_id: String,
    /// Send SIGKILL immediately instead of SIGTERM followed by SIGKILL after a short grace. Defaults to false.
    #[serde(default)]
    force: bool,
}

#[derive(Debug)]
pub struct BashOutputTool;

impl Named for BashOutputTool {
    fn name(&self) -> &'static str {
        BASH_OUTPUT
    }
}

#[async_trait]
impl Tool for BashOutputTool {
    fn description(&self) -> &'static str {
        "Inspect background jobs started with bash(run_in_background=true), without host approval. Omit task_id to list retained jobs. With task_id, returns status, exit code, bounded stdout/stderr slices, raw byte cursors (next_*_offset), and dropped-byte counts. Omit offsets for the newest tail (start_offset shows the retained range returned, oldest_available_offset the oldest retained byte); pass next_*_offset for incremental reads. Set wait_secs (0..=60) to wait for new output or exit. Never spawns a process and never accepts an OS PID."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<BashOutputArgs>()
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: BashOutputArgs = serde_json::from_str(raw_args)?;
        let content = ctx
            .background_commands()
            .output_tool(&args, ctx.policy().max_output_bytes())
            .await?;
        Ok(content.into())
    }
}

#[derive(Debug)]
pub struct BashKillTool;

impl Named for BashKillTool {
    fn name(&self) -> &'static str {
        BASH_KILL
    }
}

#[async_trait]
impl Tool for BashKillTool {
    fn description(&self) -> &'static str {
        "Stop one background job started by bash(run_in_background=true) by its bg_ task_id, never by OS PID, without host approval. Sends SIGTERM to its process group then SIGKILL after a grace deadline (force=true sends SIGKILL immediately); escalation continues in the session manager even if this call is cancelled. Idempotent: killing an already-terminal job returns its status with already_terminal=true. Unknown IDs error and can be listed with bash_output."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<BashKillArgs>()
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: BashKillArgs = serde_json::from_str(raw_args)?;
        let content = ctx
            .background_commands()
            .kill_tool(&args, ctx.policy().max_output_bytes())
            .await?;
        Ok(content.into())
    }
}

#[derive(Clone, Copy)]
struct OutputOffsets {
    stdout: Option<u64>,
    stderr: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
struct StreamSliceJson {
    stdout: String,
    stderr: String,
    stdout_start_offset: u64,
    stderr_start_offset: u64,
    next_stdout_offset: u64,
    next_stderr_offset: u64,
    stdout_has_more: bool,
    stderr_has_more: bool,
    stdout_dropped_bytes: u64,
    stderr_dropped_bytes: u64,
    stdout_oldest_available_offset: u64,
    stderr_oldest_available_offset: u64,
}

#[derive(Serialize)]
struct OutputEnvelope<'a> {
    task_id: &'a str,
    status: BackgroundTaskStatus,
    owner: &'a str,
    command_preview: &'a str,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
    wait_timed_out: bool,
    #[serde(flatten)]
    streams: StreamSliceJson,
}

#[derive(Serialize)]
struct ListEntry {
    task_id: String,
    status: BackgroundTaskStatus,
    owner: String,
    command_preview: String,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
}

impl ListEntry {
    fn from_job(job: &JobShared) -> Self {
        let st = job.lock_state();
        let now = Instant::now();
        let end = st.ended_at.unwrap_or(now);
        ListEntry {
            task_id: job.id.as_str().to_string(),
            status: st.status,
            owner: job.owner_label.clone(),
            command_preview: bounded_text(&job.command_preview, MAX_LIST_PREVIEW_BYTES),
            elapsed_ms: end.saturating_duration_since(job.started_at).as_millis() as u64,
            exit_code: st.exit_code,
            signal: st.signal,
        }
    }
}

fn build_output_json(
    job: &JobShared,
    st: &JobState,
    offsets: &OutputOffsets,
    max_bytes: Option<usize>,
    policy_max_bytes: usize,
    wait_timed_out: bool,
) -> Result<Vec<u8>, String> {
    let elapsed_ms = st
        .ended_at
        .unwrap_or_else(Instant::now)
        .saturating_duration_since(job.started_at)
        .as_millis() as u64;
    let finished_ms = st
        .ended_at
        .map(|end| end.saturating_duration_since(job.started_at).as_millis() as u64);

    let serialize_for = |s_take: usize, e_take: usize| -> Result<Vec<u8>, String> {
        let s = slice_exact(&st.stdout, offsets.stdout, s_take);
        let e = slice_exact(&st.stderr, offsets.stderr, e_take);
        let next_s = s.start_offset + s.bytes.len() as u64;
        let next_e = e.start_offset + e.bytes.len() as u64;
        let env = OutputEnvelope {
            task_id: job.id.as_str(),
            status: st.status,
            owner: &job.owner_label,
            command_preview: &job.command_preview,
            elapsed_ms,
            finished_elapsed_ms: finished_ms,
            exit_code: st.exit_code,
            signal: st.signal,
            detail: st.detail.as_deref(),
            wait_timed_out,
            streams: StreamSliceJson {
                stdout: String::from_utf8_lossy(&s.bytes).into_owned(),
                stderr: String::from_utf8_lossy(&e.bytes).into_owned(),
                stdout_start_offset: s.start_offset,
                stderr_start_offset: e.start_offset,
                next_stdout_offset: next_s,
                next_stderr_offset: next_e,
                stdout_has_more: next_s < s.end,
                stderr_has_more: next_e < e.end,
                stdout_dropped_bytes: s.dropped,
                stderr_dropped_bytes: e.dropped,
                stdout_oldest_available_offset: s.oldest,
                stderr_oldest_available_offset: e.oldest,
            },
        };
        serde_json::to_vec(&env).map_err(|error| error.to_string())
    };

    let empty = serialize_for(0, 0)?;
    if empty.len() > policy_max_bytes {
        return Err(format!(
            "configured max_output_bytes ({policy_max_bytes}) is smaller than bash_output minimal envelope ({})",
            empty.len()
        ));
    }

    let budget_after_minimal = policy_max_bytes.saturating_sub(empty.len());
    let cap = max_bytes
        .unwrap_or(job.limits.default_output_cap)
        .min(budget_after_minimal);

    let s_avail = stream_avail(&st.stdout, offsets.stdout);
    let e_avail = stream_avail(&st.stderr, offsets.stderr);
    let alloc = |n: usize| -> (usize, usize) {
        let s0 = (n / 2).min(s_avail);
        let e0 = n.saturating_sub(s0).min(e_avail);
        let s1 = n.saturating_sub(e0).min(s_avail);
        (s1, e0)
    };
    let make_for_total = |n: usize| {
        let (s_take, e_take) = alloc(n);
        serialize_for(s_take, e_take)
    };

    let mut lo = 0usize;
    let mut hi = cap;
    let mut best: Vec<u8> = empty;
    while lo <= hi {
        let mid = (lo + hi) / 2;
        match make_for_total(mid) {
            Ok(bytes) if bytes.len() <= policy_max_bytes => {
                best = bytes;
                lo = mid + 1;
            }
            _ => {
                if mid == 0 {
                    break;
                }
                hi = mid - 1;
            }
        }
    }
    Ok(best)
}

fn stream_avail(ring: &ByteRing, requested: Option<u64>) -> usize {
    let start = ring.start;
    let end = ring.end();
    match requested {
        Some(req) => (end - req.clamp(start, end)) as usize,
        None => (end - start) as usize,
    }
}

struct RawSlice {
    bytes: Vec<u8>,
    start_offset: u64,
    dropped: u64,
    oldest: u64,
    end: u64,
}

fn slice_exact(ring: &ByteRing, requested: Option<u64>, take: usize) -> RawSlice {
    let start_ring = ring.start;
    let end = ring.end();
    let (from, dropped) = match requested {
        Some(req) => (req.clamp(start_ring, end), start_ring.saturating_sub(req)),
        None => (end.saturating_sub(take as u64).max(start_ring), 0),
    };
    let (start_offset, bytes) = ring.slice(from, take);
    RawSlice {
        bytes,
        start_offset,
        dropped,
        oldest: start_ring,
        end,
    }
}

struct ReaderSet {
    stdout: Option<tokio::task::JoinHandle<io::Result<()>>>,
    stderr: Option<tokio::task::JoinHandle<io::Result<()>>>,
    stdout_done: bool,
    stderr_done: bool,
}

impl ReaderSet {
    fn new(
        stdout: tokio::task::JoinHandle<io::Result<()>>,
        stderr: tokio::task::JoinHandle<io::Result<()>>,
    ) -> Self {
        Self {
            stdout: Some(stdout),
            stderr: Some(stderr),
            stdout_done: false,
            stderr_done: false,
        }
    }

    /// Waits up to `grace` for unfinished readers using fixed-deadline select
    /// branches. JoinHandles stay inside `self`, so cancelling `drain_for` never
    /// detaches a reader task.
    async fn drain_for(&mut self, grace: Duration) -> bool {
        let deadline = Instant::now()
            .checked_add(grace)
            .unwrap_or_else(Instant::now);
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);
        let Self {
            stdout,
            stderr,
            stdout_done,
            stderr_done,
        } = self;

        loop {
            if *stdout_done && *stderr_done {
                return true;
            }
            tokio::select! {
                res = async {
                    match stdout.as_mut() {
                        Some(h) => (&mut *h).await,
                        None => std::future::pending::<Result<io::Result<()>, tokio::task::JoinError>>().await,
                    }
                }, if !*stdout_done => {
                    *stdout_done = true;
                    match res {
                        Ok(inner) => log_reader_result("stdout", inner),
                        Err(error) if error.is_cancelled() => {}
                        Err(error) => tracing::warn!(%error, "stdout reader task panicked"),
                    }
                }
                res = async {
                    match stderr.as_mut() {
                        Some(h) => (&mut *h).await,
                        None => std::future::pending::<Result<io::Result<()>, tokio::task::JoinError>>().await,
                    }
                }, if !*stderr_done => {
                    *stderr_done = true;
                    match res {
                        Ok(inner) => log_reader_result("stderr", inner),
                        Err(error) if error.is_cancelled() => {}
                        Err(error) => tracing::warn!(%error, "stderr reader task panicked"),
                    }
                }
                _ = &mut sleep => return false,
            }
        }
    }

    fn abort_all(&self) {
        if !self.stdout_done
            && let Some(h) = self.stdout.as_ref()
        {
            h.abort();
        }
        if !self.stderr_done
            && let Some(h) = self.stderr.as_ref()
        {
            h.abort();
        }
    }
}

impl Drop for ReaderSet {
    fn drop(&mut self) {
        self.abort_all();
    }
}

fn log_reader_result(label: &str, result: io::Result<()>) {
    if let Err(error) = result {
        tracing::debug!(%error, stream = label, "background reader task ended with I/O error");
    }
}

async fn read_into_ring<R>(
    mut reader: R,
    is_stderr: bool,
    job: Arc<JobShared>,
    err_tx: mpsc::UnboundedSender<String>,
) -> io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => return Ok(()),
            Ok(n) => {
                let elapsed_secs = job.started_at.elapsed().as_secs();
                {
                    let mut st = job.lock_state();
                    if is_stderr {
                        st.stderr.feed(&chunk[..n]);
                    } else {
                        st.stdout.feed(&chunk[..n]);
                    }
                    st.lines.push_bytes(&chunk[..n], is_stderr, elapsed_secs);
                }
                job.bump();
            }
            Err(error) => {
                let label = if is_stderr { "stderr" } else { "stdout" };
                let _ = err_tx.send(format!("background {label} read failed: {error}"));
                return Err(error);
            }
        }
    }
}

struct BackgroundWorkerParts {
    job: Arc<JobShared>,
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    request_payload: Option<Vec<u8>>,
    handshake_timeout: Duration,
    timeout: Option<Duration>,
    kill_rx: watch::Receiver<Option<KillMode>>,
    shutdown_token: CancellationToken,
    weak_inner: Weak<ManagerInner>,
    group_token: WorkerGroupToken,
    exit_guard: JobExitGuard,
}

enum TerminalKind {
    Completed(std::process::ExitStatus),
    Killed,
    TimedOut,
    Failed(String),
}

async fn run_background_job(parts: BackgroundWorkerParts) {
    let BackgroundWorkerParts {
        job,
        mut child,
        stdin,
        stdout,
        stderr,
        request_payload,
        handshake_timeout,
        timeout,
        mut kill_rx,
        shutdown_token,
        weak_inner,
        group_token,
        exit_guard,
    } = parts;
    let _exit_guard = exit_guard;
    let _group_token = group_token;
    let limits = job.limits;

    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<String>();
    let mut readers = ReaderSet::new(
        tokio::spawn(read_into_ring(
            stdout,
            false,
            Arc::clone(&job),
            err_tx.clone(),
        )),
        tokio::spawn(read_into_ring(stderr, true, Arc::clone(&job), err_tx)),
    );

    type HandshakeFuture = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;
    let mut handshake: Option<HandshakeFuture> = match (request_payload, stdin) {
        (Some(payload), Some(mut stdin)) => Some(Box::pin(async move {
            stdin.write_all(&payload).await?;
            stdin.shutdown().await
        })),
        _ => None,
    };
    let now = Instant::now();
    let handshake_deadline = now
        .checked_add(handshake_timeout)
        .unwrap_or_else(|| now + Duration::from_secs(FAR_FUTURE_SECS));
    let mut handshake_sleep = Box::pin(tokio::time::sleep_until(handshake_deadline));

    let timeout_instant = timeout.and_then(|t| now.checked_add(t));
    let timeout_sleep = timeout_instant
        .map(tokio::time::sleep_until)
        .unwrap_or_else(|| tokio::time::sleep_until(now + Duration::from_secs(FAR_FUTURE_SECS)));
    let mut timeout_sleep = Box::pin(timeout_sleep);
    let mut grace_deadline: Option<Instant> = None;
    let mut grace_sleep = Box::pin(tokio::time::sleep_until(
        now + Duration::from_secs(FAR_FUTURE_SECS),
    ));

    let mut kill_open = true;
    let mut readers_alive = true;
    let mut graceful_kill_requested = false;

    let outcome: TerminalKind = {
        let child_wait = child.wait();
        tokio::pin!(child_wait);
        loop {
            tokio::select! {
                biased;

                _ = shutdown_token.cancelled() => {
                    break TerminalKind::Killed;
                }

                res = &mut child_wait => {
                    match res {
                        Ok(status) => break TerminalKind::Completed(status),
                        Err(error) => {
                            break TerminalKind::Failed(format!("Failed to wait for bash process: {error}"));
                        }
                    }
                }

                changed = kill_rx.changed(), if kill_open => {
                    match changed {
                        Ok(()) => {
                            let mode = { let guard = kill_rx.borrow_and_update(); *guard };
                            match mode {
                                Some(KillMode::Force) => break TerminalKind::Killed,
                                Some(KillMode::Graceful) => {
                                    graceful_kill_requested = true;
                                    let mut st = job.lock_state();
                                    if st.status.is_terminal() {
                                        drop(st);
                                        break TerminalKind::Killed;
                                    }
                                    if grace_deadline.is_none() {
                                        st.status = BackgroundTaskStatus::Cancelling;
                                        drop(st);
                                        if job.group.graceful_term() {
                                            let deadline = Instant::now() + limits.kill_grace;
                                            grace_deadline = Some(deadline);
                                            grace_sleep.as_mut().reset(deadline);
                                        }
                                        job.bump();
                                    }
                                }
                                None => {}
                            }
                        }
                        Err(_) => kill_open = false,
                    }
                }

                _ = &mut grace_sleep, if grace_deadline.is_some() => {
                    break TerminalKind::Killed;
                }

                _ = &mut timeout_sleep, if timeout_instant.is_some() => {
                    break TerminalKind::TimedOut;
                }

                _ = &mut handshake_sleep, if handshake.is_some() => {
                    break TerminalKind::Failed(format!(
                        "sandbox runner stdin handshake timed out after {} seconds",
                        handshake_timeout.as_secs_f64()
                    ));
                }

                res = async {
                    match &mut handshake {
                        Some(f) => f.as_mut().await,
                        None => std::future::pending::<io::Result<()>>().await,
                    }
                }, if handshake.is_some() => {
                    handshake = None;
                    if let Err(error) = res {
                        break TerminalKind::Failed(format!(
                            "write request to sandbox runner failed: {error}"
                        ));
                    }
                }

                err = err_rx.recv(), if readers_alive => {
                    match err {
                        Some(message) => break TerminalKind::Failed(message),
                        None => readers_alive = false,
                    }
                }
            }
        }
    };

    match outcome {
        TerminalKind::Completed(status) => {
            let all_readers_done = readers.drain_for(limits.post_exit_reader_drain).await;
            if all_readers_done {
                job.group.disarm_clean();
            } else {
                // Readers still waiting on pipe bytes after leader exit prove
                // group members hold open write ends, so group still exists.
                job.group.kill_final();
                readers.abort_all();
                readers.drain_for(Duration::from_millis(200)).await;
            }
            let code = status.code();
            let signal = unix_signal(status);
            let status_kind = if graceful_kill_requested {
                BackgroundTaskStatus::Killed
            } else {
                BackgroundTaskStatus::Exited
            };
            job.record_terminal(status_kind, code, signal, None);
        }
        TerminalKind::Killed => {
            job.group.kill_final();
            if let Err(error) = child.start_kill() {
                tracing::debug!(%error, "background child start_kill failed");
            }
            reap_child_bounded(&mut child, "kill").await;
            readers.abort_all();
            readers.drain_for(Duration::from_millis(500)).await;
            job.record_terminal(BackgroundTaskStatus::Killed, None, None, None);
        }
        TerminalKind::TimedOut => {
            job.group.kill_final();
            if let Err(error) = child.start_kill() {
                tracing::debug!(%error, "background child start_kill failed on timeout");
            }
            let status = reap_child_bounded(&mut child, "timeout").await;
            readers.abort_all();
            readers.drain_for(Duration::from_millis(500)).await;
            let code = status.and_then(|s| s.code());
            let signal = status.and_then(unix_signal);
            job.record_terminal(BackgroundTaskStatus::TimedOut, code, signal, None);
        }
        TerminalKind::Failed(message) => {
            job.group.kill_final();
            if let Err(error) = child.start_kill() {
                tracing::debug!(%error, "background child start_kill failed after error");
            }
            let status = reap_child_bounded(&mut child, "failure").await;
            readers.abort_all();
            readers.drain_for(Duration::from_millis(500)).await;
            let code = status.and_then(|s| s.code());
            let signal = status.and_then(unix_signal);
            job.record_terminal(BackgroundTaskStatus::Failed, code, signal, Some(message));
        }
    }

    {
        if let Some(inner) = weak_inner.upgrade() {
            inner.after_job_terminal(&job);
        }
    }
}

async fn reap_child_bounded(
    child: &mut tokio::process::Child,
    reason: &'static str,
) -> Option<std::process::ExitStatus> {
    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(error)) => {
            tracing::debug!(%error, reason, "failed to reap background child");
            None
        }
        Err(_) => {
            tracing::warn!(reason, "background child did not exit within 5s of SIGKILL");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::bash::{BashTool, prepare_shell_command};
    use crate::tools::{ExecutionPolicy, ExecutionRequirement, HostApprovalReason, SandboxBackend};
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};

    fn policy_with_timeout(timeout: Duration, max_output_bytes: usize) -> ExecutionPolicy {
        ExecutionPolicy::new(timeout, max_output_bytes, Vec::new()).unwrap()
    }

    fn host_ctx(dir: &Path, timeout: Duration, max_output_bytes: usize) -> ExecutionContext {
        ExecutionContext::with_policy(
            dir.to_path_buf(),
            policy_with_timeout(timeout, max_output_bytes),
        )
    }

    fn make_spawn_request(
        ctx: &ExecutionContext,
        command: &str,
        timeout: Option<Duration>,
    ) -> BackgroundSpawnRequest {
        let prepared = prepare_shell_command(
            command,
            crate::tools::bash::BashExecution::Host,
            ctx,
            &ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
        )
        .unwrap();
        BackgroundSpawnRequest {
            command: prepared.command,
            request_payload: prepared.request_payload,
            command_label: command.to_string(),
            handshake_timeout: ctx.policy().command_timeout(),
            timeout,
            owner: ctx.writer_id().clone(),
        }
    }

    async fn run_bash_with_grant(
        ctx: &ExecutionContext,
        args: Value,
        grant: ExecutionGrant,
    ) -> Result<String, ToolError> {
        BashTool
            .execute(&args.to_string(), ctx, grant)
            .await
            .map(|out| out.content)
    }

    async fn start_bg(ctx: &ExecutionContext, command: &str) -> BackgroundTaskId {
        let text = run_bash_with_grant(
            ctx,
            json!({
                "command": command,
                "execution": "host",
                "run_in_background": true,
            }),
            ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
        )
        .await
        .expect("background bash spawn succeeds");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["mode"], "background");
        assert_eq!(value["status"], "running");
        let raw = value["task_id"].as_str().unwrap();
        BackgroundTaskId::try_from(raw).unwrap()
    }

    async fn output_json(ctx: &ExecutionContext, args: Value) -> Result<Value, ToolError> {
        let content = BashOutputTool
            .execute(&args.to_string(), ctx, ExecutionGrant::sandboxed())
            .await?
            .content;
        Ok(serde_json::from_str(&content).unwrap())
    }

    async fn kill_json(ctx: &ExecutionContext, args: Value) -> Result<Value, ToolError> {
        let content = BashKillTool
            .execute(&args.to_string(), ctx, ExecutionGrant::sandboxed())
            .await?
            .content;
        Ok(serde_json::from_str(&content).unwrap())
    }

    fn status_name(status: BackgroundTaskStatus) -> &'static str {
        match status {
            BackgroundTaskStatus::Running => "running",
            BackgroundTaskStatus::Cancelling => "cancelling",
            BackgroundTaskStatus::Exited => "exited",
            BackgroundTaskStatus::Killed => "killed",
            BackgroundTaskStatus::TimedOut => "timed_out",
            BackgroundTaskStatus::Failed => "failed",
        }
    }

    async fn wait_status(
        ctx: &ExecutionContext,
        id: &BackgroundTaskId,
        target: BackgroundTaskStatus,
        within: Duration,
    ) -> Value {
        tokio::time::timeout(within, async {
            loop {
                let value = output_json(ctx, json!({ "task_id": id.as_str() }))
                    .await
                    .unwrap();
                let status = value["status"].as_str().unwrap().to_string();
                if status == status_name(target) {
                    return value;
                }
                let current = ctx.background_commands().get_job(id).unwrap().status();
                assert!(
                    !current.is_terminal(),
                    "job {id} became {current:?} while waiting for {target:?}"
                );
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("job reached expected status before timeout")
    }

    async fn wait_terminal(
        ctx: &ExecutionContext,
        id: &BackgroundTaskId,
        within: Duration,
    ) -> BackgroundTaskStatus {
        tokio::time::timeout(within, async {
            loop {
                let status = ctx.background_commands().get_job(id).unwrap().status();
                if status.is_terminal() {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("job reached a terminal status before timeout")
    }

    async fn wait_file_exists(path: &Path, within: Duration) {
        tokio::time::timeout(within, async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("marker file {} was never created", path.display()));
    }

    #[cfg(unix)]
    fn group_exists(pgid: i32) -> bool {
        // SAFETY: signal 0 only probes whether any process in the group exists.
        unsafe { libc::kill(-pgid, 0) == 0 }
    }

    #[cfg(unix)]
    async fn assert_group_dead(pgid: i32, within: Duration) {
        tokio::time::timeout(within, async {
            while group_exists(pgid) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("process group {pgid} still exists after timeout"));
    }

    fn fast_limits() -> BackgroundLimits {
        BackgroundLimits {
            max_running: 8,
            retained_finished: 32,
            stream_ring_bytes: 64 * 1024,
            kill_grace: Duration::from_millis(150),
            post_exit_reader_drain: Duration::from_millis(150),
            bash_kill_wait_timeout: Duration::from_secs(4),
            max_wait_secs: 60,
            default_output_cap: 32 * 1024,
        }
    }

    #[test]
    fn background_task_id_is_strict_and_roundtrips() {
        let id = BackgroundTaskId::generate().unwrap();
        assert_eq!(
            id.as_str().len(),
            crate::identity::MAX_BACKGROUND_TASK_ID_BYTES
        );
        assert!(id.as_str().starts_with("bg_"));
        let parsed = BackgroundTaskId::try_from(id.as_str()).unwrap();
        assert_eq!(parsed, id);
        let encoded = serde_json::to_string(&id).unwrap();
        let decoded: BackgroundTaskId = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, id);
        for bad in [
            "bg_short".to_string(),
            format!("bg_{}", "A".repeat(32)),
            format!("bg_{}", "g".repeat(32)),
            format!("sa_{}", "a".repeat(32)),
            format!("bg_{}0", "a".repeat(32)),
        ] {
            assert!(
                BackgroundTaskId::try_from(bad.as_str()).is_err(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn byte_ring_is_bounded_and_slices_by_raw_offsets() {
        let mut ring = ByteRing::new(16);
        ring.feed(b"0123456789");
        assert_eq!(ring.start, 0);
        assert_eq!(ring.end(), 10);
        ring.feed(b"abcdefghij");
        assert_eq!(ring.buf.len(), 16);
        assert_eq!(ring.start, 4);
        assert_eq!(ring.end(), 20);
        let (from, bytes) = ring.slice(0, 6);
        assert_eq!(from, 4);
        assert_eq!(bytes, b"456789");
        let (from, bytes) = ring.slice(8, 4);
        assert_eq!(from, 8);
        assert_eq!(bytes, b"89ab");
    }

    #[test]
    fn bash_background_arg_validation_runs_before_approval_and_keeps_grant_key() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(2), 8192);
        for invalid in [
            json!({"command": "sleep 1", "timeout_secs": 5}),
            json!({"command": "sleep 1", "run_in_background": true, "timeout_secs": 0}),
            json!({"command": "sleep 1", "run_in_background": true, "timeout_secs": 3_000_000}),
        ] {
            let err = BashTool
                .execution_requirement(&invalid.to_string(), &ctx)
                .expect_err("invalid background timeout args must be rejected");
            assert!(matches!(err, ToolError::InvalidArguments(_)), "{err:?}");
        }

        let valid = json!({"command": "cargo test", "run_in_background": true}).to_string();
        assert_eq!(
            BashTool.execution_requirement(&valid, &ctx).unwrap(),
            ExecutionRequirement::HostApproval(HostApprovalReason::SandboxUnavailable)
        );
        assert_eq!(
            BashTool.grant_key(&valid),
            BashTool.grant_key(&json!({"command": "cargo test"}).to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_survives_foreground_timeout_and_waits_for_exit() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_millis(100), 8192);
        let start = Instant::now();
        let id = start_bg(&ctx, "sleep 0.4; printf done").await;
        assert!(start.elapsed() < Duration::from_millis(300));

        let start_wait = Instant::now();
        let value = output_json(&ctx, json!({"task_id": id.as_str(), "wait_secs": 3}))
            .await
            .unwrap();
        assert_eq!(value["wait_timed_out"], false);
        assert!(
            value["stdout"].as_str().unwrap().contains("done"),
            "{value}"
        );
        assert!(
            start_wait.elapsed() < Duration::from_secs(2),
            "wait_secs did not wake early on output"
        );
        let exited = wait_status(
            &ctx,
            &id,
            BackgroundTaskStatus::Exited,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(exited["exit_code"], 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_cursor_pages_losslessly_and_reports_ring_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(BackgroundLimits {
                stream_ring_bytes: 4096,
                ..fast_limits()
            });
        // 20,000 bytes of a fixed repeating 10-byte pattern.
        let id = start_bg(
            &ctx,
            "i=0; while [ $i -lt 2000 ]; do printf 'abcdefghij'; i=$((i+1)); done",
        )
        .await;
        let final_snapshot = wait_status(
            &ctx,
            &id,
            BackgroundTaskStatus::Exited,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(final_snapshot["exit_code"], 0);

        let first = output_json(
            &ctx,
            json!({"task_id": id.as_str(), "stdout_offset": 0, "max_bytes": 1024}),
        )
        .await
        .unwrap();
        let oldest = first["stdout_oldest_available_offset"].as_u64().unwrap();
        assert_eq!(oldest, 20_000 - 4096);
        assert_eq!(first["stdout_start_offset"], oldest);
        assert_eq!(first["stdout_dropped_bytes"].as_u64().unwrap(), oldest);
        let mut next = first["next_stdout_offset"].as_u64().unwrap();
        assert_eq!(first["stdout_start_offset"], oldest);
        assert!(next > oldest);

        let mut collected = first["stdout"].as_str().unwrap().as_bytes().to_vec();
        let mut last_has_more = first["stdout_has_more"].as_bool().unwrap();
        let mut guard_iterations = 0;
        while last_has_more {
            guard_iterations += 1;
            assert!(guard_iterations < 20);
            let page = output_json(
                &ctx,
                json!({"task_id": id.as_str(), "stdout_offset": next, "max_bytes": 1024}),
            )
            .await
            .unwrap();
            assert_eq!(page["stdout_start_offset"].as_u64().unwrap(), next);
            assert_eq!(page["stdout_dropped_bytes"].as_u64().unwrap(), 0);
            let text = page["stdout"].as_str().unwrap();
            collected.extend_from_slice(text.as_bytes());
            next = page["next_stdout_offset"].as_u64().unwrap();
            last_has_more = page["stdout_has_more"].as_bool().unwrap();
        }
        assert_eq!(collected.len(), 4096);
        let expected: Vec<u8> = (0..4096)
            .map(|i| b"abcdefghij"[(oldest as usize + i) % 10])
            .collect();
        assert_eq!(collected, expected);
        assert_eq!(next, 20_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn max_bytes_zero_and_argument_errors_are_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        let id = start_bg(&ctx, "printf hello; sleep 2").await;
        wait_status(
            &ctx,
            &id,
            BackgroundTaskStatus::Running,
            Duration::from_secs(2),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while ctx
                .background_commands()
                .get_job(&id)
                .unwrap()
                .lock_state()
                .stdout
                .end()
                < 5
            {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();

        let zero = output_json(&ctx, json!({"task_id": id.as_str(), "max_bytes": 0}))
            .await
            .unwrap();
        assert_eq!(zero["stdout"], "");
        assert_eq!(zero["stderr"], "");
        assert_eq!(
            zero["next_stdout_offset"].as_u64().unwrap(),
            zero["stdout_start_offset"].as_u64().unwrap()
        );

        for bad in [
            json!({"task_id": id.as_str(), "wait_secs": 61}),
            json!({"wait_secs": 1}),
            json!({"stdout_offset": 0}),
        ] {
            let err = output_json(&ctx, bad)
                .await
                .expect_err("invalid args rejected");
            assert!(matches!(err, ToolError::InvalidArguments(_)), "{err:?}");
        }

        // Custom limits with a higher max_wait_secs cannot lift the hard 60s contract ceiling.
        let wide_ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        wide_ctx
            .background_commands()
            .set_limits_for_tests(BackgroundLimits {
                max_wait_secs: 120,
                ..fast_limits()
            });
        // No task_id needed for validation order (wait_secs validated before task_id lookup).
        let err = BashOutputTool
            .execute(
                &json!({"task_id": id.as_str(), "wait_secs": 61}).to_string(),
                &wide_ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .expect_err("61s rejected even when custom limits allow 120s");
        assert!(matches!(err, ToolError::InvalidArguments(_)), "{err:?}");
        assert!(err.to_string().contains("60"), "{err}");

        // Minimal envelope exceeds an absurdly tiny budget -> descriptive error.
        let job = ctx.background_commands().get_job(&id).unwrap();
        let err = {
            let st = job.lock_state();
            build_output_json(
                &job,
                &st,
                &OutputOffsets {
                    stdout: None,
                    stderr: None,
                },
                None,
                32,
                false,
            )
            .expect_err("32-byte budget cannot fit minimal envelope")
        };
        assert!(err.contains("minimal envelope"), "{err}");

        let _ = kill_json(&ctx, json!({"task_id": id.as_str(), "force": true}))
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_output_waits_for_new_output_and_times_out_without_killing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        let id = start_bg(&ctx, "printf first; sleep 0.4; printf second; sleep 3").await;
        // Baseline offset 5 is end of "first". Wait for "second" to arrive.
        let deadline = Instant::now() + Duration::from_secs(2);
        while ctx
            .background_commands()
            .get_job(&id)
            .unwrap()
            .lock_state()
            .stdout
            .end()
            < 5
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let value = output_json(
            &ctx,
            json!({"task_id": id.as_str(), "stdout_offset": 5, "wait_secs": 3}),
        )
        .await
        .unwrap();
        assert!(
            value["stdout"].as_str().unwrap().contains("second"),
            "{value}"
        );
        assert_eq!(value["wait_timed_out"], false);

        let next = value["next_stdout_offset"].as_u64().unwrap();
        let timed = output_json(
            &ctx,
            json!({"task_id": id.as_str(), "stdout_offset": next, "wait_secs": 1}),
        )
        .await
        .unwrap();
        assert_eq!(timed["wait_timed_out"], true);
        assert_eq!(timed["status"], "running");

        let killed = kill_json(&ctx, json!({"task_id": id.as_str(), "force": true}))
            .await
            .unwrap();
        assert_eq!(killed["status"], "killed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aborting_bash_output_wait_leaves_job_running() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(host_ctx(dir.path(), Duration::from_secs(5), 8192));
        let id = start_bg(&ctx, "sleep 20").await;
        let ctx_task = Arc::clone(&ctx);
        let id_str = id.as_str().to_string();
        let handle = tokio::spawn(async move {
            output_json(&ctx_task, json!({"task_id": id_str, "wait_secs": 30})).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.abort();
        let join = handle.await;
        assert!(join.unwrap_err().is_cancelled());
        assert_eq!(job_status(&ctx, &id), BackgroundTaskStatus::Running);
        let killed = kill_json(&ctx, json!({"task_id": id.as_str(), "force": true}))
            .await
            .unwrap();
        assert_eq!(killed["status"], "killed");
    }

    fn job_status(ctx: &ExecutionContext, id: &BackgroundTaskId) -> BackgroundTaskStatus {
        ctx.background_commands().get_job(id).unwrap().status()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn companions_never_require_host_approval_and_kill_is_idempotent() {
        assert_eq!(
            BashOutputTool
                .execution_requirement(
                    r#"{"task_id":"bg_00000000000000000000000000000000"}"#,
                    &ExecutionContext::with_test_policy(PathBuf::from("."))
                )
                .unwrap(),
            crate::tools::ExecutionRequirement::Sandboxed
        );
        assert_eq!(
            BashKillTool
                .execution_requirement(
                    r#"{"task_id":"bg_00000000000000000000000000000000"}"#,
                    &ExecutionContext::with_test_policy(PathBuf::from("."))
                )
                .unwrap(),
            crate::tools::ExecutionRequirement::Sandboxed
        );

        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(fast_limits());
        let marker = dir.path().join("ready-ignore-term");
        let id = start_bg(
            &ctx,
            &format!(
                "trap '' TERM; touch '{}'; while true; do sleep 1; done",
                marker.display()
            ),
        )
        .await;
        wait_file_exists(&marker, Duration::from_secs(5)).await;
        let pgid = ctx.background_commands().get_job(&id).unwrap().group.pgid;

        let first = kill_json(&ctx, json!({"task_id": id.as_str()}))
            .await
            .unwrap();
        assert_eq!(first["status"], "killed", "{first}");
        assert_eq!(first["already_terminal"], false);
        assert_group_dead(pgid, Duration::from_secs(3)).await;

        let second = kill_json(&ctx, json!({"task_id": id.as_str()}))
            .await
            .unwrap();
        assert_eq!(second["status"], "killed");
        assert_eq!(second["already_terminal"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_kill_of_normal_process_reports_killed_status() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(fast_limits());
        let marker = dir.path().join("ready-normal-term");
        let id = start_bg(
            &ctx,
            &format!("touch '{}'; exec sleep 30", marker.display()),
        )
        .await;
        wait_file_exists(&marker, Duration::from_secs(5)).await;
        let pgid = ctx.background_commands().get_job(&id).unwrap().group.pgid;

        let killed = kill_json(&ctx, json!({"task_id": id.as_str()}))
            .await
            .unwrap();
        assert_eq!(killed["status"], "killed", "{killed}");
        assert_eq!(killed["already_terminal"], false);
        assert_group_dead(pgid, Duration::from_secs(3)).await;

        let read = output_json(&ctx, json!({"task_id": id.as_str()}))
            .await
            .unwrap();
        assert_eq!(read["status"], "killed");
        assert!(
            !ctx.background_commands()
                .get_job(&id)
                .unwrap()
                .notice_pending
                .load(Ordering::Acquire),
            "terminal bash_kill and bash_output must consume pending notice"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aborting_bash_kill_caller_still_escalates_in_worker() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(host_ctx(dir.path(), Duration::from_secs(5), 8192));
        ctx.background_commands()
            .set_limits_for_tests(BackgroundLimits {
                kill_grace: Duration::from_millis(300),
                ..fast_limits()
            });
        let marker = dir.path().join("ready-abort-killer");
        let id = start_bg(
            &ctx,
            &format!(
                "trap '' TERM; touch '{}'; while true; do sleep 1; done",
                marker.display()
            ),
        )
        .await;
        wait_file_exists(&marker, Duration::from_secs(5)).await;
        let pgid = ctx.background_commands().get_job(&id).unwrap().group.pgid;

        let ctx_task = Arc::clone(&ctx);
        let id_str = id.as_str().to_string();
        let handle =
            tokio::spawn(async move { kill_json(&ctx_task, json!({"task_id": id_str})).await });
        tokio::time::sleep(Duration::from_millis(60)).await;
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());

        assert_eq!(
            wait_terminal(&ctx, &id, Duration::from_secs(4)).await,
            BackgroundTaskStatus::Killed
        );
        assert_group_dead(pgid, Duration::from_secs(3)).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn abort_before_first_poll_frees_capacity_and_sets_pending_notice() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(BackgroundLimits {
                max_running: 1,
                ..fast_limits()
            });

        // Synchronous spawn then synchronous abort with no yield point on a
        // current-thread runtime guarantees the worker future is unpolled.
        let req = make_spawn_request(&ctx, "sleep 30", None);
        let id = ctx.background_commands().spawn(req).unwrap();
        ctx.background_commands().abort_job_for_tests(&id);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if ctx
                    .background_commands()
                    .get_job(&id)
                    .unwrap()
                    .status()
                    .is_terminal()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("aborted unpolled worker still finalized via pre-built guard");
        assert_eq!(job_status(&ctx, &id), BackgroundTaskStatus::Failed);
        assert_eq!(ctx.background_commands().active_count_for_tests(), 0);

        let notices = ctx.background_commands().prepare_notice_batch(4);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, id);
        assert_eq!(notices[0].2.role, Role::System);
        assert!(notices[0].2.content.contains(id.as_str()));
        assert!(!notices[0].2.content.contains("sleep 30"));
        ctx.background_commands()
            .complete_notice_batch(&[(id.clone(), notices[0].1)], true);

        // Capacity was freed: another job can start under max_running = 1.
        let second = start_bg(&ctx, "printf ok").await;
        wait_status(
            &ctx,
            &second,
            BackgroundTaskStatus::Exited,
            Duration::from_secs(2),
        )
        .await;
        ctx.background_commands()
            .drain_within(Duration::from_secs(2))
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn max_running_cap_rejects_extra_jobs_without_evicting_running() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(BackgroundLimits {
                max_running: 2,
                ..fast_limits()
            });
        let a = start_bg(&ctx, "sleep 20").await;
        let b = start_bg(&ctx, "sleep 20").await;
        let err = BashTool
            .execute(
                &json!({"command": "sleep 20", "execution": "host", "run_in_background": true})
                    .to_string(),
                &ctx,
                ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
            )
            .await
            .expect_err("third job over cap is rejected");
        assert!(err.to_string().contains("2/2"), "{err}");
        assert_eq!(job_status(&ctx, &a), BackgroundTaskStatus::Running);
        assert_eq!(job_status(&ctx, &b), BackgroundTaskStatus::Running);

        ctx.background_commands()
            .drain_within(Duration::from_secs(3))
            .await;
        assert_eq!(ctx.background_commands().active_count_for_tests(), 0);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pending_notice_backlog_cap_blocks_spawn_until_drained() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(host_ctx(dir.path(), Duration::from_secs(10), 8192));
        let mut ids = Vec::new();
        for _round in 0..8 {
            let mut batch = Vec::new();
            for _ in 0..8 {
                let ctx_c = Arc::clone(&ctx);
                batch.push(tokio::spawn(async move {
                    let text = BashTool
                        .execute(
                            &json!({"command": "printf x", "execution": "host", "run_in_background": true}).to_string(),
                            &ctx_c,
                            ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
                        )
                        .await
                        .unwrap()
                        .content;
                    BackgroundTaskId::try_from(
                        serde_json::from_str::<Value>(&text).unwrap()["task_id"].as_str().unwrap(),
                    ).unwrap()
                }));
            }
            for h in batch {
                ids.push(h.await.unwrap());
            }
            for id in ids.iter().skip(ids.len() - 8) {
                assert_eq!(
                    wait_terminal(&ctx, id, Duration::from_secs(5)).await,
                    BackgroundTaskStatus::Exited
                );
            }
        }
        assert_eq!(ids.len(), 64);
        let err = ctx
            .background_commands()
            .spawn(make_spawn_request(&ctx, "printf extra", None))
            .expect_err("65th undelivered pending job must be refused");
        assert!(
            matches!(err, BackgroundCommandError::PendingNoticeBacklog { .. }),
            "{err}"
        );

        // Reading one via single-task bash_output clears its pending notice and frees budget.
        output_json(&ctx, json!({"task_id": ids[0].as_str()}))
            .await
            .unwrap();
        let extra_id = start_bg(&ctx, "printf extra").await;
        wait_terminal(&ctx, &extra_id, Duration::from_secs(3)).await;
        ctx.background_commands()
            .drain_within(Duration::from_secs(2))
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_job_survives_eviction_even_after_output_read_clears_pending() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(BackgroundLimits {
                retained_finished: 2,
                stream_ring_bytes: 1024,
                ..fast_limits()
            });
        let first = start_bg(&ctx, "printf one").await;
        wait_terminal(&ctx, &first, Duration::from_secs(2)).await;
        let batch = ctx.background_commands().prepare_notice_batch(1);
        assert_eq!(batch.len(), 1);
        let first_key = (batch[0].0.clone(), batch[0].1);

        // A concurrent single-task bash_output read consumes notice_pending while
        // the batch's notice_pinned is still held until persistence ack.
        let read = output_json(&ctx, json!({"task_id": first.as_str()}))
            .await
            .unwrap();
        assert_eq!(read["status"], "exited");
        {
            let job = ctx.background_commands().get_job(&first).unwrap();
            assert!(job.notice_pinned.load(Ordering::Acquire));
            assert!(!job.notice_pending.load(Ordering::Acquire));
        }

        for i in 0..8 {
            let id = start_bg(&ctx, &format!("printf v{i}")).await;
            assert_eq!(
                wait_terminal(&ctx, &id, Duration::from_secs(2)).await,
                BackgroundTaskStatus::Exited
            );
            // Read each new job's terminal result so it is non-pending too.
            output_json(&ctx, json!({"task_id": id.as_str()}))
                .await
                .unwrap();
            assert!(
                ctx.background_commands().get_job(&first).is_some(),
                "pinned job was evicted while notice persistence was in flight"
            );
        }
        ctx.background_commands()
            .complete_notice_batch(std::slice::from_ref(&first_key), true);
        if let Some(job) = ctx.background_commands().get_job(&first) {
            assert!(
                !job.notice_pinned.load(Ordering::Acquire),
                "complete_notice_batch must unpin job"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_notice_persist_keeps_pending_and_retry_redelivers() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(BackgroundLimits {
                retained_finished: 1,
                ..fast_limits()
            });
        let first = start_bg(&ctx, "printf one").await;
        wait_terminal(&ctx, &first, Duration::from_secs(2)).await;
        let batch = ctx.background_commands().prepare_notice_batch(4);
        assert_eq!(batch.len(), 1);
        assert!(
            !batch[0].2.content.contains("printf one"),
            "notice omits raw command"
        );
        assert!(batch[0].2.content.contains(first.as_str()));
        let keys: Vec<_> = batch
            .iter()
            .map(|(id, seq, _)| (id.clone(), *seq))
            .collect();

        // Simulate persistence failure: unpin but keep notice_pending for retry.
        ctx.background_commands()
            .complete_notice_batch(&keys, false);
        let retry = ctx.background_commands().prepare_notice_batch(32);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].0, first);

        let keys2: Vec<_> = retry
            .iter()
            .map(|(id, seq, _)| (id.clone(), *seq))
            .collect();
        ctx.background_commands()
            .complete_notice_batch(&keys2, true);
        assert!(
            !ctx.background_commands()
                .prepare_notice_batch(32)
                .iter()
                .any(|(id, _, _)| *id == first),
            "delivered notice must not be delivered again"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_admission_kills_running_jobs_and_rejects_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        let a = start_bg(&ctx, "sleep 30").await;
        let b = start_bg(&ctx, "sleep 30").await;
        let pgid_a = ctx.background_commands().get_job(&a).unwrap().group.pgid;
        let pgid_b = ctx.background_commands().get_job(&b).unwrap().group.pgid;

        ctx.background_commands().close_admission();
        ctx.background_commands().close_admission();
        let err = ctx
            .background_commands()
            .spawn(make_spawn_request(&ctx, "sleep 30", None))
            .expect_err("spawn after close_admission rejected");
        assert!(matches!(err, BackgroundCommandError::AdmissionClosed));
        assert_eq!(
            ctx.background_commands()
                .drain_within(Duration::from_secs(4))
                .await,
            BackgroundDrain::Settled
        );
        assert_group_dead(pgid_a, Duration::from_secs(3)).await;
        assert_group_dead(pgid_b, Duration::from_secs(3)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_manager_kills_groups_without_async_drain() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = BackgroundCommandManager::with_limits(fast_limits());
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        let req = BackgroundSpawnRequest {
            command: {
                let prepared = prepare_shell_command(
                    "sleep 30",
                    crate::tools::bash::BashExecution::Host,
                    &ctx,
                    &ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
                )
                .unwrap();
                prepared.command
            },
            request_payload: None,
            command_label: "sleep 30".to_string(),
            handshake_timeout: Duration::from_secs(5),
            timeout: None,
            owner: WriterId::Root,
        };
        let id = mgr.spawn(req).unwrap();
        let pgid = mgr.get_job(&id).unwrap().group.pgid;
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(mgr);
        assert_group_dead(pgid, Duration::from_secs(4)).await;
        drop(ctx);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_context_shares_supervisor_and_preserves_owner() {
        let dir = tempfile::tempdir().unwrap();
        let root = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        let sub_id = crate::identity::SubagentId::generate().unwrap();
        let child = root.child(sub_id.clone());
        let text = run_bash_with_grant(
            &child,
            json!({"command": "sleep 20", "execution": "host", "run_in_background": true}),
            ExecutionGrant::host_approved(HostApprovalReason::ExplicitHostRequest),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let id = BackgroundTaskId::try_from(value["task_id"].as_str().unwrap()).unwrap();
        drop(child);
        assert_eq!(job_status(&root, &id), BackgroundTaskStatus::Running);

        let list = output_json(&root, json!({})).await.unwrap();
        let tasks = list["tasks"].as_array().unwrap();
        let entry = tasks
            .iter()
            .find(|t| t["task_id"] == id.as_str())
            .expect("job listed from root");
        assert_eq!(entry["owner"], sub_id.as_str());

        kill_json(&root, json!({"task_id": id.as_str(), "force": true}))
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_runner_background_receives_protocol_request() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_timeout(Duration::from_secs(5), 8192).with_external_runner(
            crate::tools::ExternalRunnerConfig::new(
                "sh",
                vec![
                    "-c".to_string(),
                    "IFS= read -r line; printf '%s' \"$line\" > runner_req.json; printf 'runner-out'".to_string(),
                ],
            )
            .unwrap(),
        );
        assert!(matches!(policy.sandbox(), SandboxBackend::External(_)));
        let ctx = ExecutionContext::with_policy(dir.path().to_path_buf(), policy);
        let command = "ignored inner command";
        let text = run_bash_with_grant(
            &ctx,
            json!({"command": command, "execution": "sandboxed", "run_in_background": true}),
            ExecutionGrant::sandboxed(),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let id = BackgroundTaskId::try_from(value["task_id"].as_str().unwrap()).unwrap();
        let done = wait_status(
            &ctx,
            &id,
            BackgroundTaskStatus::Exited,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(done["exit_code"], 0, "{done}");
        assert!(done["stdout"].as_str().unwrap().contains("runner-out"));
        let req_text = std::fs::read_to_string(dir.path().join("runner_req.json")).unwrap();
        let req: Value = serde_json::from_str(&req_text).unwrap();
        assert_eq!(req["protocol"], "pluto.external-runner/v1");
        assert_eq!(req["command"], command);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocked_runner_stdin_times_out_via_handshake_budget_and_is_killable() {
        let dir = tempfile::tempdir().unwrap();
        // 1) Handshake budget expiry fails a runner that never reads stdin.
        let short = ExecutionContext::with_policy(
            dir.path().to_path_buf(),
            policy_with_timeout(Duration::from_millis(250), 8192).with_external_runner(
                crate::tools::ExternalRunnerConfig::new(
                    "sh",
                    vec!["-c".to_string(), "sleep 30".to_string()],
                )
                .unwrap(),
            ),
        );
        let big_cmd = "x".repeat(1024 * 1024);
        let text = run_bash_with_grant(
            &short,
            json!({"command": big_cmd, "execution": "sandboxed", "run_in_background": true}),
            ExecutionGrant::sandboxed(),
        )
        .await
        .unwrap();
        let id: BackgroundTaskId = BackgroundTaskId::try_from(
            serde_json::from_str::<Value>(&text).unwrap()["task_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let failed = wait_status(
            &short,
            &id,
            BackgroundTaskStatus::Failed,
            Duration::from_secs(3),
        )
        .await;
        assert!(
            failed["detail"]
                .as_str()
                .unwrap()
                .contains("handshake timed out"),
            "{failed}"
        );

        // 2) Long handshake budget does not stop bash_kill from killing promptly.
        let long = ExecutionContext::with_policy(
            dir.path().to_path_buf(),
            policy_with_timeout(Duration::from_secs(30), 8192).with_external_runner(
                crate::tools::ExternalRunnerConfig::new(
                    "sh",
                    vec!["-c".to_string(), "sleep 30".to_string()],
                )
                .unwrap(),
            ),
        );
        let text = run_bash_with_grant(
            &long,
            json!({"command": big_cmd, "execution": "sandboxed", "run_in_background": true}),
            ExecutionGrant::sandboxed(),
        )
        .await
        .unwrap();
        let id2 = BackgroundTaskId::try_from(
            serde_json::from_str::<Value>(&text).unwrap()["task_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let killed = tokio::time::timeout(
            Duration::from_secs(4),
            kill_json(&long, json!({"task_id": id2.as_str(), "force": true})),
        )
        .await
        .expect("kill completes promptly despite 30s handshake budget")
        .unwrap();
        assert_eq!(killed["status"], "killed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_spawn_racing_close_admission_leaves_no_survivors() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(host_ctx(dir.path(), Duration::from_secs(5), 8192));
        let ok_count = Arc::new(AtomicUsize::new(0));
        let closed_count = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(9));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let ctx_c = Arc::clone(&ctx);
            let ok_c = Arc::clone(&ok_count);
            let closed_c = Arc::clone(&closed_count);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                b.wait().await;
                match ctx_c
                    .background_commands()
                    .spawn(make_spawn_request(&ctx_c, "sleep 30", None))
                {
                    Ok(_) => {
                        ok_c.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                    Err(BackgroundCommandError::AdmissionClosed) => {
                        closed_c.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                    Err(other) => panic!("unexpected spawn error: {other}"),
                }
            }));
        }
        let ctx_c = Arc::clone(&ctx);
        let closer = tokio::spawn(async move {
            barrier.wait().await;
            ctx_c.background_commands().close_admission();
        });
        for h in handles {
            h.await.unwrap();
        }
        closer.await.unwrap();
        assert_eq!(
            ok_count.load(AtomicOrdering::SeqCst) + closed_count.load(AtomicOrdering::SeqCst),
            8
        );
        assert_eq!(
            ctx.background_commands()
                .drain_within(Duration::from_secs(5))
                .await,
            BackgroundDrain::Settled
        );
        assert_eq!(ctx.background_commands().active_count_for_tests(), 0);
        for job in ctx.background_commands().inner.lock_map().jobs.values() {
            assert!(
                job.status().is_terminal(),
                "nonterminal job survived close+drain"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn full_command_stored_beyond_preview_cap_and_sanitized() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        let mgr = ctx.background_commands();

        let (cleaned, truncated) = clean_command_text("a\tb\rc\nd\x7f\x1b[2J", 100);
        assert_eq!(cleaned, "a b c\nd[2J");
        assert!(!truncated);
        let (cap_text, cap_flag) = clean_command_text("abécd", 3);
        assert_eq!(cap_text, "ab");
        assert!(cap_flag);

        let tail_pad = "z".repeat(480);
        let cmd = format!("printf ok\t# \x1b[31m\x07{tail_pad}_END");
        assert!(cmd.len() > 500);
        let id = start_bg(&ctx, &cmd).await;
        wait_status(
            &ctx,
            &id,
            BackgroundTaskStatus::Exited,
            Duration::from_secs(3),
        )
        .await;
        let detail = mgr
            .ui_snapshot(Some(&id), BACKGROUND_DETAIL_OUTPUT_LINES)
            .detail
            .expect("detail for known id");
        assert_eq!(detail.summary.task_id, id.as_str());
        assert!(detail.command.len() > 120, "{}", detail.command.len());
        assert!(detail.command.ends_with(&format!("{tail_pad}_END")));
        assert!(!detail.command.chars().any(char::is_control));
        assert!(!detail.command_truncated);
        assert!(detail.summary.command_preview.len() <= MAX_PREVIEW_BYTES);

        let huge_cmd = format!("printf huge # {}", "q".repeat(9_000));
        let id2 = start_bg(&ctx, &huge_cmd).await;
        wait_status(
            &ctx,
            &id2,
            BackgroundTaskStatus::Exited,
            Duration::from_secs(3),
        )
        .await;
        let detail2 = mgr
            .ui_snapshot(Some(&id2), BACKGROUND_DETAIL_OUTPUT_LINES)
            .detail
            .expect("detail for second id");
        assert!(detail2.command_truncated);
        assert!(detail2.command.len() <= MAX_COMMAND_STORE_BYTES);
        assert!(detail2.command.len() > MAX_PREVIEW_BYTES);
    }

    #[test]
    fn line_tail_utf8_cr_and_ansi_cleaning() {
        let mut tail = LineTail::new();
        let e_acute = "é".as_bytes();
        tail.push_bytes(&e_acute[..1], false, 3);
        assert_eq!(tail.partial_stdout.len(), 1);
        assert_eq!(tail.partial_stdout_elapsed_secs, 3);
        tail.push_bytes(&[e_acute[1], b'\n'], false, 9);
        assert_eq!(tail.completed.len(), 1);
        assert_eq!(tail.completed[0].text, "é");
        assert_eq!(tail.completed[0].elapsed_secs, 3);
        assert!(tail.partial_stdout.is_empty());

        tail.push_bytes(b"progress 10%\rprogress 99%\n", false, 10);
        assert_eq!(tail.completed[1].text, "progress 99%");

        tail.push_bytes(b"\x1b[2Jclear\t\x7f\x07done\n", false, 11);
        assert_eq!(tail.completed[2].text, "[2Jclear done");
        assert!(!tail.completed[2].text.chars().any(char::is_control));

        let mut stderr_tail = LineTail::new();
        let long_multibyte = "é".repeat(300);
        stderr_tail.push_bytes(long_multibyte.as_bytes(), true, 5);
        assert_eq!(stderr_tail.partial_stderr.len(), 600);
        stderr_tail.push_bytes(b"\n", true, 6);
        assert_eq!(stderr_tail.completed[0].text.chars().count(), 256);
        assert_eq!(stderr_tail.completed[0].text.len(), MAX_LINE_TEXT_BYTES);
        assert!(stderr_tail.partial_stderr.is_empty());

        let mut many_lines = Vec::new();
        for i in 0..40 {
            many_lines.extend_from_slice(format!("row-{i:02}-{:0>60}\n", i).as_bytes());
        }
        assert!(many_lines.len() > MAX_PARTIAL_LINE_BYTES);
        let mut big_tail = LineTail::new();
        big_tail.push_bytes(&many_lines, false, 12);
        assert_eq!(big_tail.completed.len(), 40);
        assert_eq!(big_tail.dropped_completed, 0);
        assert!(big_tail.partial_stdout.is_empty());
        assert!(big_tail.completed[39].text.starts_with("row-39-"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn line_tail_caps_partials_and_snapshot_equality() {
        let mut tail = LineTail::new();
        tail.push_bytes(&vec![b'x'; 10_000], false, 7);
        assert_eq!(tail.partial_stdout.len(), MAX_PARTIAL_LINE_BYTES);
        assert_eq!(tail.partial_stdout_elapsed_secs, 7);
        assert!(tail.completed.is_empty());
        let partial_line =
            partial_output_line(&tail.partial_stdout, tail.partial_stdout_elapsed_secs);
        assert_eq!(partial_line.text.len(), MAX_LINE_TEXT_BYTES);
        tail.push_bytes(b"\nabc", false, 42);
        assert_eq!(tail.partial_stdout, b"abc");
        assert_eq!(tail.partial_stdout_elapsed_secs, 42);

        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(fast_limits());
        let mgr = ctx.background_commands();
        let stage1 = dir.path().join("stage1");
        let trig2 = dir.path().join("trig2");
        let stage2 = dir.path().join("stage2");
        let trig3 = dir.path().join("trig3");
        let stage3 = dir.path().join("stage3");
        let cmd = format!(
            "i=0; while [ $i -lt 205 ]; do printf 'line%03d\\n' \"$i\"; i=$((i+1)); done; \
             touch '{}'; \
             while [ ! -f '{}' ]; do sleep 0.05; done; \
             printf 'unfinished'; touch '{}'; \
             while [ ! -f '{}' ]; do sleep 0.05; done; \
             printf 'ed\\n'; touch '{}'; sleep 30",
            stage1.display(),
            trig2.display(),
            stage2.display(),
            trig3.display(),
            stage3.display(),
        );
        let id = start_bg(&ctx, &cmd).await;

        wait_file_exists(&stage1, Duration::from_secs(5)).await;
        let ten = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = mgr.ui_snapshot(Some(&id), BACKGROUND_DETAIL_OUTPUT_LINES);
                if let Some(d) = &snap.detail
                    && d.lines.len() == BACKGROUND_DETAIL_OUTPUT_LINES
                    && d.lines.last().is_some_and(|l| l.text == "line204")
                {
                    break snap;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("205 lines observed in tail");
        let ten_detail = ten.detail.unwrap();
        let expected_last_ten: Vec<String> = (195..=204).map(|i| format!("line{i:03}")).collect();
        let got_texts: Vec<&str> = ten_detail.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(got_texts, expected_last_ten);
        assert!(ten_detail.has_more_lines);

        let all_retained = mgr.ui_snapshot(Some(&id), 250).detail.unwrap();
        assert_eq!(all_retained.lines.len(), MAX_LINE_BUFFER_LINES);
        assert!(
            all_retained.has_more_lines,
            "dropped_completed must set has_more_lines even when max_lines exceeds retained candidates"
        );

        std::fs::write(&trig2, b"1").unwrap();
        wait_file_exists(&stage2, Duration::from_secs(5)).await;
        let partial_snap = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = mgr.ui_snapshot(Some(&id), BACKGROUND_DETAIL_OUTPUT_LINES);
                if snap
                    .detail
                    .as_ref()
                    .and_then(|d| d.lines.last())
                    .is_some_and(|l| l.text == "unfinished")
                {
                    break snap;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("unfinished partial observed");
        let partial_detail = partial_snap.detail.as_ref().unwrap();
        assert_eq!(
            partial_detail
                .lines
                .iter()
                .filter(|l| l.text == "unfinished")
                .count(),
            1
        );

        let snap_a = mgr.ui_snapshot(Some(&id), BACKGROUND_DETAIL_OUTPUT_LINES);
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let snap_b = mgr.ui_snapshot(Some(&id), BACKGROUND_DETAIL_OUTPUT_LINES);
        assert_eq!(snap_a, snap_b, "snapshot must not depend on wall time");

        std::fs::write(&trig3, b"1").unwrap();
        wait_file_exists(&stage3, Duration::from_secs(5)).await;
        let finished_line = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = mgr.ui_snapshot(Some(&id), BACKGROUND_DETAIL_OUTPUT_LINES);
                if let Some(d) = &snap.detail
                    && d.lines.last().is_some_and(|l| l.text == "unfinisheded")
                {
                    break d.clone();
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("flushed partial observed");
        assert_eq!(
            finished_line
                .lines
                .iter()
                .filter(|l| l.text == "unfinisheded")
                .count(),
            1
        );
        assert!(!finished_line.lines.iter().any(|l| l.text == "unfinished"));

        let zero = mgr.ui_snapshot(Some(&id), 0).detail.unwrap();
        assert!(zero.lines.is_empty());
        assert!(zero.has_more_lines);

        let wire = output_json(&ctx, json!({"task_id": id.as_str()}))
            .await
            .unwrap();
        assert!(wire.get("lines").is_none());
        assert!(wire.get("full_command").is_none());
        assert!(wire.get("command").is_none());

        assert!(mgr.request_kill_for_ui(id.as_str(), true));
        assert_eq!(
            wait_terminal(&ctx, &id, Duration::from_secs(4)).await,
            BackgroundTaskStatus::Killed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ui_snapshot_ordering_readonly_notices_and_detail_filter() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(fast_limits());
        let mgr = ctx.background_commands();

        let m_a = dir.path().join("ready_a");
        let m_b = dir.path().join("ready_b");
        let long_a = start_bg(&ctx, &format!("touch '{}'; exec sleep 30", m_a.display())).await;
        let long_b = start_bg(&ctx, &format!("touch '{}'; exec sleep 30", m_b.display())).await;
        wait_file_exists(&m_a, Duration::from_secs(5)).await;
        wait_file_exists(&m_b, Duration::from_secs(5)).await;
        let quick = start_bg(&ctx, "printf quick-done").await;
        // Poll status directly rather than bash_output, which consumes notices.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !job_status(&ctx, &quick).is_terminal() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("quick job exited");
        assert_eq!(job_status(&ctx, &quick), BackgroundTaskStatus::Exited);

        let tracked = [&long_a, &long_b, &quick];
        let before: Vec<(bool, bool)> = tracked
            .iter()
            .map(|id| {
                let job = mgr.get_job(id).unwrap();
                (
                    job.notice_pending.load(Ordering::Acquire),
                    job.notice_pinned.load(Ordering::Acquire),
                )
            })
            .collect();
        assert!(before[2].0, "terminal quick job must have pending notice");

        let snap = mgr.ui_snapshot(None, BACKGROUND_DETAIL_OUTPUT_LINES);
        assert_eq!(snap.jobs.len(), 3);
        assert_eq!(snap.jobs[0].task_id, long_b.as_str());
        assert_eq!(snap.jobs[1].task_id, long_a.as_str());
        assert_eq!(snap.jobs[2].task_id, quick.as_str());
        assert!(snap.jobs[0].is_active && snap.jobs[1].is_active);
        assert!(!snap.jobs[2].is_active);
        assert!(snap.detail.is_none());

        assert_eq!(
            mgr.ui_snapshot(Some(&quick), 5)
                .detail
                .unwrap()
                .summary
                .task_id,
            quick.as_str()
        );
        assert_eq!(
            mgr.ui_snapshot(Some(&long_a), 5)
                .detail
                .unwrap()
                .summary
                .task_id,
            long_a.as_str()
        );
        let unknown = BackgroundTaskId::generate().unwrap();
        assert!(mgr.ui_snapshot(Some(&unknown), 5).detail.is_none());

        let after: Vec<(bool, bool)> = tracked
            .iter()
            .map(|id| {
                let job = mgr.get_job(id).unwrap();
                (
                    job.notice_pending.load(Ordering::Acquire),
                    job.notice_pinned.load(Ordering::Acquire),
                )
            })
            .collect();
        assert_eq!(before, after, "ui_snapshot mutated notice flags");

        let batch = mgr.prepare_notice_batch(8);
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].0, quick,
            "pending notice still deliverable after UI views"
        );
        mgr.complete_notice_batch(&[(batch[0].0.clone(), batch[0].1)], true);

        assert!(mgr.request_kill_for_ui(long_a.as_str(), true));
        assert!(mgr.request_kill_for_ui(long_b.as_str(), true));
        assert_eq!(
            mgr.drain_within(Duration::from_secs(4)).await,
            BackgroundDrain::Settled
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn request_kill_for_ui_validates_and_terminates_via_worker() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = host_ctx(dir.path(), Duration::from_secs(5), 8192);
        ctx.background_commands()
            .set_limits_for_tests(fast_limits());
        let mgr = ctx.background_commands();

        assert!(!mgr.request_kill_for_ui("bg_bad", false));
        let unknown = BackgroundTaskId::generate().unwrap();
        assert!(!mgr.request_kill_for_ui(unknown.as_str(), false));

        let m_a = dir.path().join("ready_kill_a");
        let a = start_bg(&ctx, &format!("touch '{}'; exec sleep 30", m_a.display())).await;
        wait_file_exists(&m_a, Duration::from_secs(5)).await;
        let pgid_a = mgr.test_group_pgid(&a).unwrap();
        assert!(mgr.request_kill_for_ui(a.as_str(), false));
        assert_eq!(
            wait_terminal(&ctx, &a, Duration::from_secs(4)).await,
            BackgroundTaskStatus::Killed
        );
        assert_group_dead(pgid_a, Duration::from_secs(3)).await;
        assert!(mgr.request_kill_for_ui(a.as_str(), false));
        assert_eq!(job_status(&ctx, &a), BackgroundTaskStatus::Killed);
        let job_a = mgr.get_job(&a).unwrap();
        assert!(job_a.notice_pending.load(Ordering::Acquire));
        let _ = mgr.ui_snapshot(Some(&a), 5);
        assert!(
            job_a.notice_pending.load(Ordering::Acquire),
            "UI kill and view must leave model notice pending"
        );

        let m_b = dir.path().join("ready_ignore_b");
        let b = start_bg(
            &ctx,
            &format!(
                "trap '' TERM; touch '{}'; while true; do sleep 1; done",
                m_b.display()
            ),
        )
        .await;
        wait_file_exists(&m_b, Duration::from_secs(5)).await;
        let pgid_b = mgr.test_group_pgid(&b).unwrap();
        assert!(mgr.request_kill_for_ui(b.as_str(), false));
        assert_eq!(
            wait_terminal(&ctx, &b, Duration::from_secs(4)).await,
            BackgroundTaskStatus::Killed
        );
        assert_group_dead(pgid_b, Duration::from_secs(3)).await;

        let m_c = dir.path().join("ready_force_c");
        let c = start_bg(&ctx, &format!("touch '{}'; exec sleep 30", m_c.display())).await;
        wait_file_exists(&m_c, Duration::from_secs(5)).await;
        let pgid_c = mgr.test_group_pgid(&c).unwrap();
        let start = Instant::now();
        assert!(mgr.request_kill_for_ui(c.as_str(), true));
        assert_eq!(
            wait_terminal(&ctx, &c, Duration::from_secs(3)).await,
            BackgroundTaskStatus::Killed
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_group_dead(pgid_c, Duration::from_secs(3)).await;

        let batch = mgr.prepare_notice_batch(8);
        let keys: Vec<_> = batch
            .iter()
            .map(|(id, seq, _)| (id.clone(), *seq))
            .collect();
        mgr.complete_notice_batch(&keys, true);
    }
}
