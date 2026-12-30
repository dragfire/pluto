//! `write_file`: atomic create, overwrite, and append.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Named;
use crate::tools::context::{ReadEvidence, TargetBoundary, TargetPath};
use crate::tools::external::{PathAccess, PathArgument, external_requirement};
use crate::tools::fs::{
    MutationEnv, atomic_persist, check_expected_digest_preflight, check_overwrite_revision,
    create_parent_dirs, is_occupied, mutation_lock, mutation_report, open_existing,
    read_within_limit, revalidate_target, sha256_bytes, validate_digest,
};
use crate::tools::session_changes::{ChangeKind, record_change};
use crate::tools::{
    ExecutionContext, ExecutionRequirement, Tool, ToolOutput, ToolResultMetadata, schema_json,
};

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WriteMode {
    #[default]
    Overwrite,
    Create,
    Append,
}

impl From<WriteMode> for PathAccess {
    fn from(mode: WriteMode) -> Self {
        match mode {
            WriteMode::Overwrite => Self::Overwrite,
            WriteMode::Create => Self::Create,
            WriteMode::Append => Self::Append,
        }
    }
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
    /// Existing files require revision evidence from a prior read or the
    /// `expected_sha256` field. An overwrite of a missing path creates it.
    #[serde(default)]
    mode: WriteMode,
    #[serde(default = "default_true")]
    #[serde(alias = "createParentDirs")]
    create_parent_dirs: bool,
    #[serde(alias = "expectedSha256")]
    /// The current SHA-256 digest. This authorizes overwriting an existing file
    /// the session has not read and is rechecked immediately before commit.
    expected_sha256: Option<String>,
}

fn default_true() -> bool {
    true
}

impl WriteFileArgs {
    fn parse(raw_args: &str) -> crate::tools::Result<Self> {
        let args: Self = serde_json::from_str(raw_args)?;
        if matches!(args.mode, WriteMode::Create) && args.expected_sha256.is_some() {
            return Err(anyhow::anyhow!("expected_sha256 is invalid with create mode").into());
        }
        validate_digest(args.expected_sha256.as_deref())?;
        Ok(args)
    }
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
    fn write_capability(&self) -> crate::tools::WriteCapability {
        crate::tools::WriteCapability::Tracked
    }

    fn description(&self) -> &'static str {
        "Atomically creates, overwrites, or appends to a regular UTF-8 file. \
         Overwriting an existing file requires that this session has read its current revision \
         or that you pass its current expected_sha256; a new file can be created without either. \
         Returns a unified diff of the change."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<WriteFileArgs>()
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        external_requirement(ctx, || {
            let args = WriteFileArgs::parse(raw_args)?;
            let path = (PathArgument::Named("absolute_path"), args.absolute_path);
            Ok((args.mode.into(), vec![path]))
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args = WriteFileArgs::parse(raw_args)?;
        let (target, boundary) = grant.into_file_authority().write_target(
            ctx,
            PathArgument::Named("absolute_path"),
            &args.absolute_path,
        )?;
        let workspace = ctx.workspace_root().to_path_buf();
        let files = boundary.touched(&target).into_iter().collect();
        let artifact_path = target.clone();
        let env = MutationEnv::from_context(ctx);
        let report = ctx
            .mutations()
            .spawn_with_token(move |cancel| {
                write_file(
                    target,
                    workspace,
                    boundary,
                    args,
                    env.with_cancel_token(cancel),
                )
            })
            .map_err(|error| anyhow::anyhow!("write_file mutation could not be admitted: {error}"))?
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
            files,
        })
    }
}

