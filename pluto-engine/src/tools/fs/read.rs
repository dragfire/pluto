//! `read_file`: a streaming, windowed read.
//!
//! The read walks the file a line at a time and holds only the requested
//! window, so its cost tracks what was asked for rather than the file's size.
//! See [`read_file`] for how the scan decides when it can stop.

use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::registry::Named;
use crate::tools::external::{PathAccess, PathArgument, external_requirement};
use crate::tools::reach::ReadTarget;
use crate::tools::{
    ExecutionContext, ExecutionRequirement, Tool, ToolOutput, ToolResultMetadata, schema_json,
};

/// Advertised in snake_case only. The aliases exist because a model that has
/// seen camelCase tool schemas elsewhere reaches for them, and an
/// `#[serde(default)]` field silently ignoring `startLine` is worse than either
/// accepting it or refusing it — the read succeeds and returns the wrong
/// window. `deny_unknown_fields` makes anything outside this list loud.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadFileArgs {
    /// Path to read. Absolute, or relative to the workspace root — relative is
    /// usually what you want, since the root is given in the system prompt.
    #[serde(alias = "absolutePath")]
    absolute_path: String,
    /// First line to return, one-based and inclusive. Omit to start at line 1.
    #[serde(alias = "startLine")]
    start_line: Option<usize>,
    /// Last line to return, one-based and inclusive. Omit to read to the end of
    /// the file; values past the end are clamped rather than rejected.
    #[serde(alias = "endLine")]
    end_line: Option<usize>,
    /// Prefix each returned line with its one-based number.
    #[serde(default)]
    #[serde(alias = "includeLineNumbers")]
    include_line_numbers: bool,
    /// Append metadata. `include_metadata: true` scans ranged reads to EOF and
    /// records a revision; large scans can exceed the scan limit.
    #[serde(default)]
    #[serde(alias = "includeMetadata")]
    include_metadata: bool,
    /// Accepted for compatibility. This argument has no effect and is omitted
    /// from the tool schema.
    #[serde(default, rename = "force")]
    #[schemars(skip)]
    _force: bool,
}

impl ReadFileArgs {
    fn parse(raw_args: &str) -> crate::tools::Result<Self> {
        let args: Self = serde_json::from_str(raw_args)?;
        if let Some(start) = args.start_line
            && start == 0
        {
            return Err(anyhow::anyhow!("start_line must be a positive one-based integer").into());
        }
        if let Some(end) = args.end_line {
            if end == 0 {
                return Err(
                    anyhow::anyhow!("end_line must be a positive one-based integer").into(),
                );
            }
            if end < args.start_line.unwrap_or(1) {
                return Err(anyhow::anyhow!("end_line must not precede start_line").into());
            }
        }
        Ok(args)
    }
}

#[derive(Debug)]
pub struct ReadFileTool;

impl Named for ReadFileTool {
    fn name(&self) -> &'static str {
        "read_file"
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn description(&self) -> &'static str {
        "Reads a regular UTF-8 file. Call with only absolute_path to read the whole file; \
         an oversized read returns a prefix plus a next_line cursor to resume from. A \
         single line longer than the configured scan limit is refused rather than \
         truncated — generated or minified files may need a different tool. \
         Read whole when you need the whole file — one you are about to overwrite, or one \
         small enough to hold in view. When you want \
         one definition or one region of a large file, search_files for it first and then \
         read a range around the hit: one extra call costs far less than the file. Do not \
         use bash with cat, sed, head, or tail to read workspace files: those reads do not \
         allow a later write_file overwrite and resend bytes without this \
         tool's bounded, UTF-8-aware contract. Do not paginate through a file you could \
         read in one call."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<ReadFileArgs>()
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        external_requirement(ctx, || {
            let args = ReadFileArgs::parse(raw_args)?;
            let path = (PathArgument::Named("absolute_path"), args.absolute_path);
            Ok((PathAccess::ReadFile, vec![path]))
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args = ReadFileArgs::parse(raw_args)?;
        let target = Arc::new(grant.into_file_authority().read_target(
            ctx,
            PathArgument::Named("absolute_path"),
            &args.absolute_path,
        )?);
        let output_limit = ctx.policy().max_output_bytes();
        let file_limit = ctx.policy().max_file_bytes();
        let opened = Arc::clone(&target);
        let outcome =
            tokio::task::spawn_blocking(move || read_file(&opened, args, output_limit, file_limit))
                .await
                .context("read_file worker failed")??;

        let path = target.as_path();
        let touched = |shown_whole| target.touched(shown_whole);
        let shown_whole = outcome.shown_whole;
        // Only scans that reach EOF establish a revision. A window that stops
        // early still returns its content but does not create a record.
        let Some(revision) = outcome.revision else {
            return Ok(ToolOutput {
                files: touched(shown_whole),
                ..outcome.rendered.into()
            });
        };
        let metadata = Some(ToolResultMetadata::single(path.display().to_string()));
        ctx.record_known_bytes(path, revision);
        Ok(ToolOutput {
            content: outcome.rendered,
            metadata,
            files: touched(shown_whole),
        })
    }
}

/// The read's output, scan result, and whole-content attachment state.
struct ReadOutcome {
    rendered: String,
    revision: Option<String>,
    shown_whole: bool,
}

/// The read's metadata footer.
///
/// `sha256` and `total_lines` are whole-file facts, so they are present only
/// when the scan actually reached the end of the file — which a plain read
/// does, and which `include_metadata` forces. A ranged read of a large file
/// stops as soon as its window is settled and reports the rest without them,
/// rather than paying a full scan to fill in fields nobody asked for.
#[derive(Serialize)]
struct ReadMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_lines: Option<usize>,
    returned_start_line: Option<usize>,
    returned_end_line: Option<usize>,
    truncated: bool,
    next_line: Option<usize>,
}

