//! `write_file`: atomic create, overwrite, and append.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Named;
use crate::tools::context::{ReadEvidence, WorkspacePath};
use crate::tools::fs::{
    MutationEnv, atomic_persist, check_expected_digest_preflight, mutation_lock, mutation_report,
    read_within_limit, revalidate_target, sha256_bytes, validate_digest,
};
use crate::tools::session_changes::{ChangeKind, record_change};
use crate::tools::{ExecutionContext, Tool, ToolOutput, ToolResultMetadata};

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WriteMode {
    #[default]
    Overwrite,
    Create,
    Append,
}

/// Advertised in snake_case only; see [`super::read::ReadFileArgs`] for why the
/// camelCase aliases and `deny_unknown_fields` travel together. `content` has
/// no `text` alias on purpose: that is a guess at a different tool's schema
/// rather than a spelling of this one's field, and accepting it would let a
/// call that meant something else write a file.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WriteFileArgs {
    /// Path to write. Absolute, or relative to the workspace root.
    #[serde(alias = "absolutePath")]
    absolute_path: String,
    content: String,
    #[serde(default)]
    mode: WriteMode,
    #[serde(default = "default_true")]
    #[serde(alias = "createParentDirs")]
    create_parent_dirs: bool,
    #[serde(alias = "expectedSha256")]
    expected_sha256: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug)]
pub struct WriteFileTool;

impl Named for WriteFileTool {
    fn name(&self) -> &'static str {
        "write_file"
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn description(&self) -> &'static str {
        "Atomically creates, overwrites, or appends to a regular UTF-8 file. \
         Returns a unified diff of the change."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WriteFileArgs)).unwrap()
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: WriteFileArgs = serde_json::from_str(raw_args)?;
        if matches!(args.mode, WriteMode::Create) && args.expected_sha256.is_some() {
            return Err(anyhow::anyhow!("expected_sha256 is invalid with create mode").into());
        }
        validate_digest(args.expected_sha256.as_deref())?;
        let target = ctx.resolve_write_target(&args.absolute_path)?;
        let workspace = ctx.workspace_root().to_path_buf();
        let artifact_path = target.clone();
        let env = MutationEnv::from_context(ctx);
        let report = ctx
            .mutations()
            .spawn(move || write_file(target, workspace, args, env))
            .await
            .context("write_file worker failed")??;
        // Carries the artifact for the same reason `read_file` does: this call
        // touched the read ledger, so a trim that elides it must be able to
        // forget the entry.
        Ok(ToolOutput {
            content: report,
            metadata: Some(ToolResultMetadata::single(
                artifact_path.as_path().display().to_string(),
            )),
        })
    }
}

