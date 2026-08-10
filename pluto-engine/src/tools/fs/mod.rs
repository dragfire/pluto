//! Filesystem tools, and the machinery they share.
//!
//! One module per tool — [`read`], [`write`], [`edit`], [`list`] — over the common
//! guarantees that make a mutation safe: a per-path lock, a re-validation of
//! the target against the workspace immediately before the rename, and the
//! digest check that turns a stale edit into an error instead of a silent
//! overwrite. Those live here because the invariant is shared, not per-tool.

mod edit;
mod list;
mod read;
mod write;

pub use edit::EditFileTool;
pub use list::ListDirectoryTool;
pub use read::ReadFileTool;
pub use write::WriteFileTool;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::tools::diff;

/// The JSON result shared by `write_file` and `edit_file`: what changed, where,
/// and the unified diff of the change. The diff is the payload the CLI renders
/// as a colored diff block, and it is what lets the model confirm its own edit
/// landed where it meant it to without a follow-up `read_file`.
fn mutation_report(
    operation: &str,
    target: &Path,
    workspace: &Path,
    previous: &str,
    updated: &str,
    extra: serde_json::Value,
) -> String {
    let diff = diff::unified_diff(previous, updated);
    let path = target.strip_prefix(workspace).unwrap_or(target);
    let mut report = serde_json::json!({
        "operation": operation,
        "path": path.display().to_string(),
        "final_size": updated.len(),
        "sha256": sha256_bytes(updated.as_bytes()),
        "lines_added": diff.lines_added,
        "lines_removed": diff.lines_removed,
        "diff": diff.text,
        "diff_truncated": diff.truncated,
    });
    if let (Some(report), Some(extra)) = (report.as_object_mut(), extra.as_object()) {
        report.extend(
            extra
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    report.to_string()
}

fn atomic_persist(
    target: &Path,
    content: &[u8],
    permissions: Option<fs::Permissions>,
    create_new: bool,
    workspace: &Path,
    expected_sha256: Option<&str>,
) -> Result<()> {
    let parent = target.parent().context("target has no parent directory")?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(content)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.as_file().sync_all()?;
    revalidate_target(workspace, target)?;
    check_expected_digest(target, expected_sha256)?;
    if create_new {
        temporary.persist_noclobber(target)?;
    } else {
        temporary.persist(target)?;
    }
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn revalidate_target(workspace: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().context("target has no parent")?;
    let canonical_parent = fs::canonicalize(parent)
        .with_context(|| format!("unable to resolve target parent {}", parent.display()))?;
    ensure!(
        canonical_parent.starts_with(workspace),
        "target parent resolves outside workspace"
    );
    let expected = canonical_parent.join(target.file_name().context("target has no file name")?);
    if target.exists() {
        let canonical_target = fs::canonicalize(target)?;
        ensure!(
            canonical_target.starts_with(workspace),
            "target resolves outside workspace"
        );
        ensure!(
            canonical_target == expected,
            "target changed during operation"
        );
    }
    Ok(())
}

fn validate_digest(digest: Option<&str>) -> Result<()> {
    if let Some(digest) = digest {
        ensure!(
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "expected_sha256 must be 64 hexadecimal characters"
        );
    }
    Ok(())
}

fn check_expected_digest(path: &Path, expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected {
        let actual = sha256_file(path)?;
        ensure!(
            actual.eq_ignore_ascii_case(expected),
            "SHA-256 conflict: expected {expected}, found {actual}"
        );
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

type MutationMutex = Arc<Mutex<()>>;
static MUTATION_LOCKS: OnceLock<Mutex<HashMap<PathBuf, MutationMutex>>> = OnceLock::new();

fn mutation_lock(path: &Path) -> MutationMutex {
    let locks = MUTATION_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks.entry(path.to_path_buf()).or_default().clone()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tools::{ExecutionContext, ExecutionPolicy, Tool};
    use std::time::Duration;
    use tempfile::TempDir;

    /// Shared by every tool's test module: a workspace plus a policy whose
    /// output and file limits are set per test.
    pub(crate) fn context(output: usize, file: usize) -> (TempDir, ExecutionContext) {
        let root = TempDir::new().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(1), output, Vec::new())
            .unwrap()
            .with_max_file_bytes(file)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        (root, ctx)
    }

    pub(crate) async fn execute(
        tool: &dyn Tool,
        args: serde_json::Value,
        ctx: &ExecutionContext,
    ) -> Result<String> {
        Ok(tool
            .execute(
                &args.to_string(),
                ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .map(|output| output.content)?)
    }

    #[tokio::test]
    async fn mutations_report_a_workspace_relative_path_and_a_unified_diff() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("nested/file.txt");
        let created = execute(
            &WriteFileTool,
            serde_json::json!({
                "absolute_path": path, "content": "alpha\nbeta\n", "mode": "create"
            }),
            &ctx,
        )
        .await
        .unwrap();
        let created: serde_json::Value = serde_json::from_str(&created).unwrap();
        assert_eq!(created["path"], "nested/file.txt");
        assert_eq!(created["lines_added"], 2);
        assert_eq!(created["lines_removed"], 0);
        assert_eq!(created["diff_truncated"], false);
        assert!(created["diff"].as_str().unwrap().contains("+alpha"));

        let edited = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path, "old_text": "beta", "new_text": "gamma"
            }),
            &ctx,
        )
        .await
        .unwrap();
        let edited: serde_json::Value = serde_json::from_str(&edited).unwrap();
        assert_eq!(edited["operation"], "edit");
        assert_eq!(edited["replacement_count"], 1);
        assert_eq!(
            (
                edited["lines_added"].clone(),
                edited["lines_removed"].clone()
            ),
            (1.into(), 1.into())
        );
        let diff = edited["diff"].as_str().unwrap();
        assert!(diff.contains("-beta"), "{diff}");
        assert!(diff.contains("+gamma"), "{diff}");
        // Untouched lines appear as context, never as changes.
        assert!(diff.contains(" alpha"), "{diff}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_mutations_with_one_digest_cannot_both_succeed() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "base").unwrap();
        let digest = sha256_file(&path).unwrap();
        let args = |suffix: &str| {
            serde_json::json!({
                "absolute_path": path, "content": suffix, "mode": "append",
                "expected_sha256": digest
            })
            .to_string()
        };
        let first_args = args("-one");
        let second_args = args("-two");
        let (first, second) = tokio::join!(
            WriteFileTool.execute(&first_args, &ctx, crate::tools::ExecutionGrant::sandboxed()),
            WriteFileTool.execute(
                &second_args,
                &ctx,
                crate::tools::ExecutionGrant::sandboxed()
            )
        );
        assert_ne!(first.is_ok(), second.is_ok());
    }
}
