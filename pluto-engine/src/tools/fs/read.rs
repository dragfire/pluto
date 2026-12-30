//! `read_file`: a streaming, windowed read.
//!
//! The read walks the file a line at a time and holds only the requested
//! window, so its cost tracks what was asked for rather than the file's size.
//! See [`read_file`] for how the scan decides when it can stop.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::registry::Named;
use crate::tools::context::ReadEvidence;
use crate::tools::external::{PathAccess, PathArgument, external_requirement};
use crate::tools::{
    ExecutionContext, ExecutionRequirement, Tool, ToolOutput, ToolResultMetadata, TouchedFile,
    schema_json,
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
    /// Always append the metadata footer (sha256, line counts), and capture the
    /// file's revision for a later mutation. These are whole-file facts, so
    /// this walks the entire file and is refused for very large ones. The
    /// captured revision is held by this session, so `edit_file` and
    /// `write_file` will accept the path afterwards without you passing
    /// `expected_sha256` — set this on a ranged read of a file you intend to
    /// edit. The footer is appended regardless when the read was truncated, so
    /// a partial read can never be mistaken for a whole one.
    #[serde(default)]
    #[serde(alias = "includeMetadata")]
    include_metadata: bool,
    /// Return the content even if this session already read this exact file and
    /// it has not changed since. Off by default: an unchanged re-read answers
    /// with a digest instead of the bytes, because the earlier read is still in
    /// the conversation. Set this when you need the text in front of you again.
    #[serde(default)]
    force: bool,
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
         Read whole when you need the whole file — a \
         file you are about to edit, or one small enough to hold in view. When you want \
         one definition or one region of a large file, search_files for it first and then \
         read a range around the hit: one extra call costs far less than the file. Do not \
         use bash with cat, sed, head, or tail to read workspace files: those reads are \
         not tracked by this session's revision ledger and resend bytes without this \
         tool's bounded, UTF-8-aware contract. Do not paginate through a file you could \
         read in one call. Re-reading a file this \
         session already read, unchanged since, answers with its digest instead of the \
         content — the earlier read still stands; pass force: true if you need the text \
         in front of you again."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<ReadFileArgs>()
    }

    fn execution_requirement(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        external_requirement(ctx, PathAccess::Read, || {
            let args = ReadFileArgs::parse(raw_args)?;
            Ok(vec![(
                PathArgument::Named("absolute_path"),
                args.absolute_path,
            )])
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        grant.refuse_external()?;
        let args = ReadFileArgs::parse(raw_args)?;
        let target = ctx.resolve_configured_read_target(&args.absolute_path)?;
        let output_limit = ctx.policy().max_output_bytes();
        let file_limit = ctx.policy().max_file_bytes();
        let forced = args.force;
        let path = target.clone();
        let outcome =
            tokio::task::spawn_blocking(move || read_file(target, args, output_limit, file_limit))
                .await
                .context("read_file worker failed")??;

        let touched = |shown_whole| {
            vec![TouchedFile {
                path: path.as_path().to_path_buf(),
                shown_whole,
            }]
        };
        // A read that never reached EOF establishes nothing: it saw a window
        // and cannot speak for the rest of the file.
        let Some(revision) = outcome.revision else {
            return Ok(ToolOutput {
                files: touched(false),
                ..outcome.rendered.into()
            });
        };
        // Every branch below touches the ledger, so every one attaches the
        // artifact: a later trim that elides the result must be able to tell
        // the ledger to forget this path, or the ledger keeps vouching for a
        // stub the model can no longer see. The revision-only branch needs this
        // as much as the others — an elided ranged read leaves the model
        // without the window it authored anchors from.
        let metadata = Some(ToolResultMetadata::single(
            path.as_path().display().to_string(),
        ));
        // Only a complete, unranged read identifies the file well enough to
        // answer a later one. A window says nothing about the rest, but it does
        // pin the revision, which is what a later mutation actually needs.
        let Some(identity) = outcome.whole_file else {
            ctx.note_read(
                path.as_path(),
                revision.digest,
                revision.lines,
                ReadEvidence::RevisionOnly,
            );
            return Ok(ToolOutput {
                content: outcome.rendered,
                metadata,
                files: touched(false),
            });
        };
        // `previous.visible` is the load-bearing condition, not `previous`
        // existing: a ranged `include_metadata` read records the same digest
        // without ever showing the bytes, and answering "unchanged since this
        // session last read it" against that would withhold content the model
        // has never seen.
        if !forced
            && let Some(previous) = ctx.previous_read(path.as_path())
            && previous.visible
            && previous.digest == identity.digest
        {
            // The bytes are already in the conversation. Resending them turns a
            // large share of a session's read volume into re-reads of files it
            // was shown and then lost to a trim.
            return Ok(ToolOutput {
                content: format!(
                    "{} is unchanged since this session last read it \
                     (sha256 {}, {} lines), so its content is omitted — the earlier read still \
                     stands. Pass force: true to read it again, or use start_line/end_line to \
                     look at a specific region.",
                    path.as_path().display(),
                    &identity.digest[..12],
                    identity.lines,
                ),
                metadata,
                files: touched(false),
            });
        }
        ctx.note_read(
            path.as_path(),
            identity.digest,
            identity.lines,
            ReadEvidence::Whole,
        );
        Ok(ToolOutput {
            content: outcome.rendered,
            metadata,
            files: touched(true),
        })
    }
}

/// A read's output plus what it establishes about the file.
///
/// The two are not the same question: a ranged `include_metadata` read walks to
/// EOF and therefore *does* know the revision, so one field would refuse a
/// subsequent edit as though it had never looked.
/// `whole_file` is set only when the complete contents were returned;
/// `revision` is set whenever the scan reached EOF, so `whole_file.is_some()`
/// implies `revision.is_some()`.
struct ReadOutcome {
    rendered: String,
    whole_file: Option<ReadIdentity>,
    revision: Option<ReadIdentity>,
}

/// Identifies the exact file state a whole-file read returned.
struct ReadIdentity {
    digest: String,
    lines: usize,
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

/// Reads a window of `path`, walking no more of the file than it has to.
///
/// `scan_limit` bounds *bytes walked*, not file size: a streaming read holds
/// only its window, so a file of any size can be read from as long as the
/// window settles within the limit. The two paths that must walk further —
/// whole-file metadata, and a `start_line` sitting past the limit — are the
/// ones it refuses, each with the reason.
fn read_file(
    path: PathBuf,
    args: ReadFileArgs,
    output_limit: usize,
    scan_limit: usize,
) -> Result<ReadOutcome> {
    let metadata = fs::metadata(&path)?;
    ensure!(
        metadata.file_type().is_file(),
        "read_file supports regular files only"
    );
    let start = args.start_line.unwrap_or(1);
    // Unbounded when `end_line` is absent; the scan stops at end-of-file. No
    // clamp to `total_lines` is possible here — that is not known until the
    // file has been walked, which is the cost this streaming read avoids.
    let requested_end = args.end_line.unwrap_or(usize::MAX);
    // Reserved once, before the scan, so the footer's decimal widths are bounded
    // rather than known: a file of N bytes holds at most N lines.
    let file_bytes = usize::try_from(metadata.len())
        .with_context(|| format!("File {} exceeds the addressable size", path.display()))?;
    let reserve = footer_reserve(file_bytes, start)?;
    // Only when the file cannot fit anyway: reserving unconditionally would
    // shrink every read's window to buy room for advice it will never print.
    let mut advisory_reserve = if file_bytes.saturating_add(reserve) > output_limit {
        PARTIAL_READ_ADVISORY.len()
    } else {
        0
    };

    let mut reader = BufReader::new(
        File::open(&path).with_context(|| format!("Failed to read file {}", path.display()))?,
    );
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
            if rendered.len() + candidate.len() + reserve + advisory_reserve > output_limit {
                if returned_end.is_none() {
                    // A budget too small to hold one line *and* the advisory
                    // keeps the read working and drops the advice. Bailing
                    // instead would turn a working truncated read into a hard
                    // error for anyone running a very small max_output_bytes.
                    ensure!(
                        rendered.len() + candidate.len() + reserve <= output_limit,
                        "requested line {line_number} cannot fit within the {output_limit}-byte output limit"
                    );
                    advisory_reserve = 0;
                    rendered.push_str(candidate);
                    returned_end = Some(line_number);
                } else {
                    budget_exhausted = true;
                }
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
    // What the session ledger keys on. A ranged read is excluded even when it
    // happens to cover the file: the caller asked about a region, and answering
    // a later whole-file read from it would omit content never actually shown.
    let whole_file = match &sha256 {
        Some(digest) if args.start_line.is_none() && args.end_line.is_none() && !truncated => {
            Some(ReadIdentity {
                digest: digest.clone(),
                lines: total_lines,
            })
        }
        _ => None,
    };
    // Revision evidence has a weaker precondition than visibility: the scan
    // reached EOF, so the digest describes the whole file, whatever subset of
    // it was rendered.
    let revision = sha256.as_ref().map(|digest| ReadIdentity {
        digest: digest.clone(),
        lines: total_lines,
    });
    // Emitted when asked for, and unconditionally when the read was truncated:
    // a partial read that looked complete would be indistinguishable from the
    // whole file, so `truncated` overrides the caller's preference upward.
    if !args.include_metadata && !truncated {
        return Ok(ReadOutcome {
            rendered,
            whole_file,
            revision,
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
    // `reached_eof` is exactly the condition under which a digest was computed,
    // and therefore exactly when this read records anything. The second term
    // covers the case the reservation above skips: a ranged read of a file that
    // would have fit, which also stops short and also establishes nothing.
    let advisory = if !reached_eof
        && rendered.len() + footer.len() + PARTIAL_READ_ADVISORY.len() <= output_limit
    {
        PARTIAL_READ_ADVISORY
    } else {
        ""
    };
    ensure!(
        rendered.len() + advisory.len() + footer.len() <= output_limit,
        "metadata cannot fit within output limit"
    );
    rendered.push_str(advisory);
    rendered.push_str(&footer);
    Ok(ReadOutcome {
        rendered,
        whole_file,
        revision,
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

/// Appended to any read that stopped before end-of-file.
///
/// Such a read computes no whole-file digest and therefore records nothing in
/// the session's revision ledger, so a later `edit_file` refuses the path as
/// never read. The refusal text cannot explain *why* — it sees only an empty
/// ledger entry — so the explanation has to be attached here, at the call that
/// caused it. "Call read_file on it before editing" alone is a loop for a
/// caller doing ranged reads, because another ranged read records nothing
/// either.
const PARTIAL_READ_ADVISORY: &str = "\n[read_file] This read stopped before the end of the \
file (a range was requested, or the output budget was reached), so this session cannot \
vouch for the rest of it and edit_file will refuse this path as not read in this session. \
Re-reading the same way will not change that. To make the file editable, pass \
include_metadata: true on a read — it walks to the end and records the revision without \
resending the file — or pass expected_sha256 to the edit.\n";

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

    #[test]
    fn description_routes_workspace_reads_through_ledger_tools() {
        let description = ReadFileTool.description();

        assert!(description.contains("Do not use bash with cat, sed, head, or tail"));
        assert!(description.contains("search_files"));
        assert!(description.contains("revision ledger"));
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

    /// Re-reads of paths already read account for about half of every byte
    /// `read_file` returns over a long session. The second read costs the same
    /// tokens as the first and tells the model nothing new.
    #[tokio::test]
    async fn an_unchanged_file_is_not_resent() {
        let (root, ctx) = context(64 * 1024, 64 * 1024);
        let path = root.path().join("text.rs");
        // File-sized rather than toy-sized, so the saving the notice claims is
        // the saving actually measured.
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
        assert!(!second.contains("let x499"), "content resent");
        assert!(second.contains("unchanged"), "{second}");
        assert!(second.contains("500 lines"), "{second}");
        assert!(
            second.len() * 10 < first.len(),
            "the notice saved little: {} vs {} bytes",
            second.len(),
            first.len()
        );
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

        // And the ledger tracks forward: the new content is now what a repeat
        // read is compared against.
        let again = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert!(again.contains("unchanged"), "{again}");
    }

    /// The other half of the deadlock guard. When a trim elides the earlier
    /// read, the runner tells the ledger to forget the path; the next read must
    /// then return content, not a digest pointing at output that is gone.
    #[tokio::test]
    async fn forgetting_a_read_makes_the_next_one_return_content() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert!(
            read(serde_json::json!({"absolute_path": path}))
                .await
                .unwrap()
                .contains("unchanged")
        );

        ctx.forget_read(path.to_str().unwrap());

        let after = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(after, "one\ntwo\n");
    }

    /// The escape hatch has to actually work, or the model has no way back to
    /// content it genuinely needs in front of it.
    #[tokio::test]
    async fn force_reads_an_unchanged_file_anyway() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("text.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let read = |args: serde_json::Value| async { execute(&ReadFileTool, args, &ctx).await };

        read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        let forced = read(serde_json::json!({"absolute_path": path, "force": true}))
            .await
            .unwrap();
        assert_eq!(forced, "one\ntwo\n");
    }

    /// A ranged read asks about a region, so it neither answers from the ledger
    /// nor writes to it — answering a later whole-file read from a window would
    /// omit content the model was never shown.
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

        // The window did not record the file, so the whole read still happens.
        let whole = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert_eq!(whole, "one\ntwo\nthree\n");

        // And a repeat window is served in full even though the whole file is
        // now recorded.
        let again = read(serde_json::json!({
            "absolute_path": path, "start_line": 1, "end_line": 2
        }))
        .await
        .unwrap();
        assert!(again.starts_with("one\ntwo\n"), "{again}");
    }

    /// A truncated read shows a prefix, so it must not be recorded as though
    /// the whole file had been seen.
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

        let second = read(serde_json::json!({"absolute_path": path}))
            .await
            .unwrap();
        assert!(
            !second.contains("unchanged"),
            "a partial read was recorded as whole: {second}"
        );
    }

    /// The truncated read has to say why a later edit will be refused. Without
    /// this the only guidance the model gets is `edit_file`'s "call read_file",
    /// which repeats the same truncated read and fails identically.
    #[tokio::test]
    async fn a_truncated_read_names_the_route_to_editing_it() {
        // Large enough that the advisory fits alongside the returned window.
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
        assert!(rendered.contains("include_metadata: true"), "{rendered}");
        assert!(rendered.contains("edit_file"), "{rendered}");
        assert!(rendered.contains("output budget"), "{rendered}");
        assert!(rendered.len() <= 4096, "advisory overran the output limit");
    }

    /// The complement: a read that reached the end establishes the revision, so
    /// the advisory would be a lie. It is keyed on end-of-file, not on size.
    #[tokio::test]
    async fn a_complete_read_carries_no_advisory() {
        let (root, ctx) = context(4096, 65536);
        let path = root.path().join("small.txt");
        fs::write(&path, "alpha\nbeta\n").unwrap();

        let rendered = execute(
            &ReadFileTool,
            serde_json::json!({"absolute_path": path}),
            &ctx,
        )
        .await
        .unwrap();

        assert!(!rendered.contains("include_metadata: true"), "{rendered}");

        // The case that separates "the read stopped short" from "the returned
        // window was smaller than the file": an include_metadata ranged read is
        // reported as truncated *and* walks to EOF, so it records a revision
        // and must not be told it authorizes nothing. Keying the advisory on
        // `truncated` rather than end-of-file gets exactly this wrong.
        let path = root.path().join("many.txt");
        let body: String = (0..500).map(|index| format!("line {index}\n")).collect();
        fs::write(&path, &body).unwrap();
        let rendered = execute(
            &ReadFileTool,
            serde_json::json!({
                "absolute_path": path, "start_line": 1, "end_line": 5, "include_metadata": true
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(rendered.contains("\"truncated\":true"), "{rendered}");
        assert!(!rendered.contains("include_metadata: true"), "{rendered}");
    }

    /// A budget too small to hold one line plus the advisory must still read.
    /// The advisory is advice; dropping it is correct, erroring is not.
    #[tokio::test]
    async fn a_tiny_budget_drops_the_advisory_rather_than_failing() {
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