fn write_file(
    target: WorkspacePath,
    workspace: PathBuf,
    args: WriteFileArgs,
    env: MutationEnv,
) -> Result<String> {
    let MutationEnv {
        limit,
        ledger,
        changes,
        cancel,
    } = env;
    let lock = mutation_lock(target.as_path());
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("mutation lock poisoned"))?;
    if args.create_parent_dirs
        && let Some(parent) = target.parent()
    {
        fs::create_dir_all(parent)?;
    }
    revalidate_target(&workspace, &target)?;
    let existing = target.exists();
    match args.mode {
        WriteMode::Create => ensure!(!existing, "create mode requires a path that does not exist"),
        WriteMode::Append => ensure!(existing, "append mode requires an existing file"),
        WriteMode::Overwrite => {}
    }
    let mut previous = String::new();
    // Digest of the pre-image an append derives its output from, re-checked at
    // the rename. See the note at `atomic_persist` in `edit/mod.rs`: the
    // mutation lock is process-local, so without this an external append landing
    // between the read below and the rename is silently discarded. Only
    // `Append` needs it — `Overwrite` and `Create` do not read the pre-image to
    // produce their output, so making them conditional on it would be a
    // different tool.
    let mut append_pre_image: Option<String> = None;
    let permissions = if existing {
        let metadata = fs::metadata(&target)?;
        ensure!(
            metadata.file_type().is_file(),
            "write_file supports regular files only"
        );
        // Bounded: a small replacement must not allocate a huge pre-image.
        let existing_bytes = read_within_limit(&target, limit)?;
        if matches!(args.mode, WriteMode::Append) {
            append_pre_image = Some(sha256_bytes(&existing_bytes));
        }
        previous = String::from_utf8(existing_bytes)
            .map_err(|_| anyhow::anyhow!("write_file supports UTF-8 text files only"))?;
        check_expected_digest_preflight(
            &target,
            args.expected_sha256.as_deref(),
            ledger.previous_read(&target).map(|r| r.digest).as_deref(),
        )?;
        Some(metadata.permissions())
    } else {
        ensure!(
            args.expected_sha256.is_none(),
            "expected_sha256 requires an existing file"
        );
        None
    };
    let updated = match args.mode {
        WriteMode::Append => format!("{previous}{}", args.content),
        WriteMode::Overwrite | WriteMode::Create => args.content.clone(),
    };
    ensure!(
        updated.len() <= limit,
        "final file exceeds maximum size of {limit} bytes"
    );
    // The last point before anything on disk changes. Past it the commit runs
    // to completion: a half-applied rename is worse than a late one.
    ensure!(
        !cancel.is_cancelled(),
        "cancelled before the write was committed; the file is unchanged"
    );
    atomic_persist(
        &target,
        updated.as_bytes(),
        permissions,
        matches!(args.mode, WriteMode::Create),
        &workspace,
        append_pre_image
            .as_deref()
            .or(args.expected_sha256.as_deref()),
    )?;
    // Captured here, still holding the per-path mutation lock, so `/diff`
    // reports this write as one cumulative change against the session floor.
    // `append` targets an existing file, hence `Modified`; only `create`
    // establishes a file that was not there.
    let kind = match args.mode {
        WriteMode::Create => ChangeKind::Created,
        WriteMode::Overwrite | WriteMode::Append => ChangeKind::Modified,
    };
    record_change(changes, &target, &previous, kind, &updated);
    let operation = match args.mode {
        WriteMode::Overwrite => "overwrite",
        WriteMode::Create => "create",
        WriteMode::Append => "append",
    };
    let report = mutation_report(
        operation,
        &target,
        &workspace,
        &previous,
        &updated,
        serde_json::json!({ "affected_bytes": args.content.len() }),
    );
    // Refreshed before the guard is dropped. Doing it after the worker returns
    // leaves a window where the file holds the new bytes but the ledger still
    // holds the old digest, and a concurrent `edit_file` reading in that gap is
    // rejected as stale against a change this very call made.
    //
    // Hashed from `updated`, never `args.content`, which is only the tail of an
    // append.
    //
    // An overwrite or create delivers the whole file — the caller authored
    // every byte. An append does not: the bytes it prepended were already there
    // and may never have been shown, so visibility carries forward rather than
    // being claimed. Claiming it would let the next whole-file read be answered
    // with "unchanged since you read it" for content nothing ever read.
    let previous_digest = sha256_bytes(previous.as_bytes());
    let evidence = match args.mode {
        WriteMode::Overwrite | WriteMode::Create => ReadEvidence::Whole,
        WriteMode::Append => ReadEvidence::Carried {
            pre_image: &previous_digest,
        },
    };
    ledger.note_read(
        &target,
        sha256_bytes(updated.as_bytes()),
        updated.lines().count(),
        evidence,
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::tests::{context, execute};

    #[tokio::test]
    async fn write_modes_preserve_permissions_and_enforce_digest() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file.txt");
        let created = execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "first", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();
        let digest = serde_json::from_str::<serde_json::Value>(&created).unwrap()["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "-second", "mode": "append",
                "expected_sha256": digest
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first-second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        let before = fs::read(&path).unwrap();
        assert!(
            execute(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": "bad", "expected_sha256": "0".repeat(64)
                }),
                &ctx
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn write_handles_nested_paths_modes_and_size_limits() {
        let (root, ctx) = context(1024, 8);
        let nested = root.path().join("a/b/file");
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": nested, "content": "ok"
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            execute(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": nested, "content": "again", "mode": "create"
                }),
                &ctx
            )
            .await
            .is_err()
        );
        assert!(
            execute(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": root.path().join("missing"), "content": "x", "mode": "append"
                }),
                &ctx
            )
            .await
            .is_err()
        );
        assert!(
            execute(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": nested, "content": "0123456789"
                }),
                &ctx
            )
            .await
            .is_err()
        );
    }
    /// A write establishes the freshness `edit_file` requires — including an
    /// append, whose post-image is the whole file and not the appended tail.
    /// Recording `args.content`'s digest instead leaves the ledger describing
    /// bytes that are only the end of the file, and the next edit is refused.
    #[tokio::test]
    async fn an_appended_file_can_be_edited_without_rereading() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "alpha\n", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "beta\n", "mode": "append"
            }),
            &ctx,
        )
        .await
        .unwrap();

        execute(
            &crate::tools::fs::EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "beta", "new_text": "BETA" }]
            }),
            &ctx,
        )
        .await
        .unwrap_or_else(|error| panic!("edit after append was refused: {error}"));

        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\nBETA\n");
    }
}
