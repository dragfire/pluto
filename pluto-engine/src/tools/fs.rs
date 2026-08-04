use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool};

#[derive(Deserialize, JsonSchema)]
struct ReadFileArgs {
    absolute_path: String,
    start_line: Option<usize>,
    line_count: Option<usize>,
    #[serde(default)]
    include_line_numbers: bool,
    #[serde(default)]
    include_metadata: bool,
}

pub struct ReadFileTool;

impl Named for ReadFileTool {
    fn name(&self) -> &'static str {
        "read_file"
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn description(&self) -> &'static str {
        "Reads a regular UTF-8 file. Use start_line and line_count for bounded pagination."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(ReadFileArgs)).unwrap()
    }

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: ReadFileArgs = serde_json::from_str(raw_args)?;
        if let Some(start) = args.start_line {
            ensure!(start > 0, "start_line must be a positive one-based integer");
        }
        if let Some(count) = args.line_count {
            ensure!(count > 0, "line_count must be positive");
        }
        let target = ctx.resolve_existing(&args.absolute_path)?;
        let output_limit = ctx.policy().max_output_bytes();
        let file_limit = ctx.policy().max_file_bytes();
        tokio::task::spawn_blocking(move || read_file(target, args, output_limit, file_limit))
            .await
            .context("read_file worker failed")?
    }
}

#[derive(Serialize)]
struct ReadMetadata {
    sha256: String,
    total_lines: usize,
    returned_start_line: Option<usize>,
    returned_end_line: Option<usize>,
    truncated: bool,
    next_line: Option<usize>,
}

fn read_file(
    path: PathBuf,
    args: ReadFileArgs,
    output_limit: usize,
    file_limit: usize,
) -> Result<String> {
    let metadata = fs::metadata(&path)?;
    ensure!(
        metadata.file_type().is_file(),
        "read_file supports regular files only"
    );
    ensure!(
        metadata.len() <= file_limit as u64,
        "file exceeds maximum size of {file_limit} bytes"
    );
    let bytes =
        fs::read(&path).with_context(|| format!("Failed to read file {}", path.display()))?;
    let text = std::str::from_utf8(&bytes).context("read_file supports UTF-8 text files only")?;
    let advanced = args.start_line.is_some()
        || args.line_count.is_some()
        || args.include_line_numbers
        || args.include_metadata;
    if !advanced && bytes.len() <= output_limit {
        return Ok(text.to_owned());
    }

    let digest = sha256_file(&path)?;
    let lines: Vec<&str> = if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    };
    let total_lines = lines.len();
    let start = args.start_line.unwrap_or(1);
    ensure!(
        start <= total_lines.saturating_add(1),
        "start_line {start} exceeds file line count {total_lines}"
    );
    let requested_end = args.line_count.map_or(total_lines, |count| {
        start.saturating_add(count - 1).min(total_lines)
    });
    let mut rendered = String::new();
    let mut returned_end = None;
    for line_number in start..=requested_end {
        let line = lines[line_number - 1];
        let candidate = if args.include_line_numbers {
            format!("{line_number}: {line}")
        } else {
            line.to_owned()
        };
        let prospective_end = Some(line_number);
        let truncated = line_number < requested_end || requested_end < total_lines;
        let footer = metadata_footer(ReadMetadata {
            sha256: digest.clone(),
            total_lines,
            returned_start_line: prospective_end.map(|_| start),
            returned_end_line: prospective_end,
            truncated,
            next_line: truncated.then_some(line_number + 1),
        })?;
        if rendered.len() + candidate.len() + footer.len() > output_limit {
            if returned_end.is_none() {
                bail!(
                    "requested line {line_number} cannot fit within the {output_limit}-byte output limit"
                );
            }
            break;
        }
        rendered.push_str(&candidate);
        returned_end = prospective_end;
    }
    let truncated = if total_lines == 0 || start > total_lines {
        false
    } else {
        returned_end.is_none_or(|end| end < requested_end) || requested_end < total_lines
    };
    let footer = metadata_footer(ReadMetadata {
        sha256: digest,
        total_lines,
        returned_start_line: returned_end.map(|_| start),
        returned_end_line: returned_end,
        truncated,
        next_line: truncated.then(|| returned_end.map_or(start, |end| end + 1)),
    })?;
    ensure!(
        rendered.len() + footer.len() <= output_limit,
        "metadata cannot fit within output limit"
    );
    rendered.push_str(&footer);
    Ok(rendered)
}

fn metadata_footer(metadata: ReadMetadata) -> Result<String> {
    Ok(format!(
        "\n--- metadata ---\n{}",
        serde_json::to_string(&metadata)?
    ))
}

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

pub struct WriteFileTool;

