//! `write_file`: atomic create, overwrite, and append.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Named;
use crate::tools::context::{TargetBoundary, TargetPath};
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
    /// Existing files require current session revision evidence or
    /// `expected_sha256`. An overwrite of a missing path creates it.
    #[serde(default)]
    mode: WriteMode,
    #[serde(default = "default_true")]
    #[serde(alias = "createParentDirs")]
    create_parent_dirs: bool,
    #[serde(alias = "expectedSha256")]
    /// Current SHA-256 digest. It authorizes an overwrite without a matching
    /// session revision and is rechecked immediately before commit.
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
        "Atomically creates, overwrites, or appends to a regular UTF-8 file. Overwriting \
         an existing file requires that this session has read its current revision with read_file, \
         or that you pass its current expected_sha256; reading it through bash does not count. \
         A new file needs neither. Returns a unified diff of the change."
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
        // Attach the path because this call may record or carry a revision that
        // a history trim must be able to clear.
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
    // Recorded before the guard is dropped so another tracked mutation cannot
    // observe the new file bytes with the old ledger record.
    //
    // Hashed from `updated`, never `args.content`, which is only the tail of an
    // append.
    let previous_digest = sha256_bytes(previous.as_bytes());
    let updated_digest = sha256_bytes(updated.as_bytes());
    match args.mode {
        WriteMode::Overwrite | WriteMode::Create => {
            ledger.record_known_bytes(&target, updated_digest);
        }
        WriteMode::Append => {
            ledger.carry_forward_if_current(&target, &previous_digest, updated_digest);
        }
    }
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
        assert!(error.contains("read_file"), "{error}");
        assert!(error.contains("expected_sha256"), "{error}");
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
        assert_eq!(fs::read_to_string(&appended).unwrap(), "preimage-tail");
        assert!(ctx.previous_read(&appended).is_none());
        let error = execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": appended, "content": "replacement", "mode": "overwrite"
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no revision evidence"), "{error}");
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
    /// An append carries the digest for the full post-image, not its tail.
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

    #[tokio::test]
    async fn a_read_and_edit_keep_the_overwrite_record_current() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f.txt");
        fs::write(&path, "alpha\nbeta\n").unwrap();
        crate::tools::fs::tests::read_whole(&ctx, &path).await;
        execute(
            &crate::tools::fs::EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        execute(
            &WriteFileTool,
            serde_json::json!({ "absolute_path": path, "content": "replacement" }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
    }

    #[tokio::test]
    async fn trimming_an_older_result_revokes_a_newer_result_for_the_same_path() {
        let (root, ctx) = context(4096, 8192);
        let path = root.path().join("f");
        fs::write(&path, "alpha\nbeta\n").unwrap();

        let read = crate::tools::fs::ReadFileTool
            .execute(
                &serde_json::json!({ "absolute_path": path, "force": true }).to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        ctx.record_artifacts("older-read", read.metadata.unwrap().artifact_paths);
        let overwrite = WriteFileTool
            .execute(
                &serde_json::json!({ "absolute_path": path, "content": "newer" }).to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        ctx.record_artifacts(
            "newer-overwrite",
            overwrite.metadata.unwrap().artifact_paths,
        );

        ctx.forget_call("older-read");
        let error = execute(
            &WriteFileTool,
            serde_json::json!({ "absolute_path": path, "content": "latest" }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no revision evidence"), "{error}");
        assert_eq!(fs::read_to_string(path).unwrap(), "newer");
    }

    #[tokio::test]
    async fn trimming_a_multi_file_batch_revokes_every_file_it_authorized() {
        let (root, ctx) = context(8192, 8192);
        let first = root.path().join("first");
        let second = root.path().join("second");
        let third = root.path().join("third");
        for (index, path) in [&first, &second, &third].into_iter().enumerate() {
            fs::write(path, "alpha\nbeta\n").unwrap();
            let read = crate::tools::fs::ReadFileTool
                .execute(
                    &serde_json::json!({ "absolute_path": path, "force": true }).to_string(),
                    &ctx,
                    crate::tools::ExecutionGrant::sandboxed(),
                )
                .await
                .unwrap();
            ctx.record_artifacts(
                &format!("read-{index}"),
                read.metadata.unwrap().artifact_paths,
            );
        }

        let batch = crate::tools::fs::EditFileTool
            .execute(
                &serde_json::json!({
                    "files": [
                        { "absolute_path": first,
                          "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] },
                        { "absolute_path": second,
                          "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] },
                        { "absolute_path": third,
                          "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] }
                    ]
                })
                .to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        ctx.record_artifacts("the-batch", batch.metadata.unwrap().artifact_paths);
        ctx.forget_call("the-batch");

        for path in [&first, &second, &third] {
            let error = execute(
                &WriteFileTool,
                serde_json::json!({ "absolute_path": path, "content": "clobbered" }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains("no revision evidence"), "{error}");
            assert_eq!(fs::read_to_string(path).unwrap(), "ALPHA\nbeta\n");
        }
    }
}
