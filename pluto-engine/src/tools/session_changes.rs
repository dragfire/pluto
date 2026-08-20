//! Cumulative workspace changes for the current session — the `/diff` engine.
//!
//! The engine owns capture and composition; the CLI owns presentation. A
//! session tool (`write_file`/`edit_file`) records each path it touched into a
//! shared [`ChangeLedgerHandle`] held by the [`ExecutionContext`]. `/diff`
//! then renders, per tracked path, the unified diff of the workspace's current
//! bytes against that path's *session floor* — the content that stood before
//! the session's first mutation, stored in memory and never on disk. Later
//! mutations of the same path keep the floor, so `/diff` reports the
//! cumulative change, not just the last mutation's delta.
//!
//! The baseline is bounded per path at the same cap the diff tool applies
//! ([`MAX_DIFF_INPUT_BYTES`]); a pre-session file larger than that is tracked
//! as [`Baseline::TooLarge`] (path + last digest only), so `/diff` still names
//! it and reports the over-cap condition instead of growing unboundedly.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use sha2::{Digest, Sha256};
use thiserror::Error;

use super::diff::{FileDiff, MAX_DIFF_INPUT_BYTES, unified_diff};

/// Guard against unbounded ledger growth in a very long session.
const MAX_TRACKED_PATHS: usize = 1024;

/// What a session tool did to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// The tracked tool brought the file into existence this session.
    Created,
    /// The tracked tool modified a file that already existed.
    Modified,
}

impl ChangeKind {
    /// The `operation` value a rendered `/diff` report carries. Only `create`
    /// is special at render time (its diff has no hunk headers), so the two
    /// serialize as the mutation-report vocabulary the CLI already speaks.
    pub fn report_operation(&self) -> &'static str {
        match self {
            Self::Created => "create",
            Self::Modified => "modify",
        }
    }
}

/// The session floor a path is diffed against.
#[derive(Debug, Clone)]
pub enum Baseline {
    /// The file did not exist before the session, so the floor is empty: the
    /// whole file is an insertion.
    Created,
    /// The pre-session content, bounded within [`MAX_DIFF_INPUT_BYTES`].
    String(String),
    /// The pre-session content exceeded the capture cap. Only the digest is
    /// retained — enough for [`DiffError::ChangedOutside`] to detect an
    /// out-of-band change — while the over-cap content is never held in memory.
    TooLarge { digest: String },
}

/// One tracked path's session: how the session changed it, and the digest the
/// session's last mutation left behind.
/// One tracked path's session. Fields stay private; only the type name is
/// reachable within `crate::tools` so `ExecutionContext` can hold the ledger
/// it sits in without exposing any of a path's tracking state.
#[derive(Debug, Clone)]
pub(in crate::tools) struct TrackedFile {
    kind: ChangeKind,
    baseline: Baseline,
    /// The digest of the file as the session's last tracked write left it. A
    /// current read that disagrees means the file moved outside the session.
    post_digest: String,
}

pub(in crate::tools) type ChangeLedger = Arc<Mutex<HashMap<PathBuf, TrackedFile>>>;

/// The change ledger detached from its [`ExecutionContext`], so a blocking
/// worker can consult and update it inside the per-path mutation lock it
/// already holds — the same placement that keeps `edit_file`'s freshness gate
/// correct under concurrency.
#[derive(Debug, Clone)]
pub struct ChangeLedgerHandle(ChangeLedger);

impl ChangeLedgerHandle {
    /// Wrap a ledger the caller owns. Visibility is scoped to the tools module,
    /// so `ExecutionContext` can build the handle it hands to `record_change`
    /// while Callers outside `crate::tools` never name the ledger.
    pub(in crate::tools) fn wrap(ledger: ChangeLedger) -> Self {
        Self(ledger)
    }
}

impl ChangeLedgerHandle {
    /// The ledger the handle names. Recovered from poison rather than
    /// propagated, like the read ledger: a panic in another thread must not
    /// take this session's diff history down with it.
    fn ledger(&self) -> MutexGuard<'_, HashMap<PathBuf, TrackedFile>> {
        self.0.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("change ledger lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }
}

/// Record one mutation of `target` into the session's change ledger.
///
/// The session floor is captured on the *first* change to a path and never
/// refreshed, so a later edit still diffs against the session-start content.
/// Only the post-write digest advances on subsequent mutations. That is the
/// `session floor`/cumulative property the plan pins with a test.
/// The ledger key for a target path.
///
/// Keys must share the prefix of the canonicalized `workspace_root` that
/// `ExecutionContext` stores, or rendering strips no prefix and every outcome
/// degrades to `Unreadable`. On macOS the temp and home trees are symlinked
/// (`/var` -> `/private/var`), so a caller-supplied path that looks correct can
/// still miss. Canonicalize the parent rather than the target: a `Created`
/// entry is recorded for a path that need not exist yet.
fn canonical_key(target: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(target) {
        return canonical;
    }
    match (target.parent(), target.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|parent| parent.join(name))
            .unwrap_or_else(|_| target.to_path_buf()),
        _ => target.to_path_buf(),
    }
}