impl Named for WriteFileTool {
    fn name(&self) -> &'static str {
        "write_file"
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn description(&self) -> &'static str {
        "Atomically creates, overwrites, or appends to a regular UTF-8 file."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(WriteFileArgs)).unwrap()
    }

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: WriteFileArgs = serde_json::from_str(raw_args)?;
        ensure!(
            !matches!(args.mode, WriteMode::Create) || args.expected_sha256.is_none(),
            "expected_sha256 is invalid with create mode"
        );
        validate_digest(args.expected_sha256.as_deref())?;
        let target = ctx.resolve_write_target(&args.absolute_path)?;
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        tokio::task::spawn_blocking(move || write_file(target, workspace, args, max_file_bytes))
            .await
            .context("write_file worker failed")?
    }
}

pub struct EditFileTool;

impl Named for EditFileTool {
    fn name(&self) -> &'static str {
        "edit_file"
    }
}

#[derive(Deserialize, JsonSchema)]
struct EditFileArgs {
    absolute_path: String,
    old_text: String,
    new_text: String,
    expected_sha256: Option<String>,
}

#[async_trait]
impl Tool for EditFileTool {
    fn description(&self) -> &'static str {
        "Atomically replaces exactly one occurrence of text in a regular UTF-8 file."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(EditFileArgs)).unwrap()
    }

    async fn execute(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: EditFileArgs = serde_json::from_str(raw_args)?;
        ensure!(!args.old_text.is_empty(), "old_text must not be empty");
        ensure!(
            args.old_text != args.new_text,
            "old_text and new_text must differ"
        );
        validate_digest(args.expected_sha256.as_deref())?;
        let target = ctx.resolve_existing(&args.absolute_path)?;
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        tokio::task::spawn_blocking(move || edit_file(target, workspace, args, max_file_bytes))
            .await
            .context("edit_file worker failed")?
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
    let mut final_content = Vec::new();
    let permissions = if existing {
        let metadata = fs::metadata(&target)?;
        ensure!(
            metadata.file_type().is_file(),
            "write_file supports regular files only"
        );
        let existing_bytes = fs::read(&target)?;
        ensure!(
            std::str::from_utf8(&existing_bytes).is_ok(),
            "write_file supports UTF-8 text files only"
        );
        check_expected_digest(&target, args.expected_sha256.as_deref())?;
        if matches!(args.mode, WriteMode::Append) {
            final_content.extend_from_slice(&existing_bytes);
        }
        Some(metadata.permissions())
    } else {
        ensure!(
            args.expected_sha256.is_none(),
            "expected_sha256 requires an existing file"
        );
        None
    };
    final_content.extend_from_slice(args.content.as_bytes());
    ensure!(
        final_content.len() <= limit,
        "final file exceeds maximum size of {limit} bytes"
    );
    atomic_persist(
        &target,
        &final_content,
        permissions,
        matches!(args.mode, WriteMode::Create),
        &workspace,
        args.expected_sha256.as_deref(),
    )?;
    let digest = sha256_bytes(&final_content);
    let operation = match args.mode {
        WriteMode::Overwrite => "overwrite",
        WriteMode::Create => "create",
        WriteMode::Append => "append",
    };
    Ok(serde_json::json!({
        "operation": operation,
        "affected_bytes": args.content.len(),
        "final_size": final_content.len(),
        "sha256": digest
    })
    .to_string())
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
    Ok(serde_json::json!({
        "replacement_count": 1,
        "final_size": output.len(),
        "sha256": sha256_bytes(output.as_bytes())
    })
    .to_string())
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
mod tests {
    use super::*;
    use crate::tools::ExecutionPolicy;
    use std::time::Duration;
    use tempfile::TempDir;

    fn context(output: usize, file: usize) -> (TempDir, ExecutionContext) {
        let root = TempDir::new().unwrap();
        let policy = ExecutionPolicy::new(Duration::from_secs(1), output, Vec::new())
            .unwrap()
            .with_max_file_bytes(file)
            .unwrap();
        let ctx = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        (root, ctx)
    }

    async fn execute(
        tool: &dyn Tool,
        args: serde_json::Value,
        ctx: &ExecutionContext,
    ) -> Result<String> {
        tool.execute(&args.to_string(), ctx).await
    }

    #[tokio::test]
    async fn legacy_read_is_exact_and_advanced_read_is_paginated() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let exact = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path}),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(exact, "one\ntwo\nthree\n");
        let page = execute(
            &ReadFileTool,
            serde_json::json!({
                "absolute_path": path, "start_line": 2, "line_count": 1,
                "include_line_numbers": true
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(page.starts_with("2: two\n"));
        assert!(page.contains("\"next_line\":3"));
    }

    #[tokio::test]
    async fn read_rejects_binary_and_an_unfit_complete_line() {
        let (root, ctx) = context(256, 1024);
        let binary = root.path().join("binary");
        fs::write(&binary, [0xff]).unwrap();
        assert!(
            execute(
                &ReadFileTool,
                serde_json::json!({"absolute_path": binary}),
                &ctx
            )
            .await
            .is_err()
        );
        let long = root.path().join("long");
        fs::write(&long, "x".repeat(300)).unwrap();
        let error = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": long}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("cannot fit"));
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
            WriteFileTool.execute(&first_args, &ctx),
            WriteFileTool.execute(&second_args, &ctx)
        );
        assert_ne!(first.is_ok(), second.is_ok());
    }
}
