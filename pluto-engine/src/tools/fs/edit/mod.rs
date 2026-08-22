//! `edit_file`: atomic one-or-more single-occurrence replacements.

use std::borrow::Cow;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

mod rejection;
mod trust;

use crate::registry::Named;
use crate::tools::context::{ReadEvidence, ReadLedgerHandle, WorkspacePath};
use crate::tools::fs::{
    atomic_persist, check_expected_digest_preflight, mutation_lock, mutation_report,
    revalidate_target, sha256_bytes, validate_digest,
};
use crate::tools::session_changes::{ChangeKind, ChangeLedgerHandle, record_change};
use crate::tools::{ExecutionContext, Tool, ToolOutput, ToolResultMetadata};
use rejection::Rejection;
use trust::{Trust, Verdict};

#[derive(Debug)]
pub struct EditFileTool;

impl Named for EditFileTool {
    fn name(&self) -> &'static str {
        "edit_file"
    }
}

/// Advertised in snake_case only; the camelCase aliases exist because
/// `deny_unknown_fields` turns a model reaching for `oldText` into a hard
/// failure that costs a full context resend to recover from.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditFileArgs {
    /// Path to edit. Absolute, or relative to the workspace root.
    #[serde(alias = "absolutePath")]
    absolute_path: String,
    /// One or more disjoint replacements. Every `old_text` is matched exactly
    /// once against the original file; edits cannot depend on or overlap one another.
    #[schemars(length(min = 1))]
    edits: Vec<TextEdit>,
    #[serde(alias = "expectedSha256")]
    expected_sha256: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TextEdit {
    /// Non-empty text that must occur exactly once in the original file.
    /// Prefer the smallest anchor that is still unique: a single distinctive
    /// line beats a multi-line block, which is likelier to carry stale or
    /// reindented context and miss.
    #[serde(alias = "oldText")]
    old_text: String,
    /// Replacement text. It must differ from `old_text`.
    #[serde(alias = "newText")]
    new_text: String,
}

#[async_trait]
impl Tool for EditFileTool {
    fn description(&self) -> &'static str {
        "Atomically applies one or more disjoint text replacements to a regular UTF-8 file. \
         Pass edits as a non-empty array; each old_text must occur exactly once in the original \
         file and edits must not overlap. Prefer the smallest anchor that is still unique — a \
         single distinctive line beats a multi-line block, which is likelier to carry stale or \
         reindented context. Returns one unified diff."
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
        let ledger = ctx.read_ledger_handle();
        let changes = ctx.change_handle();
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        let artifact_path = target.clone();
        let report = tokio::task::spawn_blocking(move || {
            edit_file(target, workspace, args, max_file_bytes, ledger, changes)
        })
        .await
        .context("edit_file worker failed")??;
        // This call refreshed the read ledger, so it must carry the artifact
        // the way a whole-file read does: if a history trim elides this result,
        // `forget_call` needs it to drop the ledger entry. Without it the gate
        // keeps vouching for bytes the model can no longer see.
        Ok(ToolOutput {
            content: report,
            metadata: Some(ToolResultMetadata {
                artifact_path: artifact_path.as_path().display().to_string(),
            }),
        })
    }
}

fn validate_edits(args: &EditFileArgs) -> crate::tools::Result<()> {
    if args.edits.is_empty() {
        return Err(anyhow::anyhow!("edits must not be empty").into());
    }
    Ok(())
}

/// The line terminator a file uses. Only a file that is *consistently* CRLF is
/// treated as such: in a mixed file there is no convention to preserve, so
/// anchors are matched literally rather than rewritten toward a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
}

fn dominant_line_ending(text: &str) -> LineEnding {
    let newlines = text.matches('\n').count();
    let carriage_returns = text.matches("\r\n").count();
    if newlines > 0 && newlines == carriage_returns {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    }
}