pub fn record_change(
    ledger: ChangeLedgerHandle,
    target: &Path,
    previous: &str,
    kind: ChangeKind,
    content: &str,
) {
    let post_digest = sha256_string(content.as_bytes());
    let target = &canonical_key(target);
    let mut entries = ledger.ledger();
    if let Some(existing) = entries.get_mut(target) {
        // The floor stands; only the digest `/diff` compares against moves, so
        // a chain of mutations still reads as one cumulative change.
        existing.post_digest = post_digest;
        return;
    }
    if entries.len() >= MAX_TRACKED_PATHS {
        tracing::warn!(
            path = target.display().to_string(),
            "session change ledger reached its {MAX_TRACKED_PATHS}-path cap"
        );
        return;
    }
    let digest = sha256_string(previous.as_bytes());
    let baseline = if kind == ChangeKind::Created {
        Baseline::Created
    } else if previous.len() > MAX_DIFF_INPUT_BYTES {
        Baseline::TooLarge { digest }
    } else {
        Baseline::String(previous.to_string())
    };
    entries.insert(
        target.to_path_buf(),
        TrackedFile {
            kind,
            baseline,
            post_digest,
        },
    );
}

/// A typed failure of one `/diff` path — something the user can act on, not
/// just swallow. Each variant is a materially different answer.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DiffError {
    /// A tracked path no longer exists on disk (deleted externally or by a
    /// later non-Pluto mutation).
    #[error("the file no longer exists")]
    PathGone,
    /// Baseline or current bytes are not UTF-8 text (diffable content only).
    #[error("the file is not UTF-8 text")]
    Binary,
    /// The pre-session content exceeds the capture cap.
    #[error("the file is too large to diff")]
    TooLarge,
    /// The filesystem read failed for another reason (permissions, I/O).
    #[error("the file could not be read")]
    Unreadable,
    /// The current digest does not equal the tracked last post-write digest, so
    /// the file moved after the session's last mutation. Rendering a diff here
    /// would claim credit for an out-of-band change.
    #[error("the file changed outside the session's tracked tools")]
    ChangedOutside,
    /// `/diff <path>` names a path this session's tools never touched.
    #[error("this path was not changed this session")]
    NotTracked,
}

/// One per-path answer to a `/diff` query: a rendered cumulative diff, or a
/// typed failure the CLI can present as its own error row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffOutcome {
    /// The path is diffable and the current content has not moved outside the
    /// session — a real `/diff` block.
    Rendered {
        /// Workspace-relative display path.
        path: String,
        /// Whether the session created or merely modified the file.
        operation: ChangeKind,
        /// The unified diff against the session floor.
        diff: FileDiff,
    },
    /// The path could not be rendered, for a specific [`DiffError`].
    Error {
        /// The display path the error names — workspace-relative when it
        /// resolves, the caller's spelling for `NotTracked`.
        path: String,
        error: DiffError,
    },
}

/// Render `/diff` for every tracked path, sorted by display path.
pub fn render_changes(handle: ChangeLedgerHandle, workspace_root: &Path) -> Vec<DiffOutcome> {
    let snapshot: Vec<(PathBuf, TrackedFile)> = {
        let entries = handle.ledger();
        entries
            .iter()
            .map(|(path, tracked)| (path.clone(), tracked.clone()))
            .collect()
    };
    let mut outcomes = snapshot
        .iter()
        .map(|(path, tracked)| render_tracked(workspace_root, path, tracked))
        .collect::<Vec<_>>();
    outcomes.sort_by_key(outcome_path);
    outcomes
}

/// Render `/diff <raw>`: render the one tracked path, or a `NotTracked` error
/// when the name does not resolve to a path the session touched.
pub fn render_change(handle: ChangeLedgerHandle, workspace_root: &Path, raw: &str) -> DiffOutcome {
    let Some(path) = resolve_workspace_path(workspace_root, raw) else {
        return DiffOutcome::Error {
            path: raw.to_string(),
            error: DiffError::NotTracked,
        };
    };
    let tracked = {
        let entries = handle.ledger();
        entries.get(&path).cloned()
    };
    match tracked {
        Some(tracked) => render_tracked(workspace_root, &path, &tracked),
        None => DiffOutcome::Error {
            path: raw.to_string(),
            error: DiffError::NotTracked,
        },
    }
}