fn write_file(
    target: TargetPath,
    workspace: PathBuf,
    boundary: TargetBoundary,
    args: WriteFileArgs,
    env: MutationEnv,
) -> Result<String> {
    let MutationEnv {
        limit,
        lock_timeout,
        ledger,
        changes,
        cancel,
        writer,
        progress,
    } = env;
    let lock_started_at = std::time::Instant::now();
    let lock = mutation_lock(target.as_path());
    let _guard = lock.acquire(
        &writer,
        lock_started_at,
        lock_timeout,
        &cancel,
        progress.as_ref(),
        &target.display_label(&workspace),
    )?;
    if args.create_parent_dirs {
        create_parent_dirs(&boundary, &target)?;
    }
    revalidate_target(&boundary, &target)?;
    let existing = is_occupied(&boundary, &target);
    match args.mode {
        WriteMode::Create => ensure!(!existing, "create mode requires a path that does not exist"),
        WriteMode::Append => ensure!(existing, "append mode requires an existing file"),
        WriteMode::Overwrite => {}
    }
    let mut previous = String::new();
    // The pre-image digest is re-checked at the rename. Append derives its
    // output from those bytes, and an overwrite of an existing file must not
    // discard an external change that lands after its revision check. Create
    // and overwrite of an absent path have no pre-image to protect.
    let mut commit_pre_image: Option<String> = None;
    let permissions = if existing {
        let (file, metadata) =
            open_existing(&boundary, &target)?.context("write_file supports regular files only")?;
        // Bounded: a small replacement must not allocate a huge pre-image.
        let existing_bytes = read_within_limit(file, limit)?;
        let pre_image = sha256_bytes(&existing_bytes);
        if matches!(args.mode, WriteMode::Append) {
            commit_pre_image = Some(pre_image.clone());
        }
        previous = String::from_utf8(existing_bytes)
            .map_err(|_| anyhow::anyhow!("write_file supports UTF-8 text files only"))?;
        let known = ledger.previous_read(&target).map(|record| record.digest);
        match args.mode {
            WriteMode::Overwrite => {
                check_overwrite_revision(
                    &boundary,
                    &target,
                    args.expected_sha256.as_deref(),
                    known.as_deref(),
                    &pre_image,
                )?;
                commit_pre_image = Some(pre_image);
            }
            WriteMode::Append => check_expected_digest_preflight(
                &boundary,
                &target,
                args.expected_sha256.as_deref(),
                known.as_deref(),
            )?,
            WriteMode::Create => {}
        }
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
    #[cfg(test)]
    super::tests::mutation_test_checkpoint(target.as_path())?;
    atomic_persist(
        &target,
        updated.as_bytes(),
        permissions,
        matches!(args.mode, WriteMode::Create) || !existing,
        &boundary,
        commit_pre_image
            .as_deref()
            .or(args.expected_sha256.as_deref()),
    )?;
    // Captured here, still holding the per-path mutation lock, so `/diff`
    // reports this write as one cumulative change against the session floor.
    // Classify by what existed at the lock boundary: default overwrite can
    // create a new file as well as replace an existing one.
    let kind = if existing {
        ChangeKind::Modified
    } else {
        ChangeKind::Created
    };
    record_change(
        changes, &writer, &target, &workspace, &previous, kind, &updated,
    );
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
    use std::fs;

    #[tokio::test]
    async fn write_and_edit_refuse_a_protected_target_inside_the_workspace() {
        let (root, ctx) = context(4096, 4096);
        let secret = root.path().join("secret");
        fs::create_dir(&secret).unwrap();
        let file = secret.join("token");
        fs::write(&file, "before").unwrap();
        let ctx = ctx.with_protected_roots(vec![secret.clone()]);
        let mut targets = vec![file.clone(), secret.join("new")];
        #[cfg(unix)]
        {
            let alias = root.path().join("alias");
            std::os::unix::fs::symlink(&file, &alias).unwrap();
            targets.push(alias);
        }
        // A matching digest authorizes the unread overwrite, leaving protection
        // as the only refusal.
        let digest = crate::tools::fs::sha256_bytes(b"before");

        for target in targets {
            let mut write = serde_json::json!({ "absolute_path": target, "content": "after" });
            if target.exists() {
                write["expected_sha256"] = digest.clone().into();
            }
            let edit = serde_json::json!({
                "absolute_path": target,
                "edits": [{ "old_text": "before", "new_text": "after" }],
                "expected_sha256": digest,
            });
            for (tool, args) in [
                (&WriteFileTool as &dyn crate::tools::Tool, write),
                (&crate::tools::fs::EditFileTool, edit),
            ] {
                let error = execute(tool, args, &ctx).await.unwrap_err().to_string();
                assert!(error.contains("protected path"), "{error}");
            }
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "before");
        assert!(!secret.join("new").exists());
    }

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
        let typo = execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "bad", "expected_sha256": "0".repeat(64)
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(typo.contains("mistyped digest"), "{typo}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_swapped_after_resolution_gets_no_new_directories() {
        let base = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(base.path()).unwrap();
        let workspace = base.join("workspace");
        let secret = workspace.join("secret");
        let outside = base.join("outside");
        let other = workspace.join("other");
        for directory in [&secret, &outside, &other] {
            fs::create_dir_all(directory).unwrap();
        }
        // Protecting `other/new/deeper` leaves `other/new` itself creatable, so
        // only a check of the whole destination keeps it from appearing.
        let ctx = ExecutionContext::with_test_policy(workspace.clone())
            .with_protected_roots(vec![secret.clone(), other.join("new/deeper")]);

        for (index, (destination, refusal)) in [
            (&secret, "protected path"),
            (&outside, "outside workspace"),
            (&other, "protected path"),
        ]
        .into_iter()
        .enumerate()
        {
            let parent = workspace.join(format!("dir-{index}"));
            fs::create_dir(&parent).unwrap();
            let raw = parent.join("new/deeper/file");
            let (target, boundary) = ctx
                .resolve_authorized_write_target(raw.to_str().unwrap())
                .unwrap();
            fs::remove_dir(&parent).unwrap();
            std::os::unix::fs::symlink(destination, &parent).unwrap();

            let args =
                serde_json::from_value(serde_json::json!({"absolute_path": raw, "content": "x"}))
                    .unwrap();
            let error = write_file(
                target,
                workspace.clone(),
                boundary,
                args,
                MutationEnv::from_context(&ctx),
            )
            .unwrap_err()
            .to_string();

            assert!(error.contains(refusal), "{error}");
            assert_eq!(fs::read_dir(destination).unwrap().count(), 0, "{error}");
        }
    }

    #[tokio::test]
    async fn write_creates_missing_parents_one_below_another() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("a/b/c/file");

        execute(
            &WriteFileTool,
            serde_json::json!({"absolute_path": path, "content": "nested"}),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "nested");
    }

    #[tokio::test]
    async fn existing_overwrite_requires_current_revision_evidence() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("unread.txt");
        fs::write(&path, "original").unwrap();

        let error = execute(
            &WriteFileTool,
            serde_json::json!({"absolute_path": path, "content": "replacement"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("no revision evidence"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert!(
            ctx.previous_read(&path).is_none(),
            "a refused overwrite must not seed evidence"
        );
    }

    #[tokio::test]
    async fn stale_overwrite_from_a_second_reader_preserves_the_first_writer() {
        use crate::identity::{SubagentId, WriterId};
        use crate::tools::{ExecutionContext, ExecutionGrant, ExecutionPolicy, ToolRegistry};
        use std::sync::Arc;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("shared.txt");
        fs::write(&path, "original").unwrap();
        let policy = ExecutionPolicy::default();
        let first = ExecutionContext::with_policy(root.path().to_path_buf(), policy.clone())
            .with_writer_id(WriterId::Root);
        let second = ExecutionContext::with_policy(root.path().to_path_buf(), policy)
            .with_writer_id(WriterId::Subagent(
                SubagentId::try_from("sa_0123456789abcdef0123456789abcdef").unwrap(),
            ));
        let mut registry = ToolRegistry::new();
        registry.add(Arc::new(crate::tools::fs::ReadFileTool));
        registry.add(Arc::new(WriteFileTool));
        let path_arg = path.to_string_lossy().to_string();
        let read_call = crate::providers::ToolCall {
            id: "read".into(),
            name: "read_file".to_string(),
            args: serde_json::json!({"absolute_path": path_arg, "force": true})
                .to_string()
                .into(),
        };
        registry
            .execute_call(&read_call, &first, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        registry
            .execute_call(&read_call, &second, ExecutionGrant::sandboxed())
            .await
            .unwrap();

        let first_write = crate::providers::ToolCall {
            id: "first-write".into(),
            name: "write_file".to_string(),
            args: serde_json::json!({"absolute_path": path_arg, "content": "first writer"})
                .to_string()
                .into(),
        };
        registry
            .execute_call(&first_write, &first, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        let stale_write = crate::providers::ToolCall {
            id: "stale-write".into(),
            name: "write_file".to_string(),
            args: serde_json::json!({"absolute_path": path_arg, "content": "stale writer"})
                .to_string()
                .into(),
        };
        let second_error = registry
            .execute_call(&stale_write, &second, ExecutionGrant::sandboxed())
            .await
            .unwrap_err()
            .to_string();

        assert!(second_error.contains("SHA-256 conflict"), "{second_error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "first writer");
        assert_eq!(
            second
                .previous_read(
                    second
                        .canonicalize_for_ledger_lookup("shared.txt")
                        .unwrap()
                        .as_path()
                )
                .unwrap()
                .digest,
            crate::tools::fs::sha256_bytes(b"original"),
            "the stale reader's evidence must not be silently refreshed"
        );
    }

    #[tokio::test]
    async fn explicit_digest_authorizes_an_unread_overwrite() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("digest.txt");
        fs::write(&path, "original").unwrap();
        let expected = sha256_bytes(b"original");

        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "replacement", "expected_sha256": expected
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
        assert_eq!(
            ctx.previous_read(
                ctx.canonicalize_for_ledger_lookup("digest.txt")
                    .unwrap()
                    .as_path()
            )
            .unwrap()
            .digest,
            sha256_bytes(b"replacement")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overwrite_rechecks_the_preimage_after_revision_authorization() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("external-change.txt");
        fs::write(&path, "original").unwrap();
        crate::tools::fs::tests::read_whole(&ctx, &path).await;
        let mut checkpoint = crate::tools::fs::tests::MutationTestCheckpoint::install(&path);
        let registry = crate::tools::fs::tests::fs_tool_registry();
        let call_registry = registry.clone();
        let call_context = std::sync::Arc::new(ctx);
        let task_context = std::sync::Arc::clone(&call_context);
        let task_path = path.clone();
        let task = tokio::spawn(async move {
            crate::tools::fs::tests::execute_registered(
                &call_registry,
                "write_file",
                serde_json::json!({
                    "absolute_path": task_path,
                    "content": "pluto replacement"
                }),
                &task_context,
            )
            .await
        });

        checkpoint.wait_until_entered();
        fs::write(&path, "external change").unwrap();
        checkpoint.release();

        let error = task.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("SHA-256 conflict"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "external change");
        assert_eq!(
            call_context
                .previous_read(
                    call_context
                        .canonicalize_for_ledger_lookup("external-change.txt")
                        .unwrap()
                        .as_path(),
                )
                .unwrap()
                .digest,
            sha256_bytes(b"original"),
            "a failed pre-image check must not refresh revision evidence"
        );
    }

    #[tokio::test]
    async fn absent_overwrite_create_and_unread_append_remain_supported() {
        let (root, ctx) = context(4096, 4096);
        let created_by_overwrite = root.path().join("overwrite-new.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": created_by_overwrite, "content": "new"
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&created_by_overwrite).unwrap(), "new");
        let crate::tools::session_changes::DiffOutcome::Rendered { operation, .. } =
            crate::tools::session_changes::render_change(
                ctx.change_handle(),
                "overwrite-new.txt",
                ctx.canonicalize_for_ledger_lookup("overwrite-new.txt"),
            )
        else {
            panic!("a default overwrite of a missing path must be tracked as a create");
        };
        assert_eq!(operation, ChangeKind::Created);

        let created = root.path().join("create.txt");
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": created, "content": "created", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();

        let appended = root.path().join("unread-append.txt");
        fs::write(&appended, "preimage").unwrap();
        execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": appended, "content": "-tail", "mode": "append"
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(appended).unwrap(), "preimage-tail");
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
