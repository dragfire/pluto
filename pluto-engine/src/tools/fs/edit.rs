//! `edit_file`: atomic single-occurrence replacement.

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

#[derive(Debug)]
pub struct EditFileTool;

impl Named for EditFileTool {
    fn name(&self) -> &'static str {
        "edit_file"
    }
}

#[derive(Deserialize, JsonSchema)]
struct EditFileArgs {
    /// Path to edit. Absolute, or relative to the workspace root.
    absolute_path: String,
    old_text: String,
    new_text: String,
    expected_sha256: Option<String>,
}

#[async_trait]
impl Tool for EditFileTool {
    fn description(&self) -> &'static str {
        "Atomically replaces exactly one occurrence of text in a regular UTF-8 file. \
         Returns a unified diff of the change."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(EditFileArgs)).unwrap()
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: EditFileArgs = serde_json::from_str(raw_args)?;
        if args.old_text.is_empty() {
            return Err(anyhow::anyhow!("old_text must not be empty").into());
        }
        if args.old_text == args.new_text {
            return Err(anyhow::anyhow!("old_text and new_text must differ").into());
        }
        validate_digest(args.expected_sha256.as_deref())?;
        let target = ctx.resolve_existing(&args.absolute_path)?;
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        let output =
            tokio::task::spawn_blocking(move || edit_file(target, workspace, args, max_file_bytes))
                .await
                .context("edit_file worker failed")??;
        Ok(output.into())
    }
}

fn edit_file(
    target: PathBuf,
    workspace: PathBuf,
    args: EditFileArgs,
    limit: usize,
) -> Result<String> {
    let lock = mutation_lock(&target);
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("mutation lock poisoned"))?;
    revalidate_target(&workspace, &target)?;
    let metadata = fs::metadata(&target)?;
    ensure!(
        metadata.file_type().is_file(),
        "edit_file supports regular files only"
    );
    check_expected_digest(&target, args.expected_sha256.as_deref())?;
    let bytes = fs::read(&target)?;
    let text = std::str::from_utf8(&bytes).context("edit_file supports UTF-8 text files only")?;
    let mut matches = text.match_indices(&args.old_text);
    let (index, _) = matches.next().context("old_text was not found")?;
    ensure!(matches.next().is_none(), "old_text occurs more than once");
    let mut output = String::with_capacity(text.len() - args.old_text.len() + args.new_text.len());
    output.push_str(&text[..index]);
    output.push_str(&args.new_text);
    output.push_str(&text[index + args.old_text.len()..]);
    ensure!(
        output.len() <= limit,
        "final file exceeds maximum size of {limit} bytes"
    );
    atomic_persist(
        &target,
        output.as_bytes(),
        Some(metadata.permissions()),
        false,
        &workspace,
        args.expected_sha256.as_deref(),
    )?;
    Ok(mutation_report(
        "edit",
        &target,
        &workspace,
        text,
        &output,
        serde_json::json!({ "replacement_count": 1 }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::sha256_file;
    use crate::tools::fs::tests::{context, execute};

    #[tokio::test]
    async fn edit_requires_one_distinct_match_and_is_guarded() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "before middle after").unwrap();
        let digest = sha256_file(&path).unwrap();
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path, "old_text": "middle", "new_text": "center",
                "expected_sha256": digest
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "before center after");
        for (old, new) in [("missing", "x"), ("before", "before")] {
            assert!(
                execute(
                    &EditFileTool,
                    serde_json::json!({
                        "absolute_path": path, "old_text": old, "new_text": new
                    }),
                    &ctx
                )
                .await
                .is_err()
            );
        }
        fs::write(&path, "twice twice").unwrap();
        assert!(
            execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path, "old_text": "twice", "new_text": "once"
                }),
                &ctx
            )
            .await
            .is_err()
        );
    }
}
