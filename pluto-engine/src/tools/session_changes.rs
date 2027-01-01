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

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::sync::{Arc, Mutex, MutexGuard};

use sha2::{Digest, Sha256};
use thiserror::Error;

use super::context::TargetPath;
use super::diff::{FileDiff, MAX_DIFF_INPUT_BYTES, unified_diff};
use crate::bounded_file::ReadError;
use crate::identity::WriterId;
use crate::pinned;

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
/// session's last mutation left behind. Fields stay private; only the type name is
/// reachable within `crate::tools` so `ExecutionContext` can hold the ledger
/// it sits in without exposing any of a path's tracking state.
#[derive(Debug, Clone)]
pub(in crate::tools) struct TrackedFile {
    kind: ChangeKind,
    label: String,
    /// Outside the workspace, where nothing says that what is at the path now
    /// may be opened.
    external: bool,
    baseline: Baseline,
    writers: BTreeSet<WriterId>,
    /// The digest of the file as the session's last tracked write left it. A
    /// current read that disagrees means the file moved outside the session.
    post_digest: String,
}

#[derive(Debug, Default)]
pub(in crate::tools) struct ChangeLedgerState {
    entries: HashMap<std::path::PathBuf, TrackedFile>,
    overflowed: bool,
}

pub(in crate::tools) type ChangeLedger = Arc<Mutex<ChangeLedgerState>>;

/// Writer-filtered paths from the shared tracked-write ledger.
#[derive(Clone, PartialEq, Eq)]
pub struct WriterChanges {
    pub tracked: Vec<String>,
    pub shared: Vec<String>,
    pub truncated: bool,
}