/// Rewrite a bare-LF anchor to the file's CRLF convention.
///
/// This is canonicalization, not fuzzy matching: a line terminator is not
/// something the model is expressing an intent about, and on a CRLF file every
/// multi-line anchor a model writes would otherwise miss — including the
/// whitespace near-miss probe, which left the least useful message the tool
/// has. An anchor that already carries `\r\n` is passed through untouched.
fn canonicalize_line_endings(text: &str, ending: LineEnding) -> Cow<'_, str> {
    match ending {
        LineEnding::Lf => Cow::Borrowed(text),
        LineEnding::Crlf if text.contains("\r\n") || !text.contains('\n') => Cow::Borrowed(text),
        LineEnding::Crlf => Cow::Owned(text.replace('\n', "\r\n")),
    }
}

/// Bytes of the surrounding file text echoed back on a whitespace near-miss.
/// Enough to see the drift, short enough not to flood the model's context.
const NEAR_MISS_ECHO_LIMIT: usize = 400;

/// 1-based line number containing `offset`.
///
/// Counts bytes rather than slicing: `offset` is derived from a normalized
/// offset map, and a slice at an index that is not a `char` boundary panics the
/// worker. Counting newline bytes is boundary-independent — `\n` cannot occur
/// inside a multi-byte UTF-8 sequence — so this is total for any offset.
fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