fn outcome_path(outcome: &DiffOutcome) -> String {
    match outcome {
        DiffOutcome::Rendered { path, .. } => path.clone(),
        DiffOutcome::Error { path, .. } => path.clone(),
    }
}

/// Render one tracked path against the session floor.
fn render_tracked(workspace_root: &Path, path: &Path, tracked: &TrackedFile) -> DiffOutcome {
    let Ok(display) = path.strip_prefix(workspace_root) else {
        // The ledger only ever holds workspace-resolved paths, so this is
        // defensive against one that somehow escaped the workspace.
        return DiffOutcome::Error {
            path: path.display().to_string(),
            error: DiffError::Unreadable,
        };
    };
    let display = display.to_string_lossy().into_owned();
    if matches!(tracked.baseline, Baseline::TooLarge { .. }) {
        return DiffOutcome::Error {
            path: display,
            error: DiffError::TooLarge,
        };
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => {
            let error = if path.exists() {
                DiffError::Unreadable
            } else {
                DiffError::PathGone
            };
            return DiffOutcome::Error {
                path: display,
                error,
            };
        }
    };
    let Some(content) = String::from_utf8(bytes).ok() else {
        return DiffOutcome::Error {
            path: display,
            error: DiffError::Binary,
        };
    };
    if sha256_string(content.as_bytes()) != tracked.post_digest {
        return DiffOutcome::Error {
            path: display,
            error: DiffError::ChangedOutside,
        };
    }
    let baseline = match &tracked.baseline {
        Baseline::Created => String::new(),
        Baseline::String(text) => text.to_string(),
        Baseline::TooLarge { .. } => unreachable!("the TooLarge case returned above"),
    };
    DiffOutcome::Rendered {
        path: display,
        operation: tracked.kind,
        diff: unified_diff(&baseline, &content),
    }
}

/// Resolve a user-supplied `/diff` path to its canonical workspace path, or
/// `None` when it does not exist, would escape, or lies outside the workspace.
fn resolve_workspace_path(workspace_root: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let raw_path = PathBuf::from(raw);
    let candidate = if raw_path.is_absolute() {
        raw_path
    } else {
        workspace_root.join(raw_path)
    };
    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    fs::canonicalize(&candidate)
        .ok()
        .filter(|path| path.starts_with(workspace_root))
}

