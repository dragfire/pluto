//! `edit_file`: atomic one-or-more single-occurrence replacements.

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
#[serde(deny_unknown_fields)]
struct EditFileArgs {
    /// Path to edit. Absolute, or relative to the workspace root.
    absolute_path: String,
    /// One or more disjoint replacements. Every `old_text` is matched exactly
    /// once against the original file; edits cannot depend on or overlap one another.
    #[schemars(length(min = 1))]
    edits: Vec<TextEdit>,
    expected_sha256: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TextEdit {
    /// Non-empty text that must occur exactly once in the original file.
    old_text: String,
    /// Replacement text. It must differ from `old_text`.
    new_text: String,
}

#[async_trait]
impl Tool for EditFileTool {
    fn description(&self) -> &'static str {
        "Atomically applies one or more disjoint text replacements to a regular UTF-8 file. \
         Pass edits as a non-empty array; each old_text must occur exactly once in the original \
         file and edits must not overlap. Returns one unified diff."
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
        validate_edits(&args)?;
        validate_digest(args.expected_sha256.as_deref())?;
        let target = ctx.resolve_existing(&args.absolute_path)?;
        let was_read = ctx.previous_read(&target).is_some();
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        let output = tokio::task::spawn_blocking(move || {
            edit_file(target, workspace, args, max_file_bytes, was_read)
        })
        .await
        .context("edit_file worker failed")??;
        Ok(output.into())
    }
}

fn validate_edits(args: &EditFileArgs) -> crate::tools::Result<()> {
    if args.edits.is_empty() {
        return Err(anyhow::anyhow!("edits must not be empty").into());
    }
    Ok(())
}