/// Truncate on a char boundary, marking that it happened.
fn elide(text: &str) -> String {
    if text.len() <= NEAR_MISS_ECHO_LIMIT {
        return text.to_string();
    }
    let mut end = NEAR_MISS_ECHO_LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Collapse runs of spaces and tabs to a single space and drop them entirely at
/// line edges, so an anchor that differs from the file only in indentation
/// still matches. Returns the normalized text alongside a map from each of its
/// byte offsets back to the offset it came from in `text`, which is what lets
/// a hit be reported against real line numbers.
fn normalize_whitespace(text: &str) -> (String, Vec<usize>) {
    let mut normalized = String::with_capacity(text.len());
    let mut origins = Vec::with_capacity(text.len());
    // Offset of the first byte of a pending space/tab run, emitted lazily so a
    // run that turns out to sit at a line edge can be dropped instead.
    let mut pending: Option<usize> = None;
    for (offset, ch) in text.char_indices() {
        match ch {
            // `\r` counts as droppable whitespace so a CRLF file does not defeat
            // the near-miss probe the way it defeats an exact match.
            ' ' | '\t' | '\r' => pending = pending.or(Some(offset)),
            '\n' => {
                pending = None;
                normalized.push('\n');
                origins.push(offset);
            }
            _ => {
                if let Some(run_start) = pending.take()
                    && !matches!(normalized.chars().next_back(), None | Some('\n'))
                {
                    normalized.push(' ');
                    origins.push(run_start);
                }
                let before = normalized.len();
                normalized.push(ch);
                origins.resize(before + ch.len_utf8(), offset);
            }
        }
    }
    (normalized, origins)
}

/// Explain a zero-match anchor. The bare "not found" is a shrug: it cannot tell
/// an already-applied hunk from reindented context from text that is genuinely
/// gone, and a model that cannot tell them apart re-guesses instead of
/// recovering. Probe the two recoverable causes before falling back.
fn explain_missing_anchor(text: &str, old_text: &str, new_text: &str, index: usize) -> Rejection {
    let mut applied = text.match_indices(new_text);
    if let Some((at, _)) = applied.next()
        && applied.next().is_none()
    {
        return Rejection::AlreadyApplied {
            index,
            line: line_of(text, at),
        };
    }

    let (normalized_text, origins) = normalize_whitespace(text);
    let (normalized_old, _) = normalize_whitespace(old_text);
    if !normalized_old.is_empty() {
        let mut drifted = normalized_text.match_indices(&normalized_old);
        if let Some((start, _)) = drifted.next()
            && drifted.next().is_none()
        {
            let end = start + normalized_old.len();
            let from = origins[start];
            // `origins` is indexed per normalized byte, so the entry just past
            // the match is the original offset where the match ends.
            let to = origins.get(end).copied().unwrap_or(text.len());
            // Counted from the matched span rather than probed at `to - 1`,
            // which is an arbitrary byte and lands inside a multi-byte
            // character often enough that a one-line file containing `é` was
            // enough to panic the worker. A trailing newline belongs to the
            // line the match ends on, not to the next one.
            let matched = &text[from..to];
            let first_line = line_of(text, from);
            let last_line = first_line
                + matched
                    .strip_suffix('\n')
                    .unwrap_or(matched)
                    .matches('\n')
                    .count();
            return Rejection::WhitespaceDrift {
                index,
                first_line,
                last_line,
                actual: elide(matched),
            };
        }
    }

    Rejection::Absent { index }
}

fn edit_file(
    target: WorkspacePath,
    workspace: PathBuf,
    args: EditFileArgs,
    limit: usize,
    ledger: ReadLedgerHandle,
    changes: ChangeLedgerHandle,
) -> Result<String> {
    let lock = mutation_lock(target.as_path());
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("mutation lock poisoned"))?;
    revalidate_target(&workspace, &target)?;
    let metadata = fs::metadata(&target)?;
    ensure!(
        metadata.file_type().is_file(),
        "edit_file supports regular files only"
    );
    // Consulted here, inside the mutation lock, so a sibling edit that already
    // committed is visible rather than judged as an external change. Read
    // before the digest check because that check needs it to tell a mistyped
    // digest from a real conflict.
    let recorded = ledger.previous_read(&target).map(|record| record.digest);
    check_expected_digest_preflight(
        &target,
        args.expected_sha256.as_deref(),
        recorded.as_deref(),
    )?;
    let bytes = fs::read(&target)?;
    let text = std::str::from_utf8(&bytes).context("edit_file supports UTF-8 text files only")?;
    let found = sha256_bytes(&bytes);
    let known = Trust::from_ledger(recorded);
    match trust::verdict(&known, &found, args.expected_sha256.is_some()) {
        Verdict::Trusted => {}
        Verdict::NeverRead => {
            // `edit_file` has already scanned the same bytes that a whole-file
            // read would scan before it reaches this refusal. Keep the useful
            // part of that work — revision evidence — without claiming the
            // model saw content that was never returned. A retry can therefore
            // perform the normal freshness check without paying for a second
            // whole-file read; content inspection still goes through
            // `read_file`.
            ledger.note_read(
                &target,
                found,
                text.lines().count(),
                ReadEvidence::RevisionOnly,
            );
            return Err(crate::tools::tool_error_with_artifact(
                Rejection::NeverRead.render(&target),
                target.as_path().display().to_string(),
            ));
        }
        Verdict::Stale { read } => anyhow::bail!(
            Rejection::Stale {
                read,
                found: found.clone(),
            }
            .render(&target)
        ),
    }
    let ending = dominant_line_ending(text);
    let mut diagnostics = Vec::new();
    let mut resolved = Vec::with_capacity(args.edits.len());
    for (index, edit) in args.edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            diagnostics.push(Rejection::EmptyAnchor { index });
            continue;
        }
        let old_text = canonicalize_line_endings(&edit.old_text, ending);
        let new_text = canonicalize_line_endings(&edit.new_text, ending);
        // Compared *after* canonicalization. Raw-comparing let a hunk whose two
        // sides differ only in line endings through on a CRLF file: both sides
        // canonicalized to the same bytes, so it reported a replacement and an
        // empty diff while changing nothing.
        if old_text == new_text {
            diagnostics.push(Rejection::NoOpHunk { index });
            continue;
        }
        let mut matches = text.match_indices(old_text.as_ref());
        let Some((start, _)) = matches.next() else {
            diagnostics.push(explain_missing_anchor(
                text,
                old_text.as_ref(),
                new_text.as_ref(),
                index,
            ));
            continue;
        };
        let additional_matches = matches.count();
        if additional_matches != 0 {
            diagnostics.push(Rejection::Ambiguous {
                index,
                occurrences: additional_matches + 1,
            });
            continue;
        }
        resolved.push((start, start + old_text.len(), new_text, index));
    }
    resolved.sort_unstable_by_key(|(start, _, _, _)| *start);
    // Every overlapping pair, not just adjacent ones. `windows(2)` detects that
    // *an* overlap exists — if two spans overlap, so does some adjacent pair —
    // but it reports only one of them, so a batch where one long hunk swallows
    // two others named a single victim and left the caller to rediscover the
    // rest one retry at a time. That contradicts the whole point of collecting
    // diagnostics. Quadratic, over an edit batch that is a handful of entries.
    for (position, span) in resolved.iter().enumerate() {
        for other in resolved.iter().skip(position + 1) {
            // Sorted by start, so once a later span begins at or after this
            // one ends, no span after it can overlap either.
            if other.0 >= span.1 {
                break;
            }
            diagnostics.push(Rejection::Overlap {
                first: span.3,
                second: other.3,
            });
        }
    }
    if !diagnostics.is_empty() {
        anyhow::bail!(
            diagnostics
                .iter()
                .map(|rejection| rejection.render(&target))
                .collect::<Vec<_>>()
                .join("\n")
        );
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
        output.push_str(replacement.as_ref());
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
    // Recorded here, still holding the mutation lock, as a cumulative change
    // against the session floor (the pre-session content that `text` holds).
    record_change(changes, &target, text, ChangeKind::Modified, &output);
    // Refreshed before the lock is released, for the same reason the check
    // above happens under it: the model held the pre-image and authored the
    // diff, so it knows the post-image as well as a read would have told it,
    // and a chain of edits needs exactly one read at the front.
    //
    // `Carried`, not `Whole`: the model knows the post-image exactly as well as
    // it knew the pre-image, and no better. An edit anchored inside a window
    // from a ranged read leaves the rest of the file as unseen as it was.
    ledger.note_read(
        &target,
        sha256_bytes(output.as_bytes()),
        output.lines().count(),
        // `found` is the digest of the bytes this edit actually read, which is
        // not necessarily what the ledger holds: `expected_sha256` can satisfy
        // the trust gate for content the session never saw.
        ReadEvidence::Carried { pre_image: &found },
    );
    let report = mutation_report(
        "edit",
        &target,
        &workspace,
        text,
        &output,
        serde_json::json!({ "replacement_count": replacement_count }),
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::sha256_file;
    use crate::tools::fs::tests::{context, execute, read_whole};

    #[tokio::test]
    async fn edit_requires_one_distinct_match_and_is_guarded() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "before middle after").unwrap();
        read_whole(&ctx, &path).await;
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
        read_whole(&ctx, &path).await;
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
        read_whole(&ctx, &path).await;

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
        read_whole(&ctx, &path).await;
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
        read_whole(&ctx, &path).await;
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

    /// The hole the freshness gate closes: an anchor is a claim about bytes on
    /// disk, and an unread file makes that claim pure invention. This used to
    /// succeed, silently editing a file nothing had ever looked at.
    #[tokio::test]
    async fn editing_a_file_never_read_is_refused() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha").unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "alpha", "new_text": "beta" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("has not been read in this session"),
            "{error}"
        );
        assert!(error.contains("Call read_file"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha");
    }

    /// Session 70f847b7, reduced: a 3,000-line file is read twelve times in
    /// ranges, every read succeeds and shows content, and the edit is refused
    /// as never read. Ranged reads stop at `end_line` and so never compute a
    /// digest — deliberate — but the refusal used to claim the content "has not
    /// been shown" and to prescribe another `read_file`, which for this caller
    /// is the same ranged read and the same refusal. Assert the message names
    /// the real cause and the route out, and that the route out works.
    #[tokio::test]
    async fn ranged_reads_do_not_authorize_an_edit_and_the_refusal_says_why() {
        let (root, ctx) = context(65536, 1 << 20);
        let path = root.path().join("screen.rs");
        let body: String = (0..3000).map(|index| format!("line {index}\n")).collect();
        fs::write(&path, &body).unwrap();
        let edit = serde_json::json!({
            "absolute_path": path,
            "edits": [{ "old_text": "line 0\n", "new_text": "LINE 0\n" }]
        });

        for (start, end) in [(1usize, 120usize), (953, 1010), (2143, 2240)] {
            let rendered = execute(
                &crate::tools::fs::ReadFileTool,
                serde_json::json!({
                    "absolute_path": path, "start_line": start, "end_line": end
                }),
                &ctx,
            )
            .await
            .unwrap();
            assert!(
                rendered.contains("include_metadata: true"),
                "a ranged read gave no hint that it authorizes nothing: {rendered}"
            );
        }

        let error = execute(&EditFileTool, edit.clone(), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("stopped before the end of the file"),
            "the refusal does not name the cause: {error}"
        );
        assert!(
            error.contains("include_metadata: true"),
            "the refusal does not name the remedy: {error}"
        );
        assert!(
            !error.contains("content has not been shown"),
            "the refusal still claims content was withheld: {error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), body);

        // The remedy, from a clean ledger: the RevisionOnly entry the refusal
        // above seeds would let any retry through, proving nothing about the
        // instruction the message actually gives.
        let (root, ctx) = context(65536, 1 << 20);
        let path = root.path().join("screen.rs");
        fs::write(&path, &body).unwrap();
        let mut edit = edit;
        edit["absolute_path"] = serde_json::json!(path);
        execute(
            &crate::tools::fs::ReadFileTool,
            serde_json::json!({
                "absolute_path": path, "start_line": 1, "end_line": 20, "include_metadata": true
            }),
            &ctx,
        )
        .await
        .unwrap();

        execute(&EditFileTool, edit, &ctx).await.unwrap();
        assert!(fs::read_to_string(&path).unwrap().starts_with("LINE 0\n"));
    }

    /// The other half: read, then the file moves underneath — another process,
    /// a formatter, a rebase. The anchors describe bytes that are gone, so the
    /// edit is refused rather than applied to whatever now sits there.
    #[tokio::test]
    async fn editing_a_file_changed_since_the_read_is_refused() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\nbeta\n").unwrap();
        read_whole(&ctx, &path).await;
        fs::write(&path, "alpha\nGAMMA\n").unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("changed since this session read it"),
            "{error}"
        );
        assert!(
            error.contains("anchors describe bytes that are gone"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\nGAMMA\n");
    }

    /// The gate must not strand the caller after its own successful write: an
    /// edit refreshes the ledger, so a chain of edits needs exactly one read at
    /// the front. Without the refresh every second edit would be refused as
    /// stale against the model's own change.
    #[tokio::test]
    async fn a_successful_edit_refreshes_the_ledger_for_the_next_one() {
        let (root, ctx) = context(1024, 4096);
        let path = root.path().join("file");
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        read_whole(&ctx, &path).await;

        for (old, new) in [("one", "1"), ("two", "2"), ("three", "3")] {
            execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": old, "new_text": new }]
                }),
                &ctx,
            )
            .await
            .unwrap_or_else(|error| panic!("edit {old}->{new} was refused: {error}"));
        }

        assert_eq!(fs::read_to_string(&path).unwrap(), "1\n2\n3\n");
    }

    /// Realistic source, indented, with an identifier that appears more than
    /// once — the shape every toy fixture in this module lacks.
    const SUBJECT: &str = "\
impl Runner {
    fn record(&self, text: &str) -> Result<()> {
        self.store.record(&self.session_id, text)
    }

    fn replay(&self) -> Result<Vec<Turn>> {
        self.store.replay(&self.session_id)
    }
}
";

    /// The incident this whole module was reworked for, driven end to end.
    ///
    /// A batch is re-sent after one of its hunks already landed. The tool must
    /// refuse the whole batch without touching the file, name *which* hunk is
    /// already applied, and say to drop it — and the caller following that
    /// instruction must then succeed, on the same ledger entry, with no re-read.
    ///
    /// Every earlier multi-edit test here applies a batch that was correct on
    /// the first try, which is not the case that cost the turns.
    #[tokio::test]
    async fn a_resent_batch_recovers_by_dropping_the_applied_hunk() {
        let (root, ctx) = context(4096, 8192);
        let path = root.path().join("runner.rs");
        fs::write(&path, SUBJECT).unwrap();
        read_whole(&ctx, &path).await;

        // Step 1: the first hunk lands on its own.
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "fn record(&self, text: &str)",
                    "new_text": "fn record_current(&self, text: &str)"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap();
        let after_first = fs::read_to_string(&path).unwrap();

        // Step 2: the caller re-sends the whole batch, including the hunk that
        // already landed. Nothing may reach disk.
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    {
                        "old_text": "fn record(&self, text: &str)",
                        "new_text": "fn record_current(&self, text: &str)"
                    },
                    {
                        "old_text": "fn replay(&self) -> Result<Vec<Turn>>",
                        "new_text": "fn replay_current(&self) -> Result<Vec<Turn>>"
                    }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits[0]"), "{error}");
        assert!(error.contains("already applied"), "{error}");
        assert!(error.contains("Omit this hunk"), "{error}");
        assert!(
            !error.contains("edits[1]"),
            "the still-valid hunk must not be blamed: {error}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            after_first,
            "a refused batch must not reach disk"
        );

        // Step 3: follow the instruction — drop that hunk, keep the rest. No
        // re-read: the ledger was refreshed by step 1's own edit.
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "fn replay(&self) -> Result<Vec<Turn>>",
                    "new_text": "fn replay_current(&self) -> Result<Vec<Turn>>"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_or_else(|error| panic!("the recovery the tool prescribed was refused: {error}"));

        let final_text = fs::read_to_string(&path).unwrap();
        assert!(final_text.contains("fn record_current(&self, text: &str)"));
        assert!(final_text.contains("fn replay_current(&self) -> Result<Vec<Turn>>"));
        // The body's `self.store.record` is a different string from the `fn
        // record` signature, and must have been left alone.
        assert!(final_text.contains("self.store.record(&self.session_id, text)"));
    }

    /// A multi-step workflow can invalidate its own later anchors: an edit that
    /// makes two lines identical turns a previously-unique anchor ambiguous.
    ///
    /// The tool must refuse rather than pick one, because by then there is no
    /// way to tell which site the caller meant — and picking wrong is a silent
    /// wrong-place edit, the failure mode this design exists to avoid.
    #[tokio::test]
    async fn an_earlier_edit_can_make_a_later_anchor_ambiguous() {
        let (root, ctx) = context(4096, 8192);
        let path = root.path().join("runner.rs");
        fs::write(&path, SUBJECT).unwrap();
        read_whole(&ctx, &path).await;

        // `self.store.replay(...)` is unique; rewriting it to match the record
        // line character-for-character makes that call appear twice.
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "self.store.replay(&self.session_id)",
                    "new_text": "self.store.record(&self.session_id, text)"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "self.store.record(&self.session_id, text)",
                    "new_text": "self.store.record(&self.current_id, text)"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("occurs 2 times"), "{error}");
        assert!(error.contains("Extend old_text"), "{error}");
        assert_eq!(
            fs::read_to_string(&path)
                .unwrap()
                .matches("self.current_id")
                .count(),
            0,
            "an ambiguous anchor must not edit either site"
        );
    }

    /// A CRLF file used to defeat every multi-line anchor a model writes, and
    /// the near-miss probe with it, leaving the least useful message the tool
    /// has. Line endings are canonicalized toward the file, not the anchor, so
    /// the edit lands without rewriting the file's convention.
    #[tokio::test]
    async fn a_crlf_file_accepts_lf_anchors_and_stays_crlf() {
        let (root, ctx) = context(1024, 4096);
        let path = root.path().join("file");
        fs::write(&path, "fn main() {\r\n    let x = 1;\r\n}\r\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "fn main() {\n    let x = 1;",
                    "new_text": "fn main() {\n    let x = 2;"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\r\n    let x = 2;\r\n}\r\n",
            "the file's CRLF convention must survive an LF-anchored edit"
        );
    }

    /// The incident this module's near-miss probes were written for: a batch is
    /// re-sent after part of it already landed, and the bare "not found" sends
    /// the model looking for a file change that never happened.
    #[tokio::test]
    async fn already_applied_hunk_is_named_as_such() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "fn main() {\n    let x = 2;\n}\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "let x = 1;", "new_text": "let x = 2;" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("already present at line 2"), "{error}");
        assert!(error.contains("already applied"), "{error}");
        assert!(
            error.contains("Omit this hunk and retry the rest"),
            "{error}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn whitespace_drift_reports_the_actual_line() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "fn main() {\n\tlet x = 1;\n}\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "    let x = 1;", "new_text": "    let x = 2;" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("matches lines 2\u{2013}2"), "{error}");
        assert!(error.contains("ignoring whitespace"), "{error}");
        assert!(error.contains("let x = 1;"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn truly_absent_anchor_keeps_the_existing_message() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha beta\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "gamma", "new_text": "delta" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("old_text not found"), "{error}");
        assert!(
            error.contains("unchanged since this session read it"),
            "{error}"
        );
        assert!(!error.contains("already applied"), "{error}");
        assert!(!error.contains("ignoring whitespace"), "{error}");
    }

    #[tokio::test]
    async fn identical_hunk_error_points_at_the_already_applied_cause() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "same").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "same", "new_text": "same" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("must differ"), "{error}");
        assert!(
            error.contains("already applied should be omitted"),
            "{error}"
        );
    }

    /// Found by `edit_invariants`, minimal input `" <0>é"`. The drift branch
    /// reported its end line by probing `line_of(text, to - 1)`, and `to - 1`
    /// is an arbitrary byte: here it landed inside `é` and panicked the worker
    /// instead of returning a near-miss message. One multi-byte character in a
    /// one-line file was enough.
    #[tokio::test]
    async fn a_near_miss_ending_inside_a_multibyte_char_does_not_panic() {
        let (root, ctx) = context(1024, 4096);
        let path = root.path().join("file");
        fs::write(&path, " <0>é").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "   <0>é", "new_text": "REPLACED" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("ignoring whitespace"), "{error}");
        assert!(
            !error.contains("worker failed"),
            "the worker panicked: {error}"
        );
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
        read_whole(&ctx, &path).await;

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
        read_whole(&ctx, &path).await;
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
    /// Found by `edit_invariants`. Overlap reporting scanned only adjacent
    /// pairs of the sorted spans, so an outer hunk swallowing two hunks that do
    /// not touch each other named one of them and stayed silent about the
    /// other — against a documented promise that every invalid entry is
    /// reported so one retry can fix them all.
    #[tokio::test]
    async fn an_outer_hunk_names_every_span_it_swallows() {
        let (root, ctx) = context(4096, 8192);
        let path = root.path().join("f");
        fs::write(&path, "QQ_AAAA_BBBB_CCCC_DD\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "QQ_AAAA_BBBB_CCCC_DD", "new_text": "OUTER" },
                    { "old_text": "AAAA", "new_text": "1" },
                    { "old_text": "CCCC", "new_text": "2" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        // edits[1] and edits[2] are disjoint from each other, so an
        // adjacent-pairs scan reports only the first.
        assert!(error.contains("edits[0] and edits[1] overlap"), "{error}");
        assert!(error.contains("edits[0] and edits[2] overlap"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    /// Line-ending canonicalization must not smuggle a no-op past validation.
    /// The raw sides differ, so a check made before canonicalization let this
    /// through; both sides then canonicalized to the same bytes and the call
    /// reported a replacement with an empty diff, having changed nothing.
    #[tokio::test]
    async fn a_hunk_differing_only_in_line_endings_is_a_no_op() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f");
        fs::write(&path, "a\r\nb\r\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "a\nb", "new_text": "a\r\nb" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("must differ"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    /// An empty `new_text` is a deletion, not a malformed hunk: `old_text` is
    /// schema-constrained to be non-empty, `new_text` is not.
    #[tokio::test]
    async fn an_empty_replacement_deletes_the_anchor() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f");
        fs::write(&path, "keep\nDROP ME\nkeep\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "DROP ME\n", "new_text": "" }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "keep\nkeep\n");
    }

    /// A replacement that introduces text another hunk anchors on must not make
    /// that hunk resolvable. Every anchor is matched against the *original*, so
    /// the second hunk here is absent no matter what the first one produces —
    /// the alternative is a batch whose meaning depends on its order.
    #[tokio::test]
    async fn a_hunk_cannot_anchor_on_text_another_hunk_introduces() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "alpha", "new_text": "beta" },
                    { "old_text": "beta", "new_text": "gamma" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits[1]: old_text not found"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before, "the batch is atomic");
    }

    /// When one hunk's `new_text` equals another hunk's `old_text`, resolving
    /// against the original keeps the result independent of order: the second
    /// hunk binds to the occurrence that was already there, and the text the
    /// first hunk writes is never re-examined. Applying hunks sequentially
    /// instead would rewrite the first hunk's own output here.
    #[tokio::test]
    async fn a_replacement_matching_another_anchor_does_not_cascade() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f");
        fs::write(&path, "A\nB\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "A", "new_text": "B" },
                    { "old_text": "B", "new_text": "C" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap();

        // Not "C\nC\n": the B written by edits[0] is output, not input.
        assert_eq!(fs::read_to_string(&path).unwrap(), "B\nC\n");
    }

    /// A file mixing CRLF and LF has no convention to preserve, so anchors are
    /// matched literally rather than rewritten toward a guess. An anchor that
    /// quotes the file exactly still lands.
    #[tokio::test]
    async fn a_mixed_ending_file_matches_anchors_literally() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("f");
        fs::write(&path, "a\r\nb\nc\r\n").unwrap();
        read_whole(&ctx, &path).await;

        // The literal bytes match and the file's mixed endings are untouched.
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "b\nc", "new_text": "B\nC" }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "a\r\nB\nC\r\n");
    }

    /// A read truncated by the output budget must not establish trust: it looks
    /// like a whole-file read to a careless caller but omits content, so its
    /// anchors describe only the part that fit.
    #[tokio::test]
    async fn a_truncated_read_does_not_authorize_an_edit() {
        // The smallest permitted output budget, far below the file, so the
        // read truncates rather than returning the whole thing.
        let (root, ctx) = context(256, 1 << 16);
        let path = root.path().join("f");
        let body: String = (0..200)
            .map(|i| format!("line {i} of the subject\n"))
            .collect();
        fs::write(&path, &body).unwrap();

        execute(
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
                "edits": [{ "old_text": "line 0 of the subject", "new_text": "LINE 0" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("has not been read in this session"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }
    /// Trimming an *older* result for a path revokes evidence a newer result
    /// still visible in the conversation also established.
    ///
    /// The ledger is keyed by path and `forget_call` forgets unconditionally,
    /// so the newer evidence does not survive. That is deliberate: making it
    /// precise would mean recording which call established the current entry,
    /// and a tool has no access to its own call id — the runner never passes
    /// one. The cost of the coarse rule is one redundant `read_file`; the cost
    /// of getting it wrong in the other direction is editing a file the model
    /// can no longer see. This test pins the behaviour so a future change to it
    /// is a decision rather than a surprise.
    #[tokio::test]
    async fn trimming_an_older_result_revokes_a_newer_result_for_the_same_path() {
        let (root, ctx) = context(4096, 8192);
        let path = root.path().join("f");
        fs::write(&path, "alpha\nbeta\n").unwrap();

        // Two calls, both establishing evidence for the same path: a read, then
        // an edit whose result is the one still visible.
        let read = crate::tools::fs::ReadFileTool
            .execute(
                &serde_json::json!({ "absolute_path": path, "force": true }).to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        ctx.record_artifact("older-read", &read.metadata.unwrap().artifact_path);

        let edit = EditFileTool
            .execute(
                &serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }]
                })
                .to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        ctx.record_artifact("newer-edit", &edit.metadata.unwrap().artifact_path);

        // A trim elides only the older result.
        ctx.forget_call("older-read");

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "beta", "new_text": "BETA" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("has not been read in this session"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "ALPHA\nbeta\n");
    }
}