fn sha256_string(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ExecutionContext;
    use crate::tools::fs::tests::{context, execute, read_whole};
    use crate::tools::fs::{EditFileTool, WriteFileTool};

    #[tokio::test]
    async fn a_created_file_renders_as_a_cumulative_create_diff() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "alpha\nbeta\n", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("created file must be rendered");
        };
        let DiffOutcome::Rendered {
            path,
            operation,
            diff,
        } = outcome.clone()
        else {
            panic!("created file must render a diff, got {outcome:?}");
        };
        assert!(path.contains("f.txt"), "got {path}");
        assert_eq!(operation, ChangeKind::Created);
        assert_eq!((diff.lines_added, diff.lines_removed), (2, 0));
        assert!(diff.text.contains("+alpha"), "{}", diff.text);
        assert!(diff.text.contains("+beta"), "{}", diff.text);
    }

    /// The session floor, exercised by a mutation: a `write_file` then an
    /// `edit_file` of the same path renders the full create→current delta,
    /// never just the edit's own delta. Refreshing the floor on every write
    /// instead of only the first one would turn the `edit_file` pre-image into
    /// the baseline, dropping the create lines and breaking this assertion.
    #[tokio::test]
    async fn write_then_edit_renders_against_the_session_floor_not_the_last_mutation() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "alpha\nbeta\n", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();
        // The write refressed the read ledger, so the edit needs no read.
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "beta", "new_text": "gamma" }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("write+edit must record one cumulative entry");
        };
        let DiffOutcome::Rendered {
            path,
            operation,
            diff,
        } = outcome.clone()
        else {
            panic!("expected a rendered diff, got {outcome:?}");
        };
        assert!(path.contains("f.txt"), "got {path}");
        assert_eq!(operation, ChangeKind::Created);
        // The floor is empty (the file was created this session), so every line
        // reads as an insertion — not a delta that replaced one line.
        assert_eq!((diff.lines_added, diff.lines_removed), (2, 0));
        assert!(diff.text.contains("+alpha"), "{}", diff.text);
        assert!(diff.text.contains("+gamma"), "{}", diff.text);
    }

    #[tokio::test]
    async fn an_edited_preexisting_file_diffs_against_its_original_content() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "two", "new_text": "TWO" }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("edited preexisting file must render");
        };
        let DiffOutcome::Rendered {
            operation, diff, ..
        } = outcome.clone()
        else {
            panic!("expected a rendered diff, got {outcome:?}");
        };
        assert_eq!(operation, ChangeKind::Modified);
        assert_eq!((diff.lines_added, diff.lines_removed), (1, 1));
        assert!(diff.text.contains("+TWO"), "{}", diff.text);
    }

    #[tokio::test]
    async fn render_change_narrows_to_one_tracked_path_and_reports_untracked() {
        let (root, ctx) = context(4096, 4096);
        let a = root.path().join("a.txt");
        let b = root.path().join("b.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({ "absolute_path": a, "content": "A\n" }),
            &ctx,
        )
        .await
        .unwrap();
        execute(
            &WriteFileTool,
            serde_json::json!({ "absolute_path": b, "content": "B\n" }),
            &ctx,
        )
        .await
        .unwrap();

        let DiffOutcome::Rendered { path, .. } =
            render_change(ctx.change_handle(), &ctx.workspace_root, "a.txt")
        else {
            panic!("a.txt must render");
        };
        assert!(path.contains("a.txt"), "got {path}");

        let DiffOutcome::Error { path, error } = render_change(
            ctx.change_handle(),
            &ctx.workspace_root,
            "never-touched.txt",
        ) else {
            panic!("untracked path must be an error");
        };
        assert!(path.contains("never-touched.txt"), "got {path}");
        assert_eq!(error, DiffError::NotTracked);
    }

    #[test]
    fn render_all_sorts_by_display_path() {
        let handle = ChangeLedgerHandle::wrap(ChangeLedger::default());
        let root = Path::new(".");
        for (name, content) in [("z.txt", "z"), ("a.txt", "a"), ("m.txt", "m")] {
            record_change(
                handle.clone(),
                Path::new(name),
                "",
                ChangeKind::Created,
                content,
            );
        }
        let paths = render_changes(handle, root)
            .iter()
            .map(outcome_path_of)
            .collect::<Vec<_>>();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    fn outcome_path_of(outcome: &DiffOutcome) -> String {
        match outcome {
            DiffOutcome::Rendered { path, .. } => path.clone(),
            DiffOutcome::Error { path, .. } => path.clone(),
        }
    }

    /// A tracked path that no longer exists on disk must come back as
    /// [`DiffError::PathGone`] rather than crashing or reading whatever sits
    /// there now.
    #[tokio::test]
    async fn a_path_with_no_file_on_disk_reports_path_gone() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("ghost.txt");
        // A session tool recorded a change here, but the file never exists on
        // disk (deleted out of band, or a recorded change whose write never
        // landed). Either way the tracked path is gone.
        record_change(
            ctx.change_handle(),
            &path,
            "",
            ChangeKind::Created,
            "content\n",
        );

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("a missing tracked path must produce a per-file error");
        };
        let DiffOutcome::Error { error, .. } = outcome.clone() else {
            panic!("expected PathGone error, got {outcome:?}");
        };
        assert_eq!(error, DiffError::PathGone);
    }

    #[tokio::test]
    async fn out_of_band_file_edits_report_changed_outside() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({ "absolute_path": path, "content": "tracked\n" }),
            &ctx,
        )
        .await
        .unwrap();
        // An external (non-Pluto) write moves the digest past the session's
        // last tracked post-image.
        std::fs::write(&path, "external\n").unwrap();

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("expected a changed-outside error row");
        };
        let DiffOutcome::Error { error, .. } = outcome.clone() else {
            panic!("expected an error outcome, got {outcome:?}");
        };
        assert_eq!(error, DiffError::ChangedOutside);
    }

    #[tokio::test]
    async fn binary_current_bytes_report_binary() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({ "absolute_path": path, "content": "text\n" }),
            &ctx,
        )
        .await
        .unwrap();
        std::fs::write(&path, [0xff, 0xfe]).unwrap();

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("binary current bytes must yield a per-file error");
        };
        let DiffOutcome::Error { error, .. } = outcome.clone() else {
            panic!("expected an error, got {outcome:?}");
        };
        assert_eq!(error, DiffError::Binary);
    }

    #[test]
    fn an_over_cap_baseline_reports_too_large() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("f.txt");
        std::fs::write(&path, "current").unwrap();
        let ctx = ExecutionContext::with_test_policy(root.path().to_path_buf());
        let huge = "x\n".repeat(MAX_DIFF_INPUT_BYTES + 1);
        record_change(
            ctx.change_handle(),
            &path,
            &huge,
            ChangeKind::Modified,
            "current",
        );

        let outcomes = render_changes(ctx.change_handle(), &ctx.workspace_root);
        let [outcome] = outcomes.as_slice() else {
            panic!("an over-cap baseline must still name the path as too large");
        };
        let DiffOutcome::Error { error, .. } = outcome.clone() else {
            panic!("expected a TooLarge error, got {outcome:?}");
        };
        assert_eq!(error, DiffError::TooLarge);
    }
}