fn edit_file(
    target: PathBuf,
    workspace: PathBuf,
    args: EditFileArgs,
    limit: usize,
    was_read: bool,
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
    let mut diagnostics = Vec::new();
    let mut resolved = Vec::with_capacity(args.edits.len());
    for (index, edit) in args.edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            diagnostics.push(format!("edits[{index}]: old_text must not be empty"));
            continue;
        }
        if edit.old_text == edit.new_text {
            diagnostics.push(format!("edits[{index}]: old_text and new_text must differ"));
            continue;
        }
        let mut matches = text.match_indices(&edit.old_text);
        let Some((start, _)) = matches.next() else {
            let context = if was_read {
                "The file was read this session; it may have changed since, or the text does not match exactly."
            } else {
                "The file has not been read this session; call read_file before retrying."
            };
            diagnostics.push(format!(
                "edits[{index}]: old_text not found in {}. {context}",
                target.display()
            ));
            continue;
        };
        let additional_matches = matches.count();
        if additional_matches != 0 {
            diagnostics.push(format!(
                "edits[{index}]: old_text occurs {} times",
                additional_matches + 1
            ));
            continue;
        }
        resolved.push((start, start + edit.old_text.len(), &edit.new_text, index));
    }
    resolved.sort_unstable_by_key(|(start, _, _, _)| *start);
    for pair in resolved.windows(2) {
        if pair[0].1 > pair[1].0 {
            diagnostics.push(format!(
                "edits[{}] and edits[{}] overlap",
                pair[0].3, pair[1].3
            ));
        }
    }
    if !diagnostics.is_empty() {
        anyhow::bail!(diagnostics.join("\n"));
    }
    // Only disjoint spans reach this point, so their removed bytes cannot sum
    // past the original file length. Computing capacity earlier lets overlaps
    // masquerade as arithmetic underflow and suppresses their diagnostics.
    let final_size = resolved
        .iter()
        .try_fold(text.len(), |size, (start, end, replacement, _)| {
            size.checked_sub(end - start)
                .and_then(|size| size.checked_add(replacement.len()))
        });
    let final_size = final_size.context("final file size overflow")?;
    let replacement_count = resolved.len();
    let mut output = String::with_capacity(final_size);
    let mut cursor = 0;
    for (start, end, replacement, _) in resolved {
        output.push_str(&text[cursor..start]);
        output.push_str(replacement);
        cursor = end;
    }
    output.push_str(&text[cursor..]);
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
        serde_json::json!({ "replacement_count": replacement_count }),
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
                "absolute_path": path,
                "edits": [{ "old_text": "middle", "new_text": "center" }],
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
                        "absolute_path": path,
                        "edits": [{ "old_text": old, "new_text": new }]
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
                    "absolute_path": path,
                    "edits": [{ "old_text": "twice", "new_text": "once" }]
                }),
                &ctx
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn edit_applies_multiple_disjoint_hunks_atomically() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\nkeep\nbeta\nkeep\ngamma\n").unwrap();

        let report = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "gamma", "new_text": "GAMMA" },
                    { "old_text": "alpha", "new_text": "ALPHA" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap();
        let report: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(report["replacement_count"], 2);
        assert!(report["diff"].as_str().unwrap().contains("-alpha"));
        assert!(report["diff"].as_str().unwrap().contains("+GAMMA"));

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "ALPHA\nkeep\nbeta\nkeep\nGAMMA\n"
        );

        let before_failed_edit = fs::read_to_string(&path).unwrap();
        assert!(
            execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [
                        { "old_text": "beta", "new_text": "BETA" },
                        { "old_text": "missing", "new_text": "MISSING" }
                    ]
                }),
                &ctx,
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before_failed_edit);
    }

    #[tokio::test]
    async fn edit_collects_structural_resolution_and_overlap_diagnostics() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "abcdef repeat repeat").unwrap();
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "", "new_text": "empty" },
                    { "old_text": "abc", "new_text": "ABC" },
                    { "old_text": "bc", "new_text": "BC" },
                    { "old_text": "missing", "new_text": "present" },
                    { "old_text": "repeat", "new_text": "once" },
                    { "old_text": "def", "new_text": "DEF" },
                    { "old_text": "def", "new_text": "different" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        for expected in [
            "edits[0]: old_text must not be empty",
            "edits[1] and edits[2] overlap",
            "edits[3]: old_text not found",
            "edits[4]: old_text occurs 2 times",
            "edits[5] and edits[6] overlap",
            "call read_file before retrying",
        ] {
            assert!(
                error.contains(expected),
                "missing {expected:?} in {error:?}"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn shrinking_overlaps_report_the_overlap_instead_of_size_overflow() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "abab").unwrap();
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "aba", "new_text": "X" },
                    { "old_text": "bab", "new_text": "Y" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits[0] and edits[1] overlap"), "{error}");
        assert!(!error.contains("size overflow"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn zero_match_diagnostic_uses_read_ledger_without_gating_valid_edits() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "known text").unwrap();

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "known", "new_text": "KNOWN" }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        crate::tools::fs::tests::execute(
            &crate::tools::fs::ReadFileTool,
            serde_json::json!({ "absolute_path": path }),
            &ctx,
        )
        .await
        .unwrap();
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "absent", "new_text": "present" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("The file was read this session"), "{error}");
        assert!(!error.contains("call read_file"), "{error}");
    }

    #[test]
    fn edit_schema_requires_a_non_empty_edits_array() {
        let schema = EditFileTool.schema();
        assert_eq!(schema["properties"]["edits"]["minItems"], 1);
        assert_eq!(schema["additionalProperties"], false);
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "edits")
        );
    }

    #[tokio::test]
    async fn legacy_single_edit_shape_is_rejected() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "old").unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "old_text": "old",
                "new_text": "new"
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("unknown field"), "{error}");
        assert_eq!(fs::read_to_string(path).unwrap(), "old");
    }

    #[tokio::test]
    async fn oversized_multi_edit_leaves_the_file_unchanged() {
        let (root, ctx) = context(1024, 8);
        let path = root.path().join("file");
        fs::write(&path, "a b").unwrap();
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "a", "new_text": "12345" },
                    { "old_text": "b", "new_text": "67890" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("maximum size of 8 bytes"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