impl fmt::Debug for WriterChanges {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WriterChanges")
            .field("tracked_count", &self.tracked.len())
            .field("shared_count", &self.shared.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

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
    fn ledger(&self) -> MutexGuard<'_, ChangeLedgerState> {
        self.0.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("change ledger lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }

    /// Return tracked paths attributed to one writer and the subset also
    /// touched by another writer. Overflow applies to every writer's view.
    pub fn snapshot_for_writer(&self, writer: &WriterId) -> WriterChanges {
        let ledger = self.ledger();
        let mut tracked = BTreeSet::new();
        let mut shared = BTreeSet::new();
        for entry in ledger.entries.values() {
            if !entry.writers.contains(writer) {
                continue;
            }
            let path = entry.label.clone();
            tracked.insert(path.clone());
            if entry.writers.iter().any(|candidate| candidate != writer) {
                shared.insert(path);
            }
        }
        WriterChanges {
            tracked: tracked.into_iter().collect(),
            shared: shared.into_iter().collect(),
            // Overflow is session-wide, so every writer is conservatively marked.
            truncated: ledger.overflowed,
        }
    }
}

/// Record one mutation of `target` into the session's change ledger.
///
/// The session floor is captured on the *first* change to a path and never
/// refreshed, so a later edit still diffs against the session-start content.
/// Only the post-write digest advances on subsequent mutations. That is the
/// `session floor`/cumulative property the plan pins with a test.
pub fn record_change(
    ledger: ChangeLedgerHandle,
    writer: &WriterId,
    target: &TargetPath,
    workspace_root: &std::path::Path,
    previous: &str,
    kind: ChangeKind,
    content: &str,
) {
    let post_digest = sha256_string(content.as_bytes());
    let mut ledger = ledger.ledger();
    if let Some(existing) = ledger.entries.get_mut(target.as_path()) {
        // The floor stands; only the digest `/diff` compares against moves, so
        // a chain of mutations still reads as one cumulative change.
        existing.writers.insert(writer.clone());
        existing.post_digest = post_digest;
        return;
    }
    if ledger.entries.len() >= MAX_TRACKED_PATHS {
        if !ledger.overflowed {
            tracing::warn!(
                path = target.display_label(workspace_root),
                "session change ledger reached its {MAX_TRACKED_PATHS}-path cap"
            );
        }
        ledger.overflowed = true;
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
    let label = target.display_label(workspace_root);
    ledger.entries.insert(
        target.as_path().to_path_buf(),
        TrackedFile {
            kind,
            label,
            external: !target.as_path().starts_with(workspace_root),
            baseline,
            writers: BTreeSet::from([writer.clone()]),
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
        /// Relative to the workspace, or absolute for a file outside it.
        path: String,
        /// Whether the session created or merely modified the file.
        operation: ChangeKind,
        /// The unified diff against the session floor.
        diff: FileDiff,
    },
    /// The path could not be rendered, for a specific [`DiffError`].
    Error {
        /// The display path the error names: as in [`Self::Rendered`] when it
        /// resolves, the caller's spelling for `NotTracked`.
        path: String,
        error: DiffError,
    },
}

/// Render `/diff` for every tracked path, sorted by display path.
pub fn render_changes(handle: ChangeLedgerHandle) -> Vec<DiffOutcome> {
    let snapshot: Vec<(std::path::PathBuf, TrackedFile)> = {
        let ledger = handle.ledger();
        ledger
            .entries
            .iter()
            .map(|(path, tracked)| (path.clone(), tracked.clone()))
            .collect()
    };
    let mut outcomes = snapshot
        .iter()
        .map(|(path, tracked)| render_tracked(path, tracked))
        .collect::<Vec<_>>();
    outcomes.sort_by_key(outcome_path);
    outcomes
}

/// Render `/diff <raw>`: render the one tracked path, or a `NotTracked` error
/// when the name does not resolve to a path the session touched.
/// `key` is the caller's already-resolved canonical ledger lookup, or `None`
/// when `raw` did not resolve at all. Resolution belongs to
/// `ExecutionContext::canonicalize_for_ledger_lookup`; reimplementing it here
/// would be a second copy of the confinement rules that has to agree with the
/// first.
pub fn render_change(
    handle: ChangeLedgerHandle,
    raw: &str,
    key: Option<std::path::PathBuf>,
) -> DiffOutcome {
    let not_tracked = || DiffOutcome::Error {
        path: raw.to_string(),
        error: DiffError::NotTracked,
    };
    let Some(path) = key else {
        return not_tracked();
    };
    let tracked = {
        let ledger = handle.ledger();
        ledger.entries.get(&path).cloned()
    };
    match tracked {
        Some(tracked) => render_tracked(&path, &tracked),
        None => not_tracked(),
    }
}

fn outcome_path(outcome: &DiffOutcome) -> String {
    match outcome {
        DiffOutcome::Rendered { path, .. } => path.clone(),
        DiffOutcome::Error { path, .. } => path.clone(),
    }
}

/// Render one tracked path against the session floor.
///
/// Keys are canonical path buffers and the display label was captured from the
/// target's source at record time, so workspace files keep workspace-relative
/// labels and external files show canonical absolute paths.
fn render_tracked(path: &std::path::Path, tracked: &TrackedFile) -> DiffOutcome {
    let display = tracked.label.clone();
    if matches!(tracked.baseline, Baseline::TooLarge { .. }) {
        return DiffOutcome::Error {
            path: display,
            error: DiffError::TooLarge,
        };
    }
    let bytes = if tracked.external {
        read_external(path)
    } else {
        fs::read(path)
    };
    let bytes = match bytes {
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

/// Follows no link and does not wait on a FIFO. The caller compares the content
/// with what the session wrote before it shows any of it.
fn read_external(path: &std::path::Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match pinned::open_file(path) {
        Ok(mut file) => file.read_to_end(&mut bytes)?,
        Err(ReadError::NotRegularFile) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(ReadError::Io(kind)) => return Err(kind.into()),
    };
    Ok(bytes)
}

fn sha256_string(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ExecutionContext;
    use crate::tools::fs::tests::{
        context, execute, execute_registered, fs_tool_registry, read_whole,
    };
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

        let outcomes = render_changes(ctx.change_handle());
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

        let outcomes = render_changes(ctx.change_handle());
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

        let outcomes = render_changes(ctx.change_handle());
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

        let DiffOutcome::Rendered { path, .. } = render_change(
            ctx.change_handle(),
            "a.txt",
            ctx.canonicalize_for_ledger_lookup("a.txt"),
        ) else {
            panic!("a.txt must render");
        };
        assert!(path.contains("a.txt"), "got {path}");

        let DiffOutcome::Error { path, error } = render_change(
            ctx.change_handle(),
            "never-touched.txt",
            ctx.canonicalize_for_ledger_lookup("never-touched.txt"),
        ) else {
            panic!("untracked path must be an error");
        };
        assert!(path.contains("never-touched.txt"), "got {path}");
        assert_eq!(error, DiffError::NotTracked);
    }

    #[test]
    fn render_all_sorts_by_display_path() {
        let root = tempfile::tempdir().unwrap();
        let ctx = ExecutionContext::with_test_policy(root.path().to_path_buf());
        for (name, content) in [("z.txt", "z"), ("a.txt", "a"), ("m.txt", "m")] {
            // Through the resolver: a `WorkspacePath` cannot be fabricated, which
            // is the property that makes an uncanonicalized ledger key
            // unrepresentable rather than merely unlikely.
            let target = TargetPath::from(ctx.resolve_write_target(name).unwrap());
            record_change(
                ctx.change_handle(),
                &WriterId::Root,
                &target,
                ctx.workspace_root(),
                "",
                ChangeKind::Created,
                content,
            );
        }
        let paths = render_changes(ctx.change_handle())
            .iter()
            .map(outcome_path_of)
            .collect::<Vec<_>>();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[tokio::test]
    async fn writer_attribution_accumulates_without_moving_the_session_floor() {
        let (root, mut ctx) = context(4096, 4096);
        let shared = root.path().join("shared.txt");
        let root_only = root.path().join("root-only.txt");
        let child_only = root.path().join("child-only.txt");
        std::fs::write(&shared, "shared floor").unwrap();
        std::fs::write(&root_only, "root floor").unwrap();
        read_whole(&ctx, &shared).await;
        read_whole(&ctx, &root_only).await;

        let registry = fs_tool_registry();
        execute_registered(
            &registry,
            "write_file",
            serde_json::json!({"absolute_path": shared, "content": "root change"}),
            &ctx,
        )
        .await
        .unwrap();
        execute_registered(
            &registry,
            "write_file",
            serde_json::json!({"absolute_path": root_only, "content": "root only changed"}),
            &ctx,
        )
        .await
        .unwrap();

        let child_id =
            crate::identity::SubagentId::try_from("sa_0123456789abcdef0123456789abcdef").unwrap();
        let child_writer = WriterId::Subagent(child_id.clone());
        ctx.set_writer_id(child_writer.clone());
        execute_registered(
            &registry,
            "edit_file",
            serde_json::json!({
                "absolute_path": shared,
                "edits": [{"old_text": "root change", "new_text": "child change"}]
            }),
            &ctx,
        )
        .await
        .unwrap();
        execute_registered(
            &registry,
            "write_file",
            serde_json::json!({"absolute_path": child_only, "content": "child created"}),
            &ctx,
        )
        .await
        .unwrap();

        let shared_key = ctx.canonicalize_for_ledger_lookup("shared.txt").unwrap();
        let root_key = ctx.canonicalize_for_ledger_lookup("root-only.txt").unwrap();
        let child_key = ctx
            .canonicalize_for_ledger_lookup("child-only.txt")
            .unwrap();
        let change_handle = ctx.change_handle();
        let entries = change_handle.ledger();
        let shared_record = entries.entries.get(&shared_key).unwrap();
        assert_eq!(
            shared_record.writers,
            BTreeSet::from([WriterId::Root, child_writer.clone()])
        );
        assert!(matches!(
            &shared_record.baseline,
            Baseline::String(floor) if floor == "shared floor"
        ));
        assert_eq!(shared_record.post_digest, sha256_string(b"child change"));
        assert_eq!(
            entries.entries.get(&root_key).unwrap().writers,
            BTreeSet::from([WriterId::Root])
        );
        assert_eq!(
            entries.entries.get(&child_key).unwrap().writers,
            BTreeSet::from([child_writer])
        );
        drop(entries);

        let DiffOutcome::Rendered { diff, .. } = render_change(
            ctx.change_handle(),
            "shared.txt",
            ctx.canonicalize_for_ledger_lookup("shared.txt"),
        ) else {
            panic!("the shared path remains diffable");
        };
        assert!(diff.text.contains("-shared floor"), "{}", diff.text);
        assert!(diff.text.contains("+child change"), "{}", diff.text);
    }

    #[test]
    fn writer_snapshots_are_sorted_shared_and_mark_ledger_overflow() {
        let root = tempfile::tempdir().unwrap();
        let ctx = ExecutionContext::with_test_policy(root.path().to_path_buf());
        let child_id =
            crate::identity::SubagentId::try_from("sa_0123456789abcdef0123456789abcdef").unwrap();
        let child = WriterId::Subagent(child_id);

        for (path, writer) in [
            ("z-shared.txt", WriterId::Root),
            ("a-root.txt", WriterId::Root),
            ("z-shared.txt", child.clone()),
            ("m-child.txt", child.clone()),
        ] {
            record_change(
                ctx.change_handle(),
                &writer,
                &TargetPath::from(ctx.resolve_write_target(path).unwrap()),
                ctx.workspace_root(),
                "",
                ChangeKind::Created,
                "content",
            );
        }

        let root_changes = ctx.change_handle().snapshot_for_writer(&WriterId::Root);
        assert_eq!(root_changes.tracked, ["a-root.txt", "z-shared.txt"]);
        assert_eq!(root_changes.shared, ["z-shared.txt"]);
        assert!(!root_changes.truncated);

        let child_changes = ctx.change_handle().snapshot_for_writer(&child);
        assert_eq!(child_changes.tracked, ["m-child.txt", "z-shared.txt"]);
        assert_eq!(child_changes.shared, ["z-shared.txt"]);
        assert!(!child_changes.truncated);

        for index in 0..=MAX_TRACKED_PATHS {
            let path = format!("overflow-{index:04}.txt");
            record_change(
                ctx.change_handle(),
                &WriterId::Root,
                &TargetPath::from(ctx.resolve_write_target(&path).unwrap()),
                ctx.workspace_root(),
                "",
                ChangeKind::Created,
                "content",
            );
        }
        let root_changes = ctx.change_handle().snapshot_for_writer(&WriterId::Root);
        assert!(root_changes.truncated);
        assert_eq!(root_changes.tracked.len(), MAX_TRACKED_PATHS - 1);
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
        // The `TempDir` must outlive the context, so it is bound even though the
        // path below is resolved through `ctx` rather than joined by hand.
        let (_root, ctx) = context(4096, 4096);
        // A session tool recorded a change here, but the file never exists on
        // disk (deleted out of band, or a recorded change whose write never
        // landed). Either way the tracked path is gone.
        record_change(
            ctx.change_handle(),
            &WriterId::Root,
            &TargetPath::from(ctx.resolve_write_target("ghost.txt").unwrap()),
            ctx.workspace_root(),
            "",
            ChangeKind::Created,
            "content\n",
        );

        let outcomes = render_changes(ctx.change_handle());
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

        let outcomes = render_changes(ctx.change_handle());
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

        let outcomes = render_changes(ctx.change_handle());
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
            &WriterId::Root,
            &TargetPath::from(ctx.resolve_write_target("f.txt").unwrap()),
            ctx.workspace_root(),
            &huge,
            ChangeKind::Modified,
            "current",
        );

        let outcomes = render_changes(ctx.change_handle());
        let [outcome] = outcomes.as_slice() else {
            panic!("an over-cap baseline must still name the path as too large");
        };
        let DiffOutcome::Error { error, .. } = outcome.clone() else {
            panic!("expected a TooLarge error, got {outcome:?}");
        };
        assert_eq!(error, DiffError::TooLarge);
    }
}