/// Reads a window of `target`, walking no more of the file than it has to.
///
/// `scan_limit` bounds *bytes walked*, not file size: a streaming read holds
/// only its window, so a file of any size can be read from as long as the
/// window settles within the limit. The two paths that must walk further —
/// whole-file metadata, and a `start_line` sitting past the limit — are the
/// ones it refuses, each with the reason.
fn read_file(
    target: &ReadTarget,
    args: ReadFileArgs,
    output_limit: usize,
    scan_limit: usize,
) -> Result<ReadOutcome> {
    let (file, metadata) = target
        .open()?
        .context("read_file supports regular files only")?;
    let start = args.start_line.unwrap_or(1);
    // Unbounded when `end_line` is absent; the scan stops at end-of-file. No
    // clamp to `total_lines` is possible here — that is not known until the
    // file has been walked, which is the cost this streaming read avoids.
    let requested_end = args.end_line.unwrap_or(usize::MAX);
    // Reserved once, before the scan, so the footer's decimal widths are bounded
    // rather than known: a file of N bytes holds at most N lines.
    let file_bytes = usize::try_from(metadata.len()).with_context(|| {
        format!(
            "File {} exceeds the addressable size",
            target.as_path().display()
        )
    })?;
    let reserve = footer_reserve(file_bytes, start)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut raw = Vec::new();
    let mut rendered = String::new();
    let mut returned_end: Option<usize> = None;
    let mut total_lines = 0usize;
    let mut budget_exhausted = false;
    let mut window_settled = false;
    let mut reached_eof = false;
    let mut scanned = 0usize;

    loop {
        raw.clear();
        // Bounded by what is left of the scan budget rather than by the line:
        // `read_until` on a 64 MiB file with no newline allocates 64 MiB
        // before the limit below is consulted, which is the limit failing to
        // limit anything. One byte past the budget is enough to know the line
        // overruns it.
        let cap = scan_limit as u64 + 1;
        if (&mut reader).take(cap).read_until(b'\n', &mut raw)? == 0 {
            reached_eof = true;
            break;
        }
        // A line exists past the requested window, so the read is genuinely
        // truncated. Unless whole-file metadata was asked for there is nothing
        // further to learn, and the rest of the file is never touched. Reading
        // this one extra line is what distinguishes "there is more" from "the
        // window happened to end exactly at EOF".
        if window_settled && !args.include_metadata {
            break;
        }
        // Past that break the scan is committed to continuing, so overrunning
        // the limit here means it cannot stop on its own: either whole-file
        // metadata was asked for, or `start_line` sits beyond a bounded scan.
        scanned += raw.len();
        if scanned > scan_limit {
            ensure!(
                !args.include_metadata,
                "whole-file metadata requires walking the entire file, which exceeds \
                 the {scan_limit}-byte scan limit; omit include_metadata to read a \
                 bounded window"
            );
            // A line that does not end within the budget is a different
            // failure from a window that starts past it, and "start_line 1
            // lies beyond the first N bytes" is nonsense for the first line.
            if raw.len() > scan_limit {
                bail!(
                    "line {} of the file is longer than the {scan_limit}-byte scan limit; \
                     read_file cannot return a line it cannot bound",
                    total_lines + 1
                );
            }
            bail!("start_line {start} lies beyond the first {scan_limit} bytes of the file");
        }
        hasher.update(&raw);
        total_lines += 1;
        let line_number = total_lines;
        if line_number >= start && line_number <= requested_end && !budget_exhausted {
            // Only returned lines are decoded. A stray byte deep in an
            // otherwise-readable file does not fail a read that never reaches
            // it, and the offending line is named when one does.
            let line = std::str::from_utf8(&raw).with_context(|| {
                format!("line {line_number} is not valid UTF-8; read_file supports UTF-8 text files only")
            })?;
            let numbered;
            let candidate = if args.include_line_numbers {
                numbered = format!("{line_number}: {line}");
                numbered.as_str()
            } else {
                line
            };
            if rendered.len() + candidate.len() + reserve > output_limit {
                ensure!(
                    returned_end.is_some(),
                    "requested line {line_number} cannot fit within the {output_limit}-byte output limit"
                );
                budget_exhausted = true;
            } else {
                rendered.push_str(candidate);
                returned_end = Some(line_number);
            }
        }
        window_settled = budget_exhausted || line_number >= requested_end;
    }

    // Only meaningful once the file has been walked; an early stop implies the
    // start line was reached, or nothing would have been accumulated.
    ensure!(
        !reached_eof || start <= total_lines.saturating_add(1),
        "start_line {start} exceeds file line count {total_lines}"
    );
    let truncated = if !reached_eof {
        true
    } else if total_lines == 0 || start > total_lines {
        false
    } else {
        // `end_line` past the end clamps: overshooting a range is harmless,
        // unlike a `start_line` past the end, which is a mistake worth
        // reporting above.
        let effective_end = requested_end.min(total_lines);
        returned_end.is_none_or(|end| end < effective_end) || effective_end < total_lines
    };
    // Hashed from the bytes as they streamed past, never re-read from disk: a
    // second read could observe a concurrent write (reads take no
    // `mutation_lock`, and tool calls run concurrently) and yield a digest
    // guarding a file state the model never saw. It covers the whole file, not
    // the returned window, because that is what `expected_sha256` checks
    // against — hence only when the scan reached the end.
    let sha256 = reached_eof.then(|| format!("{:x}", hasher.finalize()));
    let revision = sha256.clone();
    let shown_whole = args.start_line.is_none() && args.end_line.is_none() && !truncated;
    // Emitted when asked for, and unconditionally when the read was truncated:
    // a partial read that looked complete would be indistinguishable from the
    // whole file, so `truncated` overrides the caller's preference upward.
    if !args.include_metadata && !truncated {
        return Ok(ReadOutcome {
            rendered,
            revision,
            shown_whole,
        });
    }
    let footer = metadata_footer(ReadMetadata {
        sha256,
        total_lines: reached_eof.then_some(total_lines),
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
    Ok(ReadOutcome {
        rendered,
        revision,
        shown_whole,
    })
}

fn metadata_footer(metadata: ReadMetadata) -> Result<String> {
    Ok(format!(
        "\n--- metadata ---\n{}",
        serde_json::to_string(&metadata)?
    ))
}

/// Bytes to hold back from the output budget for the metadata footer.
///
/// Sized with every field present (omitted ones only shorten it), a full-width
/// placeholder digest, and `max_lines` as an upper bound on the line numbers —
/// which, plus [`FOOTER_SLACK`], bounds every footer this read can emit.
fn footer_reserve(max_lines: usize, start: usize) -> Result<usize> {
    let widest = metadata_footer(ReadMetadata {
        sha256: Some("0".repeat(64)),
        total_lines: Some(max_lines),
        returned_start_line: Some(start),
        returned_end_line: Some(max_lines),
        truncated: false,
        next_line: Some(max_lines + 1),
    })?;
    Ok(widest.len() + FOOTER_SLACK)
}

/// Headroom over [`footer_reserve`]'s estimate. An absent `Option` serializes
/// as `null` (four bytes), which can outgrow the one- to three-digit number it
/// replaces; `truncated: true` is likewise shorter than the `false` reserved.
const FOOTER_SLACK: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::EditFileTool;
    use crate::tools::fs::tests::{context, execute};
    use crate::tools::fs::{sha256_bytes, sha256_file};
    use std::fs;

    fn ledger_digest(
        ctx: &crate::tools::ExecutionContext,
        path: &std::path::Path,
    ) -> Option<String> {
        let canonical = ctx.canonicalize_for_ledger_lookup(path.to_str()?)?;
        ctx.previous_read(&canonical).map(|record| record.digest)
    }

    #[test]
    fn description_routes_workspace_reads_through_ledger_tools() {
        let description = ReadFileTool.description();

        assert!(description.contains("Do not use bash with cat, sed, head, or tail"));
        assert!(description.contains("search_files"));
        assert!(description.contains("write_file overwrite"));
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
                "absolute_path": path, "start_line": 2, "end_line": 2,
                "include_line_numbers": true
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(page.starts_with("2: two\n"));
        assert!(page.contains("\"next_line\":3"));
    }

    /// Re-reading a known revision returns the current content again.
    #[tokio::test]
    async fn an_unchanged_file_is_resent() {
        let (root, ctx) = context(64 * 1024, 64 * 1024);
        let path = root.path().join("text.rs");
        // A multi-line file distinguishes full content from a short notice.
        let body: String = (0..500)
            .map(|index| format!("let x{index} = {index};\n"))
            .collect();
        fs::write(&path, &body).unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        let first = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(first, body);

        let second = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(second, first);
    }

    /// The ledger keys on content, not on the path having been seen. A file the
    /// model edited is exactly the file it must be allowed to read again.
    #[tokio::test]
    async fn a_changed_file_is_read_again() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        fs::write(&path, "one\ntwo\nthree\n").unwrap();

        let after = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(after, "one\ntwo\nthree\n");

        // The new content is returned on every read.
        let again = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(again, "one\ntwo\nthree\n");
    }

    /// Forgetting a read removes overwrite evidence; reads still return content.
    #[tokio::test]
    async fn forgetting_a_read_makes_the_next_one_return_content() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(
            read(serde_json::json!({"absolute_path": path}))
                .await
                .unwrap(),
            "one\ntwo\n"
        );

        ctx.forget_read(path.to_str().unwrap());

        let after = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(after, "one\ntwo\n");
    }

    /// `force` remains accepted for compatibility, but is not advertised.
    #[tokio::test]
    async fn force_is_accepted_and_omitted_from_the_schema() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        let forced = read(serde_json::json!({"absolute_path": path, "force": true}))
            .await
            .unwrap();
        assert_eq!(forced, "one\ntwo\n");
        assert!(
            ReadFileTool.schema()["properties"].get("force").is_none(),
            "force must not be advertised: {}",
            ReadFileTool.schema()
        );
    }

    /// A ranged read that stops early does not record a whole-file revision.
    #[tokio::test]
    async fn a_ranged_read_bypasses_the_ledger() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        let window = read(serde_json::json!({
            "absolute_path": path, "start_line": 1, "end_line": 2
        }))
        .await
        .unwrap();
        assert!(window.starts_with("one\ntwo\n"), "{window}");
        assert!(ledger_digest(&ctx, &path).is_none());

        // The whole read records the file after returning its content.
        let whole = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(whole, "one\ntwo\nthree\n");

        // A ranged read still returns just its requested region.
        let again = read(serde_json::json!({
            "absolute_path": path, "start_line": 1, "end_line": 2
        }))
        .await
        .unwrap();
        assert!(again.starts_with("one\ntwo\n"), "{again}");
    }

    /// A truncated read does not reach EOF and therefore does not record a revision.
    #[tokio::test]
    async fn a_truncated_read_is_not_recorded() {
        // An output budget far below the file size forces truncation; 256 is
        // the smallest the policy accepts.
        let (root, ctx) = context(256, 8192);
        let path = root.path().join("big.txt");
        let body: String = (0..200).map(|index| format!("line {index}\n")).collect();
        fs::write(&path, &body).unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        let first = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert!(first.contains("next_line"), "the read was not truncated");
        assert!(ledger_digest(&ctx, &path).is_none());

        let second = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert!(
            second.contains("line 0") && !second.contains("unchanged"),
            "truncated content was not returned: {second}"
        );
    }

    /// Partial reads need no ledger guidance because edits do not consult it.
    #[tokio::test]
    async fn a_truncated_read_has_no_obsolete_edit_advisory() {
        let (root, ctx) = context(4096, 65536);
        let path = root.path().join("big.txt");
        let body: String = (0..2000).map(|index| format!("line {index}\n")).collect();
        fs::write(&path, &body).unwrap();

        let rendered = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path}),
            &ctx,
        )
        .await
        .unwrap();

        assert!(rendered.contains("next_line"), "the read was not truncated");
        assert!(!rendered.contains("edit_file will refuse"), "{rendered}");
        assert!(rendered.len() <= 4096, "read overran the output limit");
    }

    /// A tiny output budget still returns a useful partial read.
    #[tokio::test]
    async fn a_tiny_budget_returns_a_truncated_read() {
        let (root, ctx) = context(256, 8192);
        let path = root.path().join("big.txt");
        let body: String = (0..200).map(|index| format!("line {index}\n")).collect();
        fs::write(&path, &body).unwrap();

        let rendered = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path}),
            &ctx,
        )
        .await
        .unwrap();

        assert!(rendered.contains("next_line"), "{rendered}");
        assert!(rendered.len() <= 256, "{rendered}");
    }

    #[tokio::test]
    async fn end_line_is_inclusive_clamped_and_ordered() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        // Inclusive on both ends: 2..=3 is two lines, not one or three.
        let range = read(serde_json::json!({
            "absolute_path": path, "start_line": 2, "end_line": 3
        }))
        .await
        .unwrap();
        assert!(range.starts_with("two\nthree\n"), "{range}");

        // Reaching the end is not truncation, so no footer is forced.
        let tail = read(serde_json::json!({
            "absolute_path": path, "start_line": 3, "end_line": 99
        }))
        .await
        .unwrap();
        assert_eq!(tail, "three\nfour\n");

        // A window landing exactly on the last line is also not truncation.
        // The streaming read only learns this by trying to read one more line,
        // so this is the case an off-by-one would silently get wrong.
        let exact = read(serde_json::json!({
            "absolute_path": path, "start_line": 3, "end_line": 4
        }))
        .await
        .unwrap();
        assert_eq!(exact, "three\nfour\n");

        assert!(
            read(serde_json::json!({
                "absolute_path": path, "start_line": 3, "end_line": 2
            }))
            .await
            .unwrap_err()
            .to_string()
            .contains("end_line must not precede start_line")
        );
    }

    #[tokio::test]
    async fn metadata_is_opt_in_but_truncation_always_reports_itself() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        // A complete bounded read stays clean unless metadata is requested.
        let bare = read(serde_json::json!({"absolute_path": path, "start_line": 1}))
            .await
            .unwrap();
        assert_eq!(bare, "one\ntwo\nthree\n");

        // `include_metadata` forces the footer onto a read that would be exact,
        // which is how a caller obtains a digest to guard a later edit with.
        let asked = read(serde_json::json!({
            "absolute_path": path, "include_metadata": true
        }))
        .await
        .unwrap();
        assert!(asked.contains("--- metadata ---"), "{asked}");
        assert!(
            asked.contains(&format!("\"sha256\":\"{}\"", sha256_file(&path).unwrap())),
            "{asked}"
        );
        assert!(asked.contains("\"truncated\":false"), "{asked}");

        // A partial read reports itself even when metadata was declined.
        let partial = read(serde_json::json!({
            "absolute_path": path, "end_line": 1, "include_metadata": false
        }))
        .await
        .unwrap();
        assert!(partial.contains("\"next_line\":2"), "{partial}");
    }

    #[tokio::test]
    async fn read_digest_guards_the_whole_file_and_round_trips_into_an_edit() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("text.txt");
        fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let output = execute(
            &ReadFileTool,
            serde_json::json!({
                "absolute_path": path, "start_line": 2, "end_line": 2,
                "include_metadata": true
            }),
            &ctx,
        )
        .await
        .unwrap();
        let (body, footer) = output.split_once("\n--- metadata ---\n").unwrap();
        assert_eq!(body, "beta\n");
        let metadata: serde_json::Value = serde_json::from_str(footer).unwrap();
        let digest = metadata["sha256"].as_str().unwrap().to_owned();

        // The digest covers the whole file, not the returned window — that is
        // what `expected_sha256` is checked against.
        assert_ne!(digest, sha256_bytes(body.as_bytes()));
        assert_eq!(digest, sha256_file(&path).unwrap());

        // And it is accepted as the guard for the edit it exists to enable.
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "beta", "new_text": "BETA" }],
                "expected_sha256": digest
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\nBETA\ngamma\n");
    }

    #[tokio::test]
    async fn a_ranged_read_stops_at_its_window_instead_of_walking_the_file() {
        let (root, ctx) = context(1024, 1024 * 1024);
        let path = root.path().join("big.txt");
        let content: String = (1..=5000).map(|i| format!("line{i}\n")).collect();
        fs::write(&path, &content).unwrap();
        let footer_of = |output: &str| -> serde_json::Value {
            serde_json::from_str(output.split_once("\n--- metadata ---\n").unwrap().1).unwrap()
        };

        // Three lines out of 5000: the whole-file facts are absent precisely
        // because the remaining 4996 lines were never walked.
        let window = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path, "start_line": 2, "end_line": 4}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(window.starts_with("line2\nline3\nline4\n"), "{window}");
        let metadata = footer_of(&window);
        assert!(metadata.get("total_lines").is_none(), "{metadata}");
        assert!(metadata.get("sha256").is_none(), "{metadata}");
        assert_eq!(metadata["truncated"], true);
        assert_eq!(metadata["next_line"], 5);

        // Asking for the whole-file facts is the opt-in to the full scan.
        let scanned = execute(
            &ReadFileTool,
            serde_json::json!({
                "absolute_path": path, "start_line": 2, "end_line": 4,
                "include_metadata": true
            }),
            &ctx,
        )
        .await
        .unwrap();
        let metadata = footer_of(&scanned);
        assert_eq!(metadata["total_lines"], 5000);
        assert_eq!(metadata["sha256"], sha256_file(&path).unwrap());
    }

    /// A line that ends exactly on the limit is readable; one byte more
    /// is refused as an over-long line, not as a window past the limit.
    #[tokio::test]
    async fn a_line_ending_exactly_on_the_scan_limit_still_reads() {
        let (root, ctx) = context(4096, 16);
        let exact = root.path().join("exact");
        fs::write(&exact, "x".repeat(15) + "\n").unwrap();
        let over = root.path().join("over");
        fs::write(&over, "x".repeat(16) + "\n").unwrap();

        let output = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": exact}),
            &ctx,
        )
        .await
        .expect("a line filling the budget exactly is within it");
        assert!(output.contains(&"x".repeat(15)), "{output}");

        let error = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": over}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("line 1 of the file is longer"), "{error}");
    }

    #[tokio::test]
    async fn the_limit_bounds_bytes_walked_rather_than_file_size() {
        // Scan limit 512 bytes over a file several times that size.
        let (root, ctx) = context(1024, 512);
        let path = root.path().join("big.txt");
        let content: String = (1..=500).map(|i| format!("line{i}\n")).collect();
        fs::write(&path, &content).unwrap();
        assert!(content.len() > 4 * 512);
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        // A window that settles early reads fine, however large the file is.
        let window = read(serde_json::json!({
            "absolute_path": path, "start_line": 2, "end_line": 3
        }))
        .await
        .unwrap();
        assert!(window.starts_with("line2\nline3\n"), "{window}");

        // Walking the whole file for the digest is refused, and says so.
        let error = read(serde_json::json!({
            "absolute_path": path, "include_metadata": true
        }))
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("omit include_metadata"), "{error}");

        // So is a start line that no bounded scan could reach.
        let error = read(serde_json::json!({"absolute_path": path, "start_line": 400}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("lies beyond the first 512 bytes"), "{error}");
    }

    #[tokio::test]
    async fn invalid_utf8_only_fails_reads_that_reach_it() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("mixed");
        let mut bytes = b"first\nsecond\n".to_vec();
        bytes.extend_from_slice(&[0xff, b'\n']);
        fs::write(&path, &bytes).unwrap();

        // A window stopping short of the bad line no longer fails the read.
        let bounded = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path, "end_line": 2}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(bounded.starts_with("first\nsecond\n"), "{bounded}");

        // Reaching it still fails, and now names the line.
        let error = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("line 3 is not valid UTF-8"), "{error}");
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
}
