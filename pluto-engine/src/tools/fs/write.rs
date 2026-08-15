//! `write_file`: atomic create, overwrite, and append.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Named;
use crate::tools::fs::{
    atomic_persist, check_expected_digest, mutation_lock, mutation_report, revalidate_target,
    validate_digest,
};
use crate::tools::{ExecutionContext, Tool, ToolOutput};

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WriteMode {
    #[default]
    Overwrite,
    Create,
    Append,
}

#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    /// Path to write. Absolute, or relative to the workspace root.
    absolute_path: String,
    content: String,
    #[serde(default)]
    mode: WriteMode,
    #[serde(default = "default_true")]
    create_parent_dirs: bool,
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
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        let output = tokio::task::spawn_blocking(move || {
            write_file(target, workspace, args, max_file_bytes)
        })
        .await
        .context("write_file worker failed")??;
        Ok(output.into())
    }
}

fn write_file(
    target: PathBuf,
    workspace: PathBuf,
    args: WriteFileArgs,
    limit: usize,
) -> Result<String> {
    let lock = mutation_lock(&target);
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
    let permissions = if existing {
        let metadata = fs::metadata(&target)?;
        ensure!(
            metadata.file_type().is_file(),
            "write_file supports regular files only"
        );
        let existing_bytes = fs::read(&target)?;
        previous = String::from_utf8(existing_bytes)
            .map_err(|_| anyhow::anyhow!("write_file supports UTF-8 text files only"))?;
        check_expected_digest(&target, args.expected_sha256.as_deref())?;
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
    atomic_persist(
        &target,
        updated.as_bytes(),
        permissions,
        matches!(args.mode, WriteMode::Create),
        &workspace,
        args.expected_sha256.as_deref(),
    )?;
    let operation = match args.mode {
        WriteMode::Overwrite => "overwrite",
        WriteMode::Create => "create",
        WriteMode::Append => "append",
    };
    Ok(mutation_report(
        operation,
        &target,
        &workspace,
        &previous,
        &updated,
        serde_json::json!({ "affected_bytes": args.content.len() }),
    ))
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
}
