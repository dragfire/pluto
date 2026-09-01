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
    check_expected_digest_preflight, commit_all, mutation_lock, mutation_report, revalidate_target,
    sha256_bytes, stage, validate_digest,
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
    /// Path to edit. Absolute, or relative to the workspace root. Required
    /// unless `files` is given.
    #[serde(default, alias = "absolutePath")]
    absolute_path: Option<String>,
    /// Edit several files in one batch: `[{absolute_path, edits}, …]`.
    /// Mutually exclusive with the single-file `absolute_path`/`edits` pair.
    ///
    /// A cross-file rename is the case this exists for. As N separate calls it
    /// is N trust gates, N diffs in context, and a half-applied rename the
    /// model has to detect and finish; here every file is resolved before any
    /// is written, so a bad anchor in the last file means nothing was written
    /// anywhere.
    #[serde(default, deserialize_with = "optional_files")]
    files: Option<Vec<FileEdits>>,
    /// One or more disjoint replacements. Every `old_text` is matched exactly
    /// once against the original file; edits cannot depend on or overlap one another.
    /// Accepts a bare edit object as well as an array of them, for the same
    /// reason the camelCase aliases exist: a model that sends the single-edit
    /// shape otherwise gets `invalid type: map, expected a sequence`, which
    /// costs a full context resend to recover from. The schema still advertises
    /// the array — this is a lenient encoding of one request shape, not a
    /// second one.
    /// The hunks for `absolute_path`. Required alongside it, and mutually
    /// exclusive with `files`.
    #[schemars(length(min = 1))]
    #[serde(default, deserialize_with = "optional_one_or_many_edits")]
    edits: Option<Vec<TextEdit>>,
    #[serde(alias = "expectedSha256")]
    expected_sha256: Option<String>,
    /// Resolve every hunk and return the diff the edit would produce without
    /// writing anything. Defaults to false. For checking a risky batch before
    /// spending the atomicity guarantee on it; a preview does not count as
    /// having seen the result, so the following real edit is unaffected.
    #[serde(default, deserialize_with = "lenient_bool")]
    preview: bool,
}

/// One file's share of a multi-file batch.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileEdits {
    /// Path to edit. Absolute, or relative to the workspace root.
    #[serde(alias = "absolutePath")]
    absolute_path: String,
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "one_or_many_edits")]
    edits: Vec<TextEdit>,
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
    /// Replace every occurrence of `old_text` rather than requiring exactly
    /// one. Defaults to false. Intended for renames, where the alternative is
    /// authoring one unique anchor per call site — the thing this tool is
    /// hardest to use for. Zero occurrences is still a failure: this relaxes
    /// the uniqueness requirement, not the existence one.
    ///
    /// It repeats `old_text` exactly as given, so for a rename `old_text`
    /// should be the bare symbol. A whole line like `let total = compute();`
    /// occurs once even when the symbol occurs five times, and setting this on
    /// it changes one line and looks like the flag was ignored.
    #[serde(default, alias = "replaceAll", deserialize_with = "lenient_bool")]
    replace_all: bool,
}

/// Dispatched on the JSON type rather than with `#[serde(untagged)]`.
///
/// `untagged` looked like the obvious encoding and is the wrong one here: it
/// tries every variant and, on failure, discards both variants' errors for
/// `data did not match any variant of untagged enum OneOrMany`. That message
/// replaces `unknown field 'new_txt', expected 'old_text', 'new_text',
/// 'replace_all'` — for the *array* shape too, which is the common one. A
/// leniency added to save a model one round trip cannot pay for itself by
/// making every genuine typo unreadable.
///
/// The shapes are disjoint at the JSON type level, so peeking at the value is a
/// total discrimination, and deserializing the concrete type afterwards lets
/// serde's own error through intact.
fn one_or_many_edits<'de, D>(deserializer: D) -> std::result::Result<Vec<TextEdit>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    from_edit_value(serde_json::Value::deserialize(deserializer)?).map_err(D::Error::custom)
}

/// The array-or-one dispatch, over an already-extracted value.
///
/// Split from the `Deserializer` entry point so the optional form can inspect
/// the value for `null` first and still share this, rather than reimplementing
/// the dispatch and drifting from it.
fn from_edit_value(value: serde_json::Value) -> serde_json::Result<Vec<TextEdit>> {
    let value = unwrap_stringified_json(value);
    if value.is_array() {
        serde_json::from_value(value)
    } else {
        serde_json::from_value(value).map(|edit: TextEdit| vec![edit])
    }
}

/// A boolean that a model may have spelled as a string.
///
/// `"replace_all": "true"` was the single most common argument-shape rejection
/// left in a 20-trial sweep, appearing in both models tested. It is the same
/// double-encoding that produces a stringified `edits` array, and the same
/// trade applies: the intent is not in doubt, and refusing costs a round trip.
/// An explicit `null` means the field was not supplied, so it takes the default
/// rather than becoming `invalid type: null, expected a boolean`.
///
/// Anything that is not recognisably a boolean is still refused — the point is
/// to accept a different *encoding* of a true or false, not to coerce arbitrary
/// values into one.
fn lenient_bool<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Bool(value) => Ok(value),
        serde_json::Value::Null => Ok(false),
        serde_json::Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Ok(true),
            "false" | "no" | "0" => Ok(false),
            _ => Err(D::Error::custom(format!(
                "expected a boolean, or a string spelling one; got {text:?}"
            ))),
        },
        other => Err(D::Error::custom(format!("expected a boolean; got {other}"))),
    }
}

/// Unwrap a container that arrived as a JSON *string*.
///
/// Small models double-encode nested arguments routinely — not occasionally.
/// One observed session sent all three files of a batch this way and had every
/// call rejected; another lost three turns to it and then stopped batching for
/// the rest of its run. The meaning is never in doubt, so accepting it is the
/// same trade the bare-object and camelCase leniencies already make.
///
/// Shared by `edits` and `files` rather than written twice: the first version
/// of this lived inline in `edits` only, and `files` — the newer field, and the
/// one a model reaches for on exactly the multi-file renames most likely to be
/// double-encoded — was left rejecting the shape its sibling accepted.
///
/// Only unwrapped when the string actually parses to a container. A string that
/// is merely malformed is returned untouched, so its error still names the
/// expected type rather than becoming a JSON parse error about an encoding the
/// caller did not know it had applied.
fn unwrap_stringified_json(value: serde_json::Value) -> serde_json::Value {
    if let Some(text) = value.as_str()
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text)
        && (parsed.is_array() || parsed.is_object())
    {
        return parsed;
    }
    value
}

/// The same leniency for the single-file `edits`, which became optional when
/// `files` arrived. `#[serde(default)]` alone would not reach the custom
/// deserializer, and `Option<Vec<TextEdit>>` deserialized directly would lose
/// the bare-object shape.
fn optional_one_or_many_edits<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<TextEdit>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // An explicit `null` means the same thing as omitting the field, and saying
    // so here is what lets `normalize_shape` answer with "edits is required
    // alongside absolute_path". Left to serde it becomes `invalid type: null,
    // expected struct TextEdit`, which describes the encoding rather than the
    // mistake — three calls in one session got exactly that.
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    from_edit_value(value).map(Some).map_err(D::Error::custom)
}

/// `files`, with the same string-unwrapping and the same null handling.
///
/// A bare object is accepted for one file, for the reason the single-edit shape
/// is: the request is unambiguous and rejecting it costs a whole round trip.
fn optional_files<'de, D>(deserializer: D) -> std::result::Result<Option<Vec<FileEdits>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = unwrap_stringified_json(serde_json::Value::deserialize(deserializer)?);
    if value.is_null() {
        return Ok(None);
    }
    if value.is_array() {
        serde_json::from_value(value).map_err(D::Error::custom)
    } else {
        serde_json::from_value(value)
            .map(|file: FileEdits| vec![file])
            .map_err(D::Error::custom)
    }
    .map(Some)
}

#[async_trait]
impl Tool for EditFileTool {
    fn description(&self) -> &'static str {
        "Atomically applies one or more disjoint text replacements to a regular UTF-8 file. \
         Pass edits as a non-empty array; each old_text must occur exactly once in the original \
         file and edits must not overlap. Prefer the smallest anchor that is still unique — a \
         single distinctive line beats a multi-line block, which is likelier to carry stale or \
         reindented context. For a rename, set replace_all: true on one hunk instead of \
         authoring a unique anchor per call site. Returns one unified diff."
    }

    /// Plain derived schema. A `oneOf` over the two request shapes was tried
    /// here and reverted; do not re-add it without new evidence.
    ///
    /// The reasoning was sound and the measurement disagreed. `files` forced
    /// `absolute_path` and `edits` to become optional, and three
    /// independently-optional properties invite a model to emit all of them
    /// with nulls; `required` cannot say "exactly one of two groups" and
    /// `oneOf` can. In a paired 10-trial sweep against the same fixture it made
    /// the metric it targeted worse — null-filled calls went 11 to 20, and the
    /// `{"files": null}` shape specifically went 2 to 7. The likely reading is
    /// that naming `files` as a co-equal branch made a model likelier to reach
    /// for it and then null it.
    ///
    /// What carried the improvement instead was the refusal text in
    /// `normalize_shape`, which hands back a literal call to copy. Schema hints
    /// are a guess about what a model attends to; the error message is read by
    /// definition.
    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(EditFileArgs))
            .expect("EditFileArgs schema is derived and cannot fail to serialize")
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: EditFileArgs = serde_json::from_str(raw_args)?;
        let (files, preview, expected_sha256) = normalize_shape(args)?;
        validate_digest(expected_sha256.as_deref())?;
        let mut requests = Vec::with_capacity(files.len());
        for file in files {
            requests.push(FileRequest {
                target: ctx.resolve_existing(&file.absolute_path)?,
                edits: file.edits,
            });
        }
        let ledger = ctx.read_ledger_handle();
        let changes = ctx.change_handle();
        let workspace = ctx.workspace_root.clone();
        let max_file_bytes = ctx.policy().max_file_bytes();
        // Every file this call will refresh the ledger for, not just the first.
        // No one path can stand for a batch, and recording only one left the
        // rest of the batch authorized after a trim removed the result that
        // showed their contents.
        let artifact_paths: Vec<String> = requests
            .iter()
            .map(|request| request.target.as_path().display().to_string())
            .collect();
        let report = tokio::task::spawn_blocking(move || {
            edit_batch(
                requests,
                workspace,
                expected_sha256,
                preview,
                max_file_bytes,
                ledger,
                changes,
            )
        })
        .await
        .context("edit_file worker failed")??;
        // This call refreshed the read ledger, so it must carry its artifacts
        // the way a whole-file read does: if a history trim elides this result,
        // `forget_call` needs them to drop the ledger entries. Without them the
        // gate keeps vouching for bytes the model can no longer see.
        Ok(ToolOutput {
            content: report,
            metadata: Some(ToolResultMetadata::many(artifact_paths)),
        })
    }
}

/// Collapse the two accepted request shapes into the one the worker runs on.
///
/// Classified once, here, rather than by asking `files.is_some()` at each of
/// the places that would otherwise need to know: a shape decided in one place
/// cannot be decided inconsistently in another.
fn normalize_shape(
    args: EditFileArgs,
) -> crate::tools::Result<(Vec<FileEdits>, bool, Option<String>)> {
    let EditFileArgs {
        absolute_path,
        files,
        edits,
        expected_sha256,
        preview,
    } = args;
    let files = match (files, absolute_path, edits) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(anyhow::anyhow!(
                "pass either files (for a multi-file batch) or absolute_path plus edits (for one \
                 file), not both"
            )
            .into());
        }
        (Some(files), None, None) => {
            if files.is_empty() {
                return Err(anyhow::anyhow!("files must not be empty").into());
            }
            // `expected_sha256` names one file's revision and there is no one
            // file here. Silently ignoring it would mean a model believing it
            // had pinned a revision it had not.
            if expected_sha256.is_some() {
                return Err(anyhow::anyhow!(
                    "expected_sha256 applies to a single file; it cannot be combined with files"
                )
                .into());
            }
            files
        }
        (None, Some(absolute_path), Some(edits)) => vec![FileEdits {
            absolute_path,
            edits,
        }],
        (None, Some(path), None) => {
            return Err(anyhow::anyhow!(
                "edits is required alongside absolute_path, and was null or absent. To edit \
                 {path}, send edits as an array: \
                 [{{\"old_text\": \"...\", \"new_text\": \"...\"}}]"
            )
            .into());
        }
        (None, None, Some(_)) => {
            return Err(anyhow::anyhow!(
                "absolute_path is required alongside edits, and was null or absent. Add the path \
                 of the file these hunks belong to"
            )
            .into());
        }
        // Every field null or absent. Overwhelmingly this is a model filling in
        // the schema's optional properties with `null` rather than omitting
        // them — `{\"absolute_path\": null, \"edits\": null}` was the most
        // common shape rejection in a 20-trial sweep. The old message restated
        // the signature, which the model already had; what it needs is a
        // literal call to copy.
        (None, None, None) => {
            return Err(anyhow::anyhow!(
                "no edit was requested: absolute_path, edits and files were all null or absent. \
                 Send one file as {{\"absolute_path\": \"src/main.rs\", \"edits\": \
                 [{{\"old_text\": \"...\", \"new_text\": \"...\"}}]}}, or several as \
                 {{\"files\": [{{\"absolute_path\": \"...\", \"edits\": [...]}}]}}. Omit the \
                 fields you are not using rather than sending null."
            )
            .into());
        }
    };
    for file in &files {
        if file.edits.is_empty() {
            return Err(anyhow::anyhow!("edits must not be empty").into());
        }
    }
    Ok((files, preview, expected_sha256))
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

/// Occurrence line numbers echoed back on an ambiguous anchor. A one-line
/// anchor can match hundreds of times; the first few are what a model needs to
/// see the shape of the collision, and the count still states the rest.
const OCCURRENCE_ECHO_LIMIT: usize = 5;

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

/// Truncate an echoed span, marking that it happened in a way that cannot be
/// mistaken for file content.
///
/// Every caller presents the result as "the file actually reads: …" and then
/// tells the model to re-anchor on it, so a bare `…` was an invitation to paste
/// the ellipsis straight back into an `old_text` that then cannot match
/// anything. The marker therefore sits on its own line, in brackets, and says
/// what it is.
///
/// Cutting at a line boundary is the other half: a partial last line is text
/// the model can copy verbatim and still miss with, because it is not a line
/// the file contains. Only a span whose *first* line already exceeds the limit
/// falls back to a character-boundary cut, and that case says so.
fn elide(text: &str) -> String {
    if text.len() <= NEAR_MISS_ECHO_LIMIT {
        return text.to_string();
    }
    // Walk back to a char boundary *before* slicing. The limit is a byte count
    // and lands inside a multi-byte character often enough that one `é` in the
    // echoed span was already enough to panic this worker once.
    let mut window = NEAR_MISS_ECHO_LIMIT;
    while !text.is_char_boundary(window) {
        window -= 1;
    }
    // `rfind` over the window rather than `lines()`: the cut must land on a
    // byte offset that is both within budget and a real line break.
    if let Some(cut) = text[..window].rfind('\n') {
        let dropped = text[cut + 1..].lines().count();
        let plural = if dropped == 1 { "" } else { "s" };
        return format!(
            "{}\n[…truncated: {dropped} more line{plural} not shown. This bracketed line is a \
             marker, not file text — do not copy it into an anchor.]",
            &text[..cut]
        );
    }
    format!(
        "{}\n[…truncated mid-line. This bracketed line is a marker, not file text — do not copy \
         it into an anchor, and note the line above is incomplete.]",
        &text[..window]
    )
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

/// The unique span an anchor matches once whitespace is normalized, together
/// with the byte range it covers in `text`.
struct DriftedMatch {
    from: usize,
    to: usize,
}

/// Locate the anchor ignoring whitespace, but only when it is unambiguous.
///
/// Shared by the auto-apply path and the diagnostic that reports the drift when
/// auto-apply declines, so the two can never disagree about *where* the anchor
/// landed.
fn locate_drifted_anchor(text: &str, old_text: &str) -> Option<DriftedMatch> {
    let (normalized_text, origins) = normalize_whitespace(text);
    let (normalized_old, _) = normalize_whitespace(old_text);
    if normalized_old.is_empty() {
        return None;
    }
    let mut drifted = normalized_text.match_indices(&normalized_old);
    let (start, _) = drifted.next()?;
    if drifted.next().is_some() {
        return None;
    }
    let end = start + normalized_old.len();
    let from = origins[start];
    // Walk back over the indentation that normalization dropped.
    //
    // `normalize_whitespace` deletes whitespace runs at line edges, so a match
    // that begins at the first non-blank character of a line maps back to *that
    // character*, not to the start of the line. The span was then half a line
    // wide at its head: the file side arrived without its indentation while the
    // anchor side still carried its own, so the two could not be compared
    // line-for-line and a perfectly ordinary reindented block was refused.
    // Only whitespace is crossed, so this can never widen the span onto content.
    let line_start = text[..from].rfind('\n').map_or(0, |at| at + 1);
    let from = if text[line_start..from]
        .chars()
        .all(|ch| ch == ' ' || ch == '\t')
    {
        line_start
    } else {
        from
    };
    Some(DriftedMatch {
        from,
        // `origins` is indexed per normalized byte, so the entry just past the
        // match is the original offset where the match ends.
        to: origins.get(end).copied().unwrap_or(text.len()),
    })
}

/// How the file's indentation differs from the anchor's: the anchor's base
/// indentation, and the file's, where "base" is the indentation of the block's
/// first non-blank line.
///
/// Substitution rather than prefix arithmetic. The obvious model — one indent
/// is the other plus a prefix — cannot express the single most common drift
/// there is, a tab-indented file against a space-indented anchor, because
/// neither `"\t"` nor `"    "` is a prefix-extension of the other. It silently
/// refused every such block.
///
/// What must hold instead is that *relative* indentation inside the block is
/// identical on both sides; only the base moved. Anything else — interior
/// whitespace drift, or lines that shifted by differing amounts — is not a
/// reindentation, and [`reindentation`] returns `None` so the caller falls
/// back to the diagnostic.
#[derive(Debug, PartialEq, Eq)]
struct Reindent {
    anchor_base: String,
    file_base: String,
}

fn leading_whitespace(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Decide whether `matched` is `anchor` reindented, and by what.
///
/// Deliberately stricter than [`normalize_whitespace`], which also collapses
/// *interior* runs: an anchor whose interior spacing differs is not text the
/// model merely re-indented, it is text the model got wrong, and silently
/// editing that span would be applying an edit to something other than what was
/// asked for. Blank lines carry no indentation to compare, so they are skipped
/// rather than treated as a mismatch.
fn reindentation(matched: &str, anchor: &str) -> Option<Reindent> {
    let matched_lines: Vec<&str> = matched.lines().collect();
    let anchor_lines: Vec<&str> = anchor.lines().collect();
    if matched_lines.len() != anchor_lines.len() {
        return None;
    }
    let mut decided: Option<Reindent> = None;
    for (file_line, anchor_line) in matched_lines.iter().zip(&anchor_lines) {
        // Only the leading run may differ. `trim_end` because a trailing `\r`
        // or trailing spaces are not part of the indentation question, and
        // `canonicalize_line_endings` has already settled the terminator.
        if file_line.trim_start().trim_end() != anchor_line.trim_start().trim_end() {
            return None;
        }
        // A blank line has no indentation to compare. Counting it as a line
        // that moved by nothing makes an ordinary block look like two different
        // shifts, and refuses it.
        if file_line.trim().is_empty() {
            continue;
        }
        let (file_indent, anchor_indent) = (
            leading_whitespace(file_line),
            leading_whitespace(anchor_line),
        );
        match &decided {
            // The first non-blank line fixes the two bases.
            None => {
                decided = Some(Reindent {
                    anchor_base: anchor_indent.to_string(),
                    file_base: file_indent.to_string(),
                });
            }
            // Every later line must sit at the same depth *relative* to its own
            // base as its counterpart does. That is what makes this one
            // reindentation rather than a coincidence of two.
            Some(step) => {
                let anchor_relative = anchor_indent.strip_prefix(step.anchor_base.as_str())?;
                let file_relative = file_indent.strip_prefix(step.file_base.as_str())?;
                if anchor_relative != file_relative {
                    return None;
                }
            }
        }
    }
    decided
}

/// Apply the file's own indentation to the replacement text.
///
/// Without this the auto-apply path would splice the model's indentation into a
/// span the model demonstrably had the indentation wrong for — turning a
/// recovered round trip into a corrupted block, which is worse than the
/// rejection it replaces. Blank lines are left alone: trailing indentation on
/// an otherwise empty line is whitespace noise no formatter wants.
fn transfer_indentation(new_text: &str, step: &Reindent) -> Option<String> {
    let mut out = String::with_capacity(new_text.len());
    let mut lines = new_text.split_inclusive('\n');
    for line in lines.by_ref() {
        let (body, terminator) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        if body.trim().is_empty() {
            out.push_str(line);
            continue;
        }
        // Every non-blank line must actually sit at or below the anchor's base
        // indentation. One that does not is not part of the block the base was
        // measured from, and guessing there would silently move code between
        // nesting levels.
        out.push_str(&step.file_base);
        out.push_str(body.strip_prefix(step.anchor_base.as_str())?);
        out.push_str(terminator);
    }
    Some(out)
}

/// Bracket and quote nesting, counted so an edit can be compared against the
/// file it started from.
///
/// A *delta*, never an absolute judgement: plenty of perfectly good files are
/// unbalanced by this measure — a snippet in a doc comment, a Rust lifetime
/// `'a` read as an open quote, a `<` that is a comparison. Reporting those
/// would be noise on every edit to such a file. Reporting that an edit *made*
/// the count worse is a signal, because the model just wrote the thing that
/// changed it.
///
/// Language-agnostic on purpose: this crate has no parser, and a check that
/// works on every file the tool can edit is worth more here than a precise one
/// that covers a single language in a polyglot repo.
#[derive(Debug, Default, PartialEq, Eq)]
struct Balance {
    round: i64,
    square: i64,
    curly: i64,
    /// Odd counts, not depths — quotes do not nest.
    double_quotes: u64,
    backticks: u64,
}

impl Balance {
    fn of(text: &str) -> Self {
        let mut balance = Balance::default();
        for ch in text.chars() {
            match ch {
                '(' => balance.round += 1,
                ')' => balance.round -= 1,
                '[' => balance.square += 1,
                ']' => balance.square -= 1,
                '{' => balance.curly += 1,
                '}' => balance.curly -= 1,
                '"' => balance.double_quotes += 1,
                '`' => balance.backticks += 1,
                _ => {}
            }
        }
        balance
    }

    /// Names of the delimiters this edit left *less* balanced than it found
    /// them. Empty is the overwhelmingly common case.
    fn regressions_from(&self, before: &Balance) -> Vec<&'static str> {
        let mut worse = Vec::new();
        let mut check = |name, before: i64, after: i64| {
            if after.abs() > before.abs() {
                worse.push(name);
            }
        };
        check("parentheses", before.round, self.round);
        check("square brackets", before.square, self.square);
        check("braces", before.curly, self.curly);
        // Parity, not magnitude: an edit adding two quotes keeps the file
        // balanced, and only a flip from even to odd is evidence of a
        // half-written string.
        if self.double_quotes % 2 != before.double_quotes % 2 {
            worse.push("double quotes");
        }
        if self.backticks % 2 != before.backticks % 2 {
            worse.push("backticks");
        }
        worse
    }
}

/// Codepoints named in a [`Rejection::Confusable`] before the list is cut.
/// Enough to see the pattern; a model that fixes three of them fixes the rest.
const CONFUSABLE_ECHO_LIMIT: usize = 3;

/// Fold a character to the ASCII one it is indistinguishable from on screen.
///
/// Deliberately a small closed table rather than a Unicode confusables crate:
/// these are the ones that actually reach a text-editing tool, because they are
/// what word processors, rendered documentation, and terminal output substitute
/// into text a model then copies into an anchor. Returns `None` for a character
/// that is not a look-alike, which is the overwhelming majority.
fn fold_confusable(ch: char) -> Option<char> {
    Some(match ch {
        // Space-like. NBSP is the common one: it survives a copy out of
        // rendered output and is invisible everywhere.
        '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{2000}'..='\u{200A}' | '\u{3000}' => ' ',
        // Zero-width, and the BOM in its zero-width-no-break-space role. These
        // fold to nothing rather than to a character, handled by the caller.
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' => return None,
        '\u{2018}' | '\u{2019}' | '\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201F}' | '\u{2033}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2044}' => '/',
        '\u{037E}' => ';',
        '\u{00B7}' | '\u{2027}' => '.',
        // Cyrillic and Greek letters that are pixel-identical to Latin ones in
        // every monospace font.
        '\u{0410}' => 'A',
        '\u{0412}' => 'B',
        '\u{0415}' | '\u{0395}' => 'E',
        '\u{041A}' | '\u{039A}' => 'K',
        '\u{041C}' | '\u{039C}' => 'M',
        '\u{041D}' | '\u{0397}' => 'H',
        '\u{041E}' | '\u{039F}' => 'O',
        '\u{0420}' | '\u{03A1}' => 'P',
        '\u{0421}' => 'C',
        '\u{0422}' | '\u{03A4}' => 'T',
        '\u{0425}' | '\u{03A7}' => 'X',
        '\u{0430}' => 'a',
        '\u{0435}' => 'e',
        '\u{043E}' => 'o',
        '\u{0440}' => 'p',
        '\u{0441}' => 'c',
        '\u{0443}' => 'y',
        '\u{0445}' => 'x',
        _ => return Some(ch),
    })
}

/// Zero-width characters vanish; look-alikes fold; everything else is itself.
///
/// Returns the folded text alongside a map from each of its byte offsets back
/// to the offset it came from, which is what lets a fold-match be reported
/// against the real span in the file. Folding is per character, so the map is
/// exact — unlike the length of the folded string, which is not the original's.
fn fold_confusables(text: &str) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(text.len());
    let mut origins = Vec::with_capacity(text.len());
    for (offset, ch) in text.char_indices() {
        let Some(replacement) = fold_confusable(ch) else {
            continue;
        };
        let before = folded.len();
        folded.push(replacement);
        origins.resize(before + replacement.len_utf8(), offset);
    }
    (folded, origins)
}

/// Describe how two spans that fold alike actually differ, anchor side first.
///
/// Walks both in parallel, skipping the zero-width characters that folding
/// dropped, so each surviving pair is a genuine correspondence. Reports at most
/// [`CONFUSABLE_ECHO_LIMIT`] distinct differences: a model that fixes three
/// fixes the rest.
fn describe_confusable_differences(anchor: &str, file_span: &str) -> Vec<String> {
    let zero_width = |ch: &char| fold_confusable(*ch).is_none();
    let mut anchor_chars = anchor.chars().peekable();
    let mut file_chars = file_span.chars().peekable();
    let mut differences: Vec<String> = Vec::new();
    loop {
        // Zero-width characters have no counterpart, so they are reported where
        // they sit rather than paired off against a real character.
        while anchor_chars.peek().is_some_and(zero_width) {
            let ch = anchor_chars.next().expect("peeked");
            push_unique(
                &mut differences,
                format!(
                    "your anchor has U+{:04X}, a zero-width character the file does not have",
                    ch as u32
                ),
            );
        }
        while file_chars.peek().is_some_and(zero_width) {
            let ch = file_chars.next().expect("peeked");
            push_unique(
                &mut differences,
                format!(
                    "the file has U+{:04X}, a zero-width character your anchor does not have",
                    ch as u32
                ),
            );
        }
        match (anchor_chars.next(), file_chars.next()) {
            (Some(from_anchor), Some(from_file)) if from_anchor != from_file => push_unique(
                &mut differences,
                format!(
                    "your anchor has U+{:04X} ('{}') where the file has U+{:04X} ('{}')",
                    from_anchor as u32,
                    from_anchor.escape_debug(),
                    from_file as u32,
                    from_file.escape_debug()
                ),
            ),
            (Some(_), Some(_)) => {}
            _ => break,
        }
    }
    differences.truncate(CONFUSABLE_ECHO_LIMIT);
    differences
}

fn push_unique(differences: &mut Vec<String>, described: String) {
    if !differences.contains(&described) {
        differences.push(described);
    }
}

/// Probe for an anchor that differs from the file only in characters that
/// render identically.
///
/// This failure is uniquely unrecoverable without help: every other rejection
/// can be resolved by re-reading the file, but here the anchor and the file
/// *look* the same, so a model re-reads, sees no difference, and re-sends the
/// same bytes. Naming the codepoints is the only escape.
fn explain_confusable_anchor(text: &str, old_text: &str, index: usize) -> Option<Rejection> {
    let (folded_old, _) = fold_confusables(old_text);
    let (folded_text, origins) = fold_confusables(text);
    // Neither side carries a look-alike, so folding changed nothing and a
    // fold-match would just be the exact match the caller already ruled out.
    //
    // Testing *both* sides is the whole point. An earlier version tested only
    // the anchor and returned here whenever the anchor was clean — which is the
    // common case, not the rare one: models type ASCII, and it is files that
    // acquire non-breaking spaces and curly quotes from editors, documentation,
    // and paste. A live session hit exactly that, got a bare "not found", and
    // spent six turns guessing at the whitespace.
    if folded_old == old_text && folded_text == text {
        return None;
    }
    let mut hits = folded_text.match_indices(&folded_old);
    let (at, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    // Mapped back through `origins`, not measured on the folded text: dropping
    // a zero-width character shifts every offset after it, so the folded
    // offsets are not the file's.
    let from = origins[at];
    let to = origins
        .get(at + folded_old.len())
        .copied()
        .unwrap_or(text.len());
    Some(Rejection::Confusable {
        index,
        first_line: line_of(text, from),
        differences: describe_confusable_differences(old_text, &text[from..to]),
    })
}

/// Explain a zero-match anchor. The bare "not found" is a shrug: it cannot tell
/// an already-applied hunk from reindented context from text that is genuinely
/// gone, and a model that cannot tell them apart re-guesses instead of
/// recovering. Probe the two recoverable causes before falling back.
fn explain_missing_anchor(text: &str, old_text: &str, new_text: &str, index: usize) -> Rejection {
    // Drift is probed first, ahead of the already-applied probe below, because
    // when both would fire it is the strictly more informative answer: it names
    // an exact span and echoes real file text to re-anchor on, where
    // already-applied only asserts a conclusion. A deletion hunk that had
    // merely been reindented used to be reported as applied.
    if let Some(DriftedMatch { from, to }) = locate_drifted_anchor(text, old_text) {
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

    // An occurrence of `new_text` that is also contained in `old_text` proves
    // nothing: for a deletion hunk — `new_text` a substring of `old_text` —
    // that string is still sitting in the *unedited* file at the anchor site,
    // exactly once. Reporting "already applied" there tells a model its work
    // landed when nothing was written, and the stated recovery is to drop the
    // hunk. Guard on containment and fall through instead.
    //
    // The empty-`new_text` case is already safe and must stay so:
    // `"".match_indices("")` yields a match at every position, so the second
    // `next()` is `Some` and the probe declines. Special-casing empty
    // `new_text` would reintroduce exactly the defect this guard removes.
    if !old_text.contains(new_text) {
        let mut applied = text.match_indices(new_text);
        if let Some((at, _)) = applied.next()
            && applied.next().is_none()
        {
            return Rejection::AlreadyApplied {
                index,
                line: line_of(text, at),
            };
        }
    }

    // Ahead of the partial-anchor probe: both can fire on the same anchor, and
    // this one names the actual cause where that one only says "the block
    // around your first line differs" — which, for a difference the model
    // cannot see, sends it re-reading to no purpose.
    if let Some(confusable) = explain_confusable_anchor(text, old_text, index) {
        return confusable;
    }

    if let Some(partial) = explain_partial_anchor(text, old_text, index) {
        return partial;
    }

    Rejection::Absent { index }
}

/// Last resort before the bare "not found": if the anchor's first meaningful
/// line still exists uniquely, the model is looking at the right place with the
/// wrong text, and echoing what is actually there is what lets it re-anchor.
/// Zero or several occurrences prove nothing, so `Absent` stands.
fn explain_partial_anchor(text: &str, old_text: &str, index: usize) -> Option<Rejection> {
    // Leading blank lines are skipped to find the needle, so the count of what
    // remains has to be skipped past too. Counting all of `old_text`'s lines
    // overshot the echoed span by exactly the number of blanks dropped here,
    // and the message called the needle "its first line" when it was not.
    let mut remaining = old_text.lines().skip_while(|line| line.trim().is_empty());
    let needle = remaining.next().map(str::trim)?;
    let span = 1 + remaining.count();
    let mut hits = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.trim() == needle);
    let (first_index, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    // Echo as many lines as the anchor claimed from the needle on, so the model
    // sees the whole region it was wrong about rather than one line of it.
    let actual = text
        .lines()
        .skip(first_index)
        .take(span)
        .collect::<Vec<_>>()
        .join("\n");
    let first_line = first_index + 1;
    Some(Rejection::PartialAnchor {
        index,
        first_line,
        // Clamped to the file: an anchor may claim more lines than remain.
        last_line: first_line + actual.lines().count().saturating_sub(1),
        actual: elide(&actual),
    })
}

/// One hunk's match: the byte range it claims and what replaces it.
///
/// A named struct rather than the `(usize, usize, Cow<str>, usize)` this was:
/// the overlap scan reads four fields of two spans at once, and `span.3` versus
/// `other.0` is unreadable at exactly the point where confusing an offset for a
/// batch index silently mis-reports which hunks collided.
///
/// One `replace_all` hunk produces several of these, all carrying the same
/// `edit_index` — which is why the reusable-hunk list dedups.
#[derive(Debug)]
struct ResolvedSpan<'a> {
    /// Byte offset where the match starts, in the canonicalized text.
    start: usize,
    /// Byte offset one past its end.
    end: usize,
    /// The text to splice in, owned only when reindentation rewrote it.
    replacement: Cow<'a, str>,
    /// Which entry of the caller's `edits` array produced this span.
    edit_index: usize,
}

/// One file and the hunks aimed at it, with the path already resolved.
#[derive(Debug)]
struct FileRequest {
    target: WorkspacePath,
    edits: Vec<TextEdit>,
}

/// A resolved edit that has touched nothing yet: the spliced result, plus what
/// the commit phase and the report both need.
struct FilePlan {
    target: WorkspacePath,
    permissions: fs::Permissions,
    /// The bytes the spans were resolved against. Guards the rename and is the
    /// pre-image the change ledger records against.
    previous: String,
    found: String,
    output: String,
    replacement_count: usize,
    normalized: Vec<usize>,
    structure_warning: Option<String>,
}

/// Resolve and splice every file, then commit them together.
///
/// The phases are separated so that a failure in the *last* file's anchors
/// leaves the first file untouched. Without that, a cross-file rename could
/// half-apply and the model would have to detect which half.
fn edit_batch(
    requests: Vec<FileRequest>,
    workspace: PathBuf,
    expected_sha256: Option<String>,
    preview: bool,
    limit: usize,
    ledger: ReadLedgerHandle,
    changes: ChangeLedgerHandle,
) -> Result<String> {
    // Locked in path order, not request order. Two concurrent batches naming
    // the same two files in opposite orders would otherwise each hold what the
    // other waits for; a total order over the paths makes that deadlock
    // unrepresentable. The guards live until this function returns.
    let mut ordered: Vec<&WorkspacePath> = requests.iter().map(|request| &request.target).collect();
    ordered.sort_unstable_by(|left, right| left.as_path().cmp(right.as_path()));
    // Checked *here*, in the function that would otherwise hang, and not in the
    // caller that assembles the batch.
    //
    // `mutation_lock` returns the same non-reentrant mutex for a given path, so
    // a batch naming one file twice locks it twice on this thread and deadlocks
    // — no error, no timeout, the worker simply never returns. That is a far
    // worse failure than the one the duplicate itself would cause (two entries
    // each resolve against the pre-image and then splice over one another, so
    // the second rename silently discards the first entry's edits). This check
    // guarded only the second problem while it lived one layer up in `execute`,
    // and removing it there — as a mutation test did — hung the suite rather
    // than failing it. Sorted, so duplicates are adjacent.
    if let Some(pair) = ordered.windows(2).find(|pair| pair[0] == pair[1]) {
        anyhow::bail!(
            "{} appears twice in files; put all of its hunks in one entry",
            pair[0].as_path().display()
        );
    }
    // Deduplicated even though the check above has already refused the only
    // input that could produce a duplicate. The two guards answer different
    // questions and must not be collapsed into one: the check is about
    // *correctness* (two entries splice over each other, so the second rename
    // discards the first), and this is about *liveness*. Removing the check
    // should cost a wrong answer, not a hung worker — and it did hang, on the
    // mutation that removed it, because a lock taken twice on one thread never
    // returns. Liveness by construction, correctness by check.
    ordered.dedup_by(|left, right| left.as_path() == right.as_path());
    let locks: Vec<_> = ordered
        .iter()
        .map(|target| mutation_lock(target.as_path()))
        .collect();
    let mut guards = Vec::with_capacity(locks.len());
    for lock in &locks {
        guards.push(
            lock.lock()
                .map_err(|_| anyhow::anyhow!("mutation lock poisoned"))?,
        );
    }

    let single_file = requests.len() == 1;
    let mut plans = Vec::with_capacity(requests.len());
    for request in requests {
        // `expected_sha256` is rejected alongside `files`, so it can only ever
        // belong to the one file in a single-file batch.
        plans.push(plan_file(
            request,
            &workspace,
            expected_sha256.as_deref(),
            limit,
            &ledger,
            single_file,
        )?);
    }

    if preview {
        return Ok(batch_report(&plans, |plan| {
            preview_report(
                &plan.target,
                &workspace,
                &plan.previous,
                &plan.output,
                plan.replacement_count,
                &plan.normalized,
                plan.structure_warning.as_deref(),
            )
        }));
    }

    // Stage every file before renaming any. Everything that can fail — writing
    // the temporary, fsyncing it, revalidating the path, re-checking the
    // digest — happens here, so a batch that is going to fail fails with the
    // filesystem still untouched.
    let mut staged = Vec::with_capacity(plans.len());
    for plan in &plans {
        staged.push(stage(
            plan.target.as_path(),
            plan.output.as_bytes(),
            Some(plan.permissions.clone()),
            false,
            &workspace,
            Some(&plan.found),
        )?);
    }
    commit_all(staged)?;

    for plan in &plans {
        // Recorded here, still holding the mutation locks, as a cumulative
        // change against the session floor (the pre-session content that
        // `previous` holds).
        record_change(
            changes.clone(),
            &plan.target,
            &plan.previous,
            ChangeKind::Modified,
            &plan.output,
        );
        // Refreshed before the locks are released, for the same reason the
        // checks above happen under them: the model held the pre-image and
        // authored the diff, so it knows the post-image as well as a read would
        // have told it, and a chain of edits needs exactly one read at the
        // front.
        //
        // `Carried`, not `Whole`: the model knows the post-image exactly as
        // well as it knew the pre-image, and no better. An edit anchored inside
        // a window from a ranged read leaves the rest of the file as unseen as
        // it was.
        ledger.note_read(
            &plan.target,
            sha256_bytes(plan.output.as_bytes()),
            plan.output.lines().count(),
            // `found` is the digest of the bytes this edit actually read, which
            // is not necessarily what the ledger holds: `expected_sha256` can
            // satisfy the trust gate for content the session never saw.
            ReadEvidence::Carried {
                pre_image: &plan.found,
            },
        );
    }
    drop(guards);

    Ok(batch_report(&plans, |plan| {
        mutation_report(
            "edit",
            &plan.target,
            &workspace,
            &plan.previous,
            &plan.output,
            extra_report_fields(
                plan.replacement_count,
                &plan.normalized,
                plan.structure_warning.as_deref(),
            ),
        )
    }))
}

/// One file's report verbatim, or an envelope naming every file in the batch.
///
/// The single-file shape's report is unchanged byte-for-byte: `files` is an
/// addition, and a caller that never uses it must not have to learn a new
/// result format to keep working.
fn batch_report(plans: &[FilePlan], render: impl Fn(&FilePlan) -> String) -> String {
    if let [only] = plans {
        return render(only);
    }
    let files: Vec<serde_json::Value> = plans
        .iter()
        .map(|plan| {
            let rendered = render(plan);
            serde_json::from_str(&rendered).unwrap_or_else(|error| {
                // `render` builds its string with `serde_json`, so this is an
                // internal invariant break rather than bad input. Reporting the
                // file as `{}` would tell the model nothing changed for a file
                // that was in fact written, so say which file lost its report.
                tracing::warn!(
                    path = %plan.target.as_path().display(),
                    %error,
                    "edit_file could not parse a per-file report; the batch envelope will name \
                     the file without its diff"
                );
                serde_json::json!({
                    "path": plan.target.as_path().display().to_string(),
                    "report_unavailable": error.to_string(),
                })
            })
        })
        .collect();
    let replacements: usize = plans.iter().map(|plan| plan.replacement_count).sum();
    serde_json::json!({
        "operation": "edit",
        "file_count": plans.len(),
        "replacement_count": replacements,
        "files": files,
    })
    .to_string()
}

fn plan_file(
    request: FileRequest,
    workspace: &std::path::Path,
    expected_sha256: Option<&str>,
    limit: usize,
    ledger: &ReadLedgerHandle,
    single_file: bool,
) -> Result<FilePlan> {
    let FileRequest { target, edits } = request;
    let workspace = workspace.to_path_buf();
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
    let previous = ledger.previous_read(&target);
    let recorded = previous.as_ref().map(|record| record.digest.clone());
    // `visible` is the ledger's own record of whether the bytes were ever shown
    // to the model. Discarding it here is what silently let a ranged read
    // authorize an edit as though the whole file had been seen; the trust table
    // still allows it, but now as a named state rather than by omission.
    let visible = previous.as_ref().is_some_and(|record| record.visible);
    check_expected_digest_preflight(&target, expected_sha256, recorded.as_deref())?;
    let bytes = fs::read(&target)?;
    let text = std::str::from_utf8(&bytes).context("edit_file supports UTF-8 text files only")?;
    let found = sha256_bytes(&bytes);
    let known = Trust::from_ledger(recorded, visible);
    let window_only = known.window_only();
    match trust::verdict(&known, &found, expected_sha256.is_some()) {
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
                Rejection::NeverRead.render(&target, window_only),
                target.as_path().display().to_string(),
            ));
        }
        Verdict::Stale { read } => anyhow::bail!(
            Rejection::Stale {
                read,
                found: found.clone(),
            }
            .render(&target, window_only)
        ),
    }
    let ending = dominant_line_ending(text);
    let mut diagnostics = Vec::new();
    let mut resolved = Vec::with_capacity(edits.len());
    // Hunks whose anchor matched only after whitespace normalization. Reported
    // back so the caller can see the tool applied its edit to a span it did not
    // name byte-for-byte; silently doing that is how a fuzzy matcher becomes
    // untrustworthy.
    let mut normalized: Vec<usize> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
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
        let mut matches = text.match_indices(old_text.as_ref()).map(|(at, _)| at);
        let Some(start) = matches.next() else {
            // The anchor missed exactly. Before rejecting, try the one drift
            // that is recoverable without asking the model anything: an anchor
            // that is unique once whitespace is normalized, and differs from
            // the file only by a uniform reindentation. The span is unambiguous
            // and the pre-image digest still pins the revision, so refusing
            // here bought nothing but a round trip — and this is the single
            // most common anchor failure there is.
            if let Some(span) = locate_drifted_anchor(text, old_text.as_ref())
                && let Some(step) = reindentation(&text[span.from..span.to], old_text.as_ref())
                && let Some(adjusted) = transfer_indentation(new_text.as_ref(), &step)
            {
                normalized.push(index);
                resolved.push(ResolvedSpan {
                    start: span.from,
                    end: span.to,
                    replacement: Cow::Owned(adjusted),
                    edit_index: index,
                });
                continue;
            }
            diagnostics.push(explain_missing_anchor(
                text,
                old_text.as_ref(),
                new_text.as_ref(),
                index,
            ));
            continue;
        };
        // Offsets, not a bare count: "occurs 4 times" tells a model to widen
        // its anchor without telling it what distinguishes the sites, so it
        // widens by guessing and re-collides. Collected in full because the
        // count must stay exact even though only the first few are echoed.
        let mut offsets = vec![start];
        offsets.extend(matches);
        if offsets.len() > 1 && !edit.replace_all {
            diagnostics.push(Rejection::Ambiguous {
                index,
                occurrences: offsets.len(),
                lines: offsets
                    .iter()
                    .take(OCCURRENCE_ECHO_LIMIT)
                    .map(|at| line_of(text, *at))
                    .collect(),
            });
            continue;
        }
        // One hunk, one span, unless `replace_all` — in which case every
        // occurrence becomes its own span carrying the same batch index.
        // `match_indices` yields non-overlapping matches, so these spans are
        // disjoint by construction and the overlap check below only has to
        // consider spans from *different* hunks.
        for at in offsets {
            resolved.push(ResolvedSpan {
                start: at,
                end: at + old_text.len(),
                replacement: new_text.clone(),
                edit_index: index,
            });
        }
    }
    resolved.sort_unstable_by_key(|span| span.start);
    // Every overlapping pair, not just adjacent ones. `windows(2)` detects that
    // *an* overlap exists — if two spans overlap, so does some adjacent pair —
    // but it reports only one of them, so a batch where one long hunk swallows
    // two others named a single victim and left the caller to rediscover the
    // rest one retry at a time. That contradicts the whole point of collecting
    // diagnostics. Quadratic, over an edit batch that is a handful of entries.
    let mut entangled: Vec<usize> = Vec::new();
    for (position, span) in resolved.iter().enumerate() {
        for other in resolved.iter().skip(position + 1) {
            // Sorted by start, so once a later span begins at or after this
            // one ends, no span after it can overlap either.
            if other.start >= span.end {
                break;
            }
            // No same-hunk guard is needed, and one was removed from here:
            // `match_indices` yields non-overlapping matches, so a
            // `replace_all` hunk's spans are disjoint by construction and a
            // later one always starts at or after the previous one ends —
            // caught by the `break` above. A guard against equal indices was
            // unreachable, and no mutation of it could fail a test.
            //
            // Both sides matched the file, but neither is re-sendable as it
            // stands, so they are excluded from the resolved list below.
            entangled.push(span.edit_index);
            entangled.push(other.edit_index);
            // Named low-index-first. Overlap is symmetric, and `resolved` is
            // ordered by file offset, so without this the same pair of hunks
            // arrives as both `{0, 1}` and `{1, 0}` — two values that are not
            // equal and so defeat the deduplication below.
            let (first, second) = (
                span.edit_index.min(other.edit_index),
                span.edit_index.max(other.edit_index),
            );
            let overlap = Rejection::Overlap { first, second };
            // A `replace_all` hunk contributes many spans, so the same pair of
            // hunks can collide repeatedly. Saying so once is informative;
            // saying so eleven times buries the other diagnostics.
            if !diagnostics.contains(&overlap) {
                diagnostics.push(overlap);
            }
        }
    }
    if !diagnostics.is_empty() {
        // Counted by variant, not logged as prose. Six changes shipped to this
        // tool to reduce model friction and nothing measured which of them
        // fired: this is how the next such change gets evidence instead of an
        // argument, and how a regression in a rejection path shows up without
        // waiting for a test to be written for it.
        for rejection in &diagnostics {
            tracing::info!(
                target: "pluto::tools::edit",
                rejection = rejection.kind(),
                path = %target.as_path().display(),
                "edit_file hunk rejected"
            );
        }
        let mut message = diagnostics
            .iter()
            .map(|rejection| rejection.render(&target, window_only))
            .collect::<Vec<_>>()
            .join("\n");
        // Which hunks *did* resolve is already known here and used to be
        // thrown away, so a five-hunk batch with one bad anchor came back
        // naming one failure and the model re-derived the other four. This is
        // not a `Rejection`: it refuses nothing and has no recovery sentence,
        // so putting it in that enum would need a variant that breaks its
        // invariant. Nothing was written — the batch is still atomic — so the
        // guidance is to re-send these unchanged, not to omit them.
        // Sorted by batch index rather than by file offset: `resolved` is in
        // span order by now, and a model reading its own request back wants the
        // order it sent.
        let mut reusable = resolved
            .iter()
            .map(|span| span.edit_index)
            .filter(|index| !entangled.contains(index))
            .collect::<Vec<_>>();
        reusable.sort_unstable();
        // A `replace_all` hunk resolved to several spans and so appears once
        // per span; it is still one entry in the caller's batch.
        reusable.dedup();
        if !reusable.is_empty() {
            let indices = reusable
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            // Qualified by file in a multi-file batch: "edits[0, 2] resolved
            // cleanly" is unreadable when three files each have an edits[0],
            // and a model acting on the unqualified sentence would re-send the
            // wrong file's hunks.
            // "anywhere" only when there is more than one file for it to mean
            // anything about; on a single-file batch it reads as if something
            // elsewhere might have been at risk.
            let (scope, breadth) = if single_file {
                (String::new(), "")
            } else {
                (format!(" for {}", target.as_path().display()), " anywhere")
            };
            message.push_str(&format!(
                "\nNothing was written{breadth}. edits[{indices}]{scope} resolved cleanly and can \
                 be re-sent unchanged; only the hunks named above need correcting."
            ));
        }
        anyhow::bail!(message);
    }
    // Only disjoint spans reach this point, so their removed bytes cannot sum
    // past the original file length. Computing capacity earlier lets overlaps
    // masquerade as arithmetic underflow and suppresses their diagnostics.
    let final_size = resolved.iter().try_fold(text.len(), |size, span| {
        size.checked_sub(span.end - span.start)
            .and_then(|size| size.checked_add(span.replacement.len()))
    });
    let final_size = final_size.context("final file size overflow")?;
    // Spans, not hunks: a `replace_all` hunk that hit six call sites performed
    // six replacements, and that is the number the caller needs to check its
    // rename against. These agreed before `replace_all` existed.
    let replacement_count = resolved.len();
    let mut output = String::with_capacity(final_size);
    let mut cursor = 0;
    for span in resolved {
        output.push_str(&text[cursor..span.start]);
        output.push_str(span.replacement.as_ref());
        cursor = span.end;
    }
    output.push_str(&text[cursor..]);
    ensure!(
        output.len() <= limit,
        "final file exceeds maximum size of {limit} bytes"
    );
    // Reported, never enforced. This tool has no parser and cannot know the
    // edit is wrong — only that the model just moved a delimiter count in the
    // direction that a half-applied edit moves it. Refusing on that would block
    // legitimate work (deleting an opening brace and its closer in two hunks is
    // fine, and staged refactors are routine); staying silent would let the
    // model find out three edits later.
    let imbalance = Balance::of(&output).regressions_from(&Balance::of(text));
    let structure_warning = (!imbalance.is_empty()).then(|| {
        format!(
            "This edit left {} less balanced than it found them. Nothing was blocked and the \
             edit may well be correct — a staged refactor looks like this — but if it was not \
             intended, fix it now rather than after the next edit.",
            imbalance.join(" and ")
        )
    });
    if structure_warning.is_some() {
        tracing::info!(
            target: "pluto::tools::edit",
            path = %target.as_path().display(),
            delimiters = ?imbalance,
            "edit_file left delimiters less balanced"
        );
    }
    // Nothing above touched the file. Everything that writes — staging, the
    // rename, the change ledger, the read ledger — belongs to `edit_batch`,
    // which runs it only once *every* file in the batch has planned
    // successfully. That ordering is the whole of the cross-file atomicity
    // guarantee, so it must not be short-circuited back into this function.
    Ok(FilePlan {
        target,
        permissions: metadata.permissions(),
        previous: text.to_string(),
        found,
        output,
        replacement_count,
        normalized,
        structure_warning,
    })
}

/// The fields this tool adds to every [`mutation_report`], preview or not.
fn extra_report_fields(
    replacement_count: usize,
    normalized: &[usize],
    structure_warning: Option<&str>,
) -> serde_json::Value {
    let mut extra = serde_json::json!({ "replacement_count": replacement_count });
    if let Some(object) = extra.as_object_mut() {
        // Only when it happened. A field that reads `[]` on every successful
        // edit is a field a model learns to skip, and this one has to be read
        // on the rare call where it is not empty.
        if !normalized.is_empty() {
            object.insert(
                "whitespace_normalized".to_string(),
                serde_json::json!(normalized),
            );
            object.insert(
                "whitespace_normalized_note".to_string(),
                serde_json::json!(
                    "These hunks' old_text did not match byte-for-byte. They matched uniquely \
                     once whitespace was normalized, so they were applied to that span with the \
                     file's own indentation carried onto new_text. Check the diff."
                ),
            );
        }
        if let Some(warning) = structure_warning {
            object.insert("structure_warning".to_string(), serde_json::json!(warning));
        }
    }
    extra
}

/// A preview's report: the diff the edit *would* produce, with the fields that
/// would be lies attached to an unwritten file removed.
///
/// Built by hand rather than through [`mutation_report`] because that reports
/// `sha256` and `final_size` of a file on disk. Here there is no such file, and
/// a digest a model could pass back as `expected_sha256` for a revision that
/// does not exist is worse than no digest at all.
fn preview_report(
    target: &WorkspacePath,
    workspace: &std::path::Path,
    previous: &str,
    updated: &str,
    replacement_count: usize,
    normalized: &[usize],
    structure_warning: Option<&str>,
) -> String {
    let full = mutation_report(
        "preview",
        target,
        workspace,
        previous,
        updated,
        extra_report_fields(replacement_count, normalized, structure_warning),
    );
    // `mutation_report` builds `full` with `serde_json`, so a parse failure is
    // an internal invariant break. It must not degrade into an empty object: a
    // preview that loses its `written: false` marker reads as a report of a
    // write that never happened.
    let mut report: serde_json::Value = serde_json::from_str(&full).unwrap_or_else(|error| {
        tracing::warn!(
            path = %target.as_path().display(),
            %error,
            "edit_file could not parse its own preview report; emitting the preview marker alone"
        );
        serde_json::json!({
            "operation": "preview",
            "path": target.as_path().display().to_string(),
            "report_unavailable": error.to_string(),
        })
    });
    if let Some(object) = report.as_object_mut() {
        object.remove("sha256");
        object.remove("final_size");
        object.insert("written".to_string(), serde_json::json!(false));
        object.insert(
            "note".to_string(),
            serde_json::json!(
                "Preview only — the file is unchanged and this session has not been shown the \
                 post-image. Re-send the identical request without preview to apply it."
            ),
        );
    }
    report.to_string()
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

        // Assert *why* it is about to be allowed, not merely that it is. This
        // is a deliberate decision (item 6 of the friction plan): a
        // revision-only record authorizes the edit because anchors are
        // content-addressed and the digest still catches a concurrent change.
        // A future change that flips it to a refusal must fail here rather than
        // silently costing every windowed reader a whole-file re-read.
        // Keyed by the resolved path, which on a temporary directory is not the
        // path the test handed in.
        let resolved = ctx.resolve_existing(path.to_str().unwrap()).unwrap();
        let record = ctx
            .previous_read(resolved.as_path())
            .expect("revision recorded");
        assert!(
            !record.visible,
            "this read must record a revision without showing content"
        );
        assert_eq!(
            Trust::from_ledger(Some(record.digest), record.visible),
            Trust::Revision {
                digest: sha256_file(&path).unwrap()
            }
        );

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
        // Named, but on the resolved line rather than in a diagnostic: the
        // point of that line is that the model does not have to rediscover
        // which of its hunks were fine.
        assert!(
            error.contains("edits[1] resolved cleanly"),
            "the still-valid hunk must be reported as re-sendable: {error}"
        );
        assert!(
            !error.lines().any(|line| line.starts_with("edits[1]")),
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
        // Both routes out, and `replace_all` first: for the rename this test
        // models, widening two anchors by hand is the work it removes.
        assert!(error.contains("set replace_all: true"), "{error}");
        assert!(error.contains("extend old_text"), "{error}");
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

    /// A pure reindentation is applied, not rejected. This used to be a
    /// refusal, and it is the most common anchor failure there is: the span is
    /// unique, the digest still pins the revision, and the round trip bought
    /// nothing.
    ///
    /// The file indents with a tab and the anchor with spaces, so the assertion
    /// that matters is the *indentation of the result*: splicing the model's
    /// four spaces in would turn a recovered round trip into a corrupted line.
    #[tokio::test]
    async fn a_reindented_anchor_is_applied_with_the_files_own_indentation() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "fn main() {\n\tlet x = 1;\n}\n").unwrap();
        read_whole(&ctx, &path).await;

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "    let x = 1;", "new_text": "    let x = 2;" }]
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n\tlet x = 2;\n}\n",
            "the file's tab must survive the model's spaces"
        );
        // Applying a fuzzy match silently is how a fuzzy matcher stops being
        // trustworthy. It has to be on the record.
        assert_eq!(report["whitespace_normalized"], serde_json::json!([0]));
        assert!(
            report["whitespace_normalized_note"]
                .as_str()
                .is_some_and(|note| note.contains("did not match byte-for-byte")),
            "{report}"
        );
    }

    /// The other half: interior whitespace is not indentation, and an anchor
    /// that disagrees with the file *inside* a line is text the model got
    /// wrong rather than text it re-indented. That still refuses, with the
    /// near-miss echo it always had.
    #[tokio::test]
    async fn interior_whitespace_drift_is_still_refused_with_the_actual_line() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "fn main() {\n\tlet  x = 1;\n}\n").unwrap();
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
        assert!(error.contains("let  x = 1;"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// A block whose lines did not all move by the same amount is not one
    /// reindentation, and transferring "the" prefix would be inventing one.
    #[tokio::test]
    async fn a_non_uniform_indent_shift_is_refused_rather_than_guessed() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        // First line gained two spaces, second gained four.
        fs::write(&path, "  if x {\n        a();\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "if x {\n    a();\n",
                    "new_text": "if x {\n    b();\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("ignoring whitespace"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// Dedent, not just indent: the anchor carries a prefix the file lacks.
    #[tokio::test]
    async fn an_over_indented_anchor_is_dedented_onto_the_file() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "let x = 1;\nlet y = 2;\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "        let x = 1;\n        let y = 2;\n",
                    "new_text": "        let x = 3;\n        let y = 4;\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "let x = 3;\nlet y = 4;\n"
        );
    }

    /// A blank line inside a reindented block has no indentation to compare,
    /// so it must be skipped rather than counted as a line that moved by zero.
    ///
    /// Counting it makes the block look like two different shifts — `""` for
    /// the blank line and `"    "` for the rest — and the whole hunk is
    /// refused. Found by mutation: deleting the skip broke no test, because
    /// every reindentation case here was a solid block of code.
    #[tokio::test]
    async fn a_reindented_block_containing_a_blank_line_is_still_applied() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        // Indented with a tab; the blank line is genuinely empty, as a
        // formatter leaves it.
        fs::write(&path, "\tfirst();\n\n\tsecond();\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "    first();\n\n    second();\n",
                    "new_text": "    first();\n\n    third();\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\tfirst();\n\n\tthird();\n",
            "the blank line must stay blank and the tabs must survive"
        );
    }

    /// The relaxation is about *whitespace*, not about uniqueness. An anchor
    /// that normalizes onto two different places names neither.
    #[tokio::test]
    async fn an_ambiguous_normalized_anchor_is_not_auto_applied() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "\tcall();\n    call();\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        // Six spaces: deeper than either line, so it is not a substring of one
        // of them the way a shallower anchor would be, and the *only* route to
        // a match is normalization — which finds two.
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "      call();", "new_text": "      ring();" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(!error.contains("ignoring whitespace"), "{error}");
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
        assert!(
            !error.contains("first non-blank line occurs exactly once"),
            "{error}"
        );
    }

    /// The reported defect. A deletion hunk's `new_text` is a substring of its
    /// `old_text`, so it is still sitting in the *unedited* file — the
    /// already-applied probe used to see one occurrence of it and tell the
    /// model its work had landed and to drop the hunk. It had not: nothing was
    /// written, and a model acting on that advice overwrote a file from a stale
    /// read.
    #[tokio::test]
    async fn a_deletion_hunk_is_never_reported_as_already_applied() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "fn main() {\n    let x = 1;\n    log(y);\n}\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        // A deletion hunk — `new_text` is a prefix of `old_text` — whose anchor
        // is stale in its *second* line, so the exact match misses. `new_text`
        // is nonetheless sitting in the unedited file, exactly once, which is
        // the whole of the already-applied probe's evidence.
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "    let x = 1;\n    log(x);\n",
                    "new_text": "    let x = 1;\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(!error.contains("already applied"), "{error}");
        assert!(!error.contains("Omit this hunk"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// An empty `new_text` is the other deletion shape, and it is safe for a
    /// different reason: `"".match_indices("")` matches at every position, so
    /// the probe's uniqueness test declines on its own. Guarded here because a
    /// refactor that special-cases empty `new_text` reintroduces the defect
    /// above.
    #[tokio::test]
    async fn an_empty_replacement_is_not_reported_as_already_applied() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\nbeta\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "gamma\n", "new_text": "" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(!error.contains("already applied"), "{error}");
    }

    /// Both probes would fire; drift wins because it echoes real file text with
    /// an exact span, where already-applied only asserts a conclusion.
    #[tokio::test]
    async fn a_drifted_deletion_hunk_reports_drift_not_application() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        // Interior drift, not leading: a purely reindented anchor is a
        // *substring* of the wider-indented line and would match exactly.
        fs::write(&path, "fn main() {\n    let  x = 1;\n}\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "    let x = 1;\n",
                    "new_text": "    let x = 1;"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("ignoring whitespace"), "{error}");
        assert!(!error.contains("already applied"), "{error}");
    }

    /// A batch is only worth retrying if the model knows which parts to retry.
    /// The resolved hunks are known here and used to be discarded, so a model
    /// re-derived them one call at a time.
    #[tokio::test]
    async fn a_failed_batch_names_the_hunks_that_resolved() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "alpha", "new_text": "ALPHA" },
                    { "old_text": "nowhere", "new_text": "x" },
                    { "old_text": "gamma", "new_text": "GAMMA" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits[1]: old_text not found"), "{error}");
        assert!(error.contains("edits[0, 2] resolved cleanly"), "{error}");
        assert!(error.contains("Nothing was written"), "{error}");
    }

    #[tokio::test]
    async fn a_batch_with_nothing_resolved_makes_no_such_claim() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        for edits in [
            serde_json::json!([{ "old_text": "nowhere", "new_text": "x" }]),
            serde_json::json!([
                { "old_text": "nowhere", "new_text": "x" },
                { "old_text": "elsewhere", "new_text": "y" }
            ]),
        ] {
            let error = execute(
                &EditFileTool,
                serde_json::json!({ "absolute_path": path, "edits": edits }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(!error.contains("resolved cleanly"), "{error}");
        }
    }

    /// An overlapping hunk matched the file, but re-sending it unchanged is
    /// exactly what must not happen, so it is excluded from the resolved list.
    #[tokio::test]
    async fn overlapping_hunks_are_not_offered_as_re_sendable() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha beta gamma\ndelta\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "alpha beta", "new_text": "A" },
                    { "old_text": "beta gamma", "new_text": "B" },
                    { "old_text": "delta", "new_text": "D" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("overlap"), "{error}");
        assert!(error.contains("edits[2] resolved cleanly"), "{error}");
    }

    /// "Occurs 3 times" tells a model to widen without telling it what to widen
    /// against, so it widens by guessing and re-collides.
    #[tokio::test]
    async fn an_ambiguous_anchor_names_where_it_collides() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(&path, "x\nsame\ny\nsame\nz\nsame\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "same", "new_text": "other" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("occurs 3 times"), "{error}");
        assert!(error.contains("at lines 2, 4, 6"), "{error}");
        assert!(!error.contains("more"), "{error}");
    }

    #[tokio::test]
    async fn a_flood_of_occurrences_is_capped_and_counted() {
        let (root, ctx) = context(1 << 16, 1 << 16);
        let path = root.path().join("file");
        let body: String = std::iter::repeat_n("same\n", 40).collect();
        fs::write(&path, &body).unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "same", "new_text": "other" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("occurs 40 times"), "{error}");
        assert!(
            error.contains("at lines 1, 2, 3, 4, 5 and 35 more"),
            "{error}"
        );
    }

    /// Beyond whitespace drift, but the anchor's first line is still uniquely
    /// present: the model is looking at the right place with the wrong text,
    /// and the bare "not found" is what makes it re-emit a near-identical
    /// anchor instead of re-anchoring.
    #[tokio::test]
    async fn a_partly_stale_anchor_echoes_the_real_lines() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(
            &path,
            "fn render(&self) {\n    let theme = self.theme();\n    draw(theme);\n}\n",
        )
        .unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "fn render(&self) {\n    let theme = Theme::default();\n",
                    "new_text": "fn render(&self) {\n    let theme = Theme::dark();\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("first non-blank line occurs exactly once"),
            "{error}"
        );
        assert!(error.contains("Lines 1–2 actually read"), "{error}");
        assert!(error.contains("let theme = self.theme();"), "{error}");
        assert!(error.contains("Re-anchor on the text above"), "{error}");
    }

    /// The needle is the first *non-blank* line, so the count of lines to echo
    /// has to start from there too. Counting all of `old_text`'s lines
    /// overshoots the echoed span by exactly the number of leading blanks —
    /// quoting file text the anchor never claimed — and calls the needle "its
    /// first line" when it is not.
    #[tokio::test]
    async fn a_partial_anchor_with_leading_blank_lines_echoes_only_what_it_claimed() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(
            &path,
            "fn render(&self) {\n    let theme = self.theme();\n    draw(theme);\n}\n",
        )
        .unwrap();
        read_whole(&ctx, &path).await;

        // Two leading blank lines, then two lines of real anchor.
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "\n\nfn render(&self) {\n    let theme = Theme::default();\n",
                    "new_text": "\n\nfn render(&self) {\n    let theme = Theme::dark();\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("first non-blank line"), "{error}");
        assert!(
            error.contains("Lines 1\u{2013}2 actually read"),
            "the anchor claimed two lines from the needle, not four: {error}"
        );
        assert!(
            !error.contains("draw(theme);"),
            "echoed a line the anchor never claimed: {error}"
        );
    }

    #[tokio::test]
    async fn a_repeated_first_line_leaves_the_anchor_merely_absent() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(&path, "if x {\n    a();\n}\nif x {\n    b();\n}\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "if x {\n    c();\n",
                    "new_text": "if x {\n    d();\n"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            !error.contains("first non-blank line occurs exactly once"),
            "{error}"
        );
        assert!(
            error.contains("unchanged since this session read it"),
            "{error}"
        );
    }

    #[test]
    fn a_span_within_budget_is_echoed_verbatim() {
        let text = "alpha\nbeta\ngamma\n";
        assert_eq!(elide(text), text);
        assert!(!elide(text).contains("truncated"));
    }

    /// The trap this replaced: the echo is introduced as "the file actually
    /// reads" and the recovery is "re-anchor on the text above", so anything in
    /// it that is not file text will be copied into an anchor that cannot
    /// match. A cut therefore lands on a line boundary and says what it is.
    #[test]
    fn an_oversized_span_is_cut_on_a_line_boundary_and_says_so() {
        let text: String = (0..120).map(|n| format!("line {n}\n")).collect();
        let elided = elide(&text);

        let (content, marker) = elided.split_once("\n[").expect("a marker line");
        assert!(marker.contains("marker, not file text"), "{elided}");
        assert!(marker.ends_with(']'), "{elided}");

        // Every echoed content line must be a whole, real line of the file —
        // no partial last line for the model to copy and miss with.
        for line in content.lines() {
            assert!(
                text.lines().any(|actual| actual == line),
                "echoed a line the file does not contain: {line:?}"
            );
        }
        assert!(content.len() <= NEAR_MISS_ECHO_LIMIT, "{elided}");
        // And the cut must be *maximal*: echoing one line when the budget had
        // room for forty is a silent quality loss no other assertion here would
        // notice. Adding the next line back must break the budget.
        let next = text
            .lines()
            .nth(content.lines().count())
            .expect("a next line");
        assert!(
            content.len() + next.len() + 1 > NEAR_MISS_ECHO_LIMIT,
            "the echo stopped early: {} bytes used of {NEAR_MISS_ECHO_LIMIT}",
            content.len()
        );

        // The count must be the real remainder, not a guess.
        let dropped = text.lines().count() - content.lines().count();
        assert!(
            marker.contains(&format!("{dropped} more lines not shown")),
            "expected {dropped} dropped, got: {marker}"
        );
    }

    /// A span whose first line already blows the budget cannot be cut on a line
    /// boundary, so the marker has to admit the line above is incomplete.
    #[test]
    fn a_span_with_no_line_break_in_budget_is_marked_as_cut_mid_line() {
        let text = "x".repeat(NEAR_MISS_ECHO_LIMIT * 2);
        let elided = elide(&text);

        assert!(elided.contains("truncated mid-line"), "{elided}");
        assert!(elided.contains("line above is incomplete"), "{elided}");
        assert!(elided.contains("marker, not file text"), "{elided}");
    }

    /// The limit is a byte count and the cut is a slice, which is how one `é`
    /// in an echoed span panicked this worker before. Both cut paths must walk
    /// back to a boundary.
    #[test]
    fn cutting_an_oversized_span_never_splits_a_character() {
        for pad in 380..412 {
            // Byte 400 lands inside an `é` whenever `400 - pad` is odd, which
            // half this range is. The assertion is that these return at all.
            let one_line = format!("{}{}", "x".repeat(pad), "é".repeat(300));
            assert!(elide(&one_line).contains("truncated mid-line"), "{pad}");

            let with_breaks = format!("{}\n{}", "x".repeat(pad), "é".repeat(300));
            let elided = elide(&with_breaks);
            assert!(elided.contains("marker, not file text"), "{pad}");
            // The line break sits at byte `pad`, so it is only *within* budget
            // for the shorter pads; beyond that the mid-line form is correct.
            if pad < NEAR_MISS_ECHO_LIMIT {
                assert!(elided.contains("more line"), "{pad}: {elided}");
            } else {
                assert!(elided.contains("truncated mid-line"), "{pad}: {elided}");
            }
        }
    }

    /// The single largest ergonomic gap: renaming a symbol used six times meant
    /// authoring six unique anchors, which is the thing this tool is hardest to
    /// use for and the thing a small model is worst at.
    #[tokio::test]
    async fn replace_all_renames_every_occurrence_in_one_hunk() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("store.rs");
        fs::write(
            &path,
            "fn a(id: &SessionId) {}\nfn b(id: &SessionId) {}\n\
             struct S { id: SessionId }\nimpl SessionId {}\n",
        )
        .unwrap();
        read_whole(&ctx, &path).await;

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{
                        "old_text": "SessionId",
                        "new_text": "ConversationId",
                        "replace_all": true
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        let after = fs::read_to_string(&path).unwrap();
        assert_eq!(after.matches("ConversationId").count(), 4, "{after}");
        assert_eq!(after.matches("SessionId").count(), 0, "{after}");
        // Spans, not hunks: the caller checks its rename against this number.
        assert_eq!(report["replacement_count"], 4);
    }

    #[tokio::test]
    async fn replace_all_accepts_its_camel_case_alias() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "a a a\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "oldText": "a", "newText": "b", "replaceAll": true }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "b b b\n");
    }

    /// It relaxes uniqueness, not existence. A rename that matched nothing is a
    /// stale anchor, and reporting success for it is how a model concludes work
    /// landed that never did.
    #[tokio::test]
    async fn replace_all_with_no_matches_is_still_a_failure() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha beta\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "gamma",
                    "new_text": "delta",
                    "replace_all": true
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("old_text not found"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// The default must not drift: an ambiguous anchor without `replace_all` is
    /// still refused, and the refusal now names both ways out.
    #[tokio::test]
    async fn omitting_replace_all_still_refuses_an_ambiguous_anchor() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "a\na\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "a", "new_text": "b" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("occurs 2 times"), "{error}");
        assert!(error.contains("set replace_all: true"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// Adjacent matches are the edge `match_indices` decides: in `aaaa` the
    /// anchor `aa` matches at 0 and 2, which touch but do not overlap. Both
    /// must be replaced, and neither may be reported as overlapping the other.
    #[tokio::test]
    async fn replace_all_handles_adjacent_matches_without_self_overlap() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "aaaa").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "aa", "new_text": "b", "replace_all": true }]
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "bb");
    }

    /// A replace-all hunk contributes many spans, so a colliding neighbour used
    /// to be named once per span. The batch is still refused; the point is that
    /// the message stays readable.
    #[tokio::test]
    async fn a_replace_all_collision_is_reported_once_not_once_per_span() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(&path, "ab ab ab ab ab\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "ab", "new_text": "X", "replace_all": true },
                    { "old_text": "b a", "new_text": "Y", "replace_all": true }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert_eq!(
            error.matches("overlap").count(),
            1,
            "one pair of hunks, one overlap diagnostic: {error}"
        );
        assert!(
            !error.contains("edits[0] and edits[0]"),
            "a hunk cannot overlap itself: {error}"
        );
        assert_eq!(fs::read(&path).unwrap(), before, "atomicity");
    }

    /// The resolved-hunks line is a list of *batch entries*, so a replace-all
    /// hunk that produced six spans appears once, not six times.
    #[tokio::test]
    async fn a_replace_all_hunk_is_listed_once_among_the_resolved() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(&path, "a a a a\nkeep\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [
                    { "old_text": "a", "new_text": "b", "replace_all": true },
                    { "old_text": "nowhere", "new_text": "x" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits[0] resolved cleanly"), "{error}");
        assert_eq!(error.matches("edits[0]").count(), 1, "{error}");
    }

    /// `replace_all` does not exempt a hunk from the checks that are about the
    /// batch rather than the file.
    #[tokio::test]
    async fn replace_all_does_not_bypass_the_structural_checks() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "same same\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        for (edit, expected) in [
            (
                serde_json::json!({
                    "old_text": "same", "new_text": "same", "replace_all": true
                }),
                "must differ",
            ),
            (
                serde_json::json!({ "old_text": "", "new_text": "x", "replace_all": true }),
                "must not be empty",
            ),
        ] {
            let error = execute(
                &EditFileTool,
                serde_json::json!({ "absolute_path": path, "edits": [edit] }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// A model that sends one edit as an object instead of a one-element array
    /// used to get `invalid type: map, expected a sequence` — a hard parse
    /// failure costing a full resend, for a request whose meaning is not in
    /// doubt.
    #[tokio::test]
    async fn a_single_edit_object_is_accepted_as_a_one_element_batch() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "before middle after").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": { "old_text": "middle", "new_text": "center" }
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "before center after");
    }

    /// The leniency above is one shape, not an open door: unknown fields must
    /// still be refused, on both the outer args and an inner edit. The other
    /// shape small models emit — `old_text` at the top level — deliberately
    /// stays a hard failure; see `legacy_single_edit_shape_is_rejected`.
    #[tokio::test]
    async fn unknown_fields_are_still_rejected() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "before middle after").unwrap();
        read_whole(&ctx, &path).await;

        for args in [
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "middle", "new_text": "center" }],
                "mode": "force"
            }),
            serde_json::json!({
                "absolute_path": path,
                "edits": { "old_text": "middle", "new_text": "center", "line": 1 }
            }),
        ] {
            assert!(
                execute(&EditFileTool, args.clone(), &ctx).await.is_err(),
                "{args} was accepted"
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "before middle after");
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

    /// The lost-update window. `mutation_lock` is process-local, so an external
    /// writer — an editor saving, a formatter, another Pluto process — can land
    /// a write between this tool reading the file and renaming its result over
    /// it. The digest re-checked while staging is what turns that from a silent
    /// clobber into a refusal.
    ///
    /// Narrowed, not closed. The check runs in `stage` and the rename runs in
    /// `commit`, so a writer landing inside *that* interval is still lost, and
    /// a multi-file batch makes the interval longer because every file stages
    /// before any file commits. Closing it needs locking the rename-based
    /// commit cannot provide; what this test guards is that the window shrank
    /// to the stage-to-commit gap rather than spanning the whole read-to-write.
    ///
    /// A race, deliberately: the bug is only observable across two writers, so
    /// a unit test asserting the predicate would be documentation rather than a
    /// guard. Written as an invariant over many rounds — *never silently lose
    /// the other write* — rather than as an assertion about which of the two
    /// outcomes happens, because both are correct.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_concurrent_external_write_is_never_silently_discarded() {
        for round in 0..24 {
            let (root, ctx) = context(1 << 20, 1 << 20);
            let path = root.path().join("file");
            // Large enough that the read, splice, and stage take long enough
            // for the writer to interleave.
            let body: String = (0..4000).map(|n| format!("line {n}\n")).collect();
            fs::write(&path, format!("ANCHOR\n{body}")).unwrap();
            read_whole(&ctx, &path).await;

            let intruder = path.clone();
            let writer = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_micros(round * 40));
                fs::write(&intruder, "WRITTEN BY SOMEONE ELSE\n").unwrap();
            });

            let outcome = execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "ANCHOR", "new_text": "EDITED" }]
                }),
                &ctx,
            )
            .await;
            writer.join().unwrap();

            let after = fs::read_to_string(&path).unwrap();
            // The intruder always writes, and it writes last or is refused, so
            // the surviving content is its own in every correct interleaving:
            //
            //   intruder before the read   → the edit is refused (stale/absent)
            //   intruder before the rename → the edit is refused (digest)
            //   intruder after the rename  → the edit succeeded, then was
            //                                overwritten by a writer that came
            //                                after it and is entitled to
            //
            // Which is why `Ok` *and* the edit's own content surviving is the
            // one combination that cannot be produced honestly: it means the
            // rename went through over bytes this call never read.
            assert!(
                !(outcome.is_ok() && after.starts_with("EDITED\n")),
                "round {round}: the edit reported success and the concurrent \
                 write is gone — it was silently discarded"
            );
        }
    }

    /// The point of the batch: a bad anchor in the *last* file must leave the
    /// first file untouched. As separate calls this is a half-applied rename
    /// the model has to detect and finish.
    #[tokio::test]
    async fn a_multi_file_batch_writes_nothing_when_any_file_fails() {
        let (root, ctx) = context(4096, 4096);
        let first = root.path().join("a.rs");
        let second = root.path().join("b.rs");
        fs::write(&first, "use SessionId;\n").unwrap();
        fs::write(&second, "fn f(id: SessionId) {}\n").unwrap();
        read_whole(&ctx, &first).await;
        read_whole(&ctx, &second).await;
        let before = (fs::read(&first).unwrap(), fs::read(&second).unwrap());

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "files": [
                    { "absolute_path": first, "edits": [
                        { "old_text": "SessionId", "new_text": "ConversationId" }
                    ]},
                    { "absolute_path": second, "edits": [
                        { "old_text": "NoSuchSymbol", "new_text": "x" }
                    ]}
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("old_text not found"), "{error}");
        assert_eq!(
            fs::read(&first).unwrap(),
            before.0,
            "first file was written"
        );
        assert_eq!(fs::read(&second).unwrap(), before.1);
    }

    #[tokio::test]
    async fn a_multi_file_batch_applies_every_file_and_reports_each() {
        let (root, ctx) = context(4096, 4096);
        let first = root.path().join("a.rs");
        let second = root.path().join("b.rs");
        fs::write(&first, "use SessionId;\n").unwrap();
        fs::write(&second, "fn f(id: SessionId) -> SessionId {}\n").unwrap();
        read_whole(&ctx, &first).await;
        read_whole(&ctx, &second).await;

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "files": [
                        { "absolute_path": first, "edits": [
                            { "old_text": "SessionId", "new_text": "ConversationId" }
                        ]},
                        { "absolute_path": second, "edits": [
                            { "old_text": "SessionId", "new_text": "ConversationId",
                              "replace_all": true }
                        ]}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&first).unwrap(), "use ConversationId;\n");
        assert_eq!(
            fs::read_to_string(&second).unwrap(),
            "fn f(id: ConversationId) -> ConversationId {}\n"
        );
        assert_eq!(report["file_count"], 2);
        // Summed across files, in spans: this is what the caller checks its
        // rename against.
        assert_eq!(report["replacement_count"], 3);
        assert_eq!(report["files"].as_array().unwrap().len(), 2);
    }

    /// The single-file report is not an envelope. A caller that never passes
    /// `files` must not have to learn a new result shape.
    #[tokio::test]
    async fn a_single_file_batch_reports_exactly_as_it_always_did() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "files": [{ "absolute_path": path, "edits": [
                        { "old_text": "alpha", "new_text": "beta" }
                    ]}]
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert_eq!(report["operation"], "edit");
        assert!(report["files"].is_null(), "{report}");
        assert!(report["sha256"].is_string(), "{report}");
    }

    /// Two entries for one file would each resolve against the pre-image and
    /// then splice over one another, so the second rename would silently
    /// discard the first entry's edits.
    #[tokio::test]
    async fn one_file_named_twice_in_a_batch_is_refused() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha beta\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "files": [
                    { "absolute_path": path, "edits": [
                        { "old_text": "alpha", "new_text": "ALPHA" }
                    ]},
                    { "absolute_path": path, "edits": [
                        { "old_text": "beta", "new_text": "BETA" }
                    ]}
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("appears twice"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// A failed multi-file batch has to say which file each surviving hunk
    /// belongs to; three files each have an `edits[0]`.
    #[tokio::test]
    async fn a_failed_batch_qualifies_resolved_hunks_by_file() {
        let (root, ctx) = context(4096, 4096);
        let first = root.path().join("a.rs");
        let second = root.path().join("b.rs");
        fs::write(&first, "alpha\n").unwrap();
        fs::write(&second, "beta\n").unwrap();
        read_whole(&ctx, &first).await;
        read_whole(&ctx, &second).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "files": [
                    { "absolute_path": first, "edits": [
                        { "old_text": "alpha", "new_text": "ALPHA" },
                        { "old_text": "nowhere", "new_text": "x" }
                    ]},
                    { "absolute_path": second, "edits": [
                        { "old_text": "beta", "new_text": "BETA" }
                    ]}
                ]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits[0] for "), "{error}");
        assert!(error.contains("a.rs"), "{error}");
        assert!(error.contains("Nothing was written anywhere"), "{error}");
    }

    /// A preview resolves everything and writes nothing — and, critically, does
    /// not credit the session with having seen the post-image, or the next real
    /// edit would trust an anchor against bytes nobody was shown.
    #[tokio::test]
    async fn a_preview_returns_the_diff_without_touching_the_file() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();
        let digest_before = sha256_file(&path).unwrap();

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "alpha", "new_text": "beta" }],
                    "preview": true
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert_eq!(report["operation"], "preview");
        assert_eq!(report["written"], false);
        assert!(
            report["diff"].as_str().unwrap().contains("+beta"),
            "{report}"
        );
        // A digest for a revision that does not exist is worse than none: a
        // model could pass it back as expected_sha256.
        assert!(report["sha256"].is_null(), "{report}");
        assert_eq!(fs::read(&path).unwrap(), before);

        // The ledger must still describe the *pre*-image, so the real edit that
        // follows resolves normally rather than against a phantom revision.
        let resolved = ctx.resolve_existing(path.to_str().unwrap()).unwrap();
        assert_eq!(
            ctx.previous_read(resolved.as_path()).unwrap().digest,
            digest_before,
            "a preview must not refresh the read ledger"
        );
        execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "alpha", "new_text": "beta" }]
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "beta\n");
    }

    /// The anchor and the file render identically, so re-reading teaches the
    /// model nothing and it re-sends the same bytes. Naming the codepoint is
    /// the only way out of that loop.
    #[tokio::test]
    async fn a_confusable_anchor_names_the_codepoint() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "let x = 1; // note\n").unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        // A non-breaking space where the file has a plain one.
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "let\u{00A0}x = 1;", "new_text": "let x = 2;" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("look-alike characters"), "{error}");
        assert!(
            error.contains("your anchor has U+00A0"),
            "the side at fault must be named: {error}"
        );
        assert!(error.contains("U+0020"), "{error}");
        assert!(error.contains("copy old_text verbatim"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// The direction that actually occurs, and the one the first version of
    /// this probe could not see: the *file* carries the non-breaking space and
    /// the model types clean ASCII. Models emit ASCII; files acquire look-alikes
    /// from editors, rendered docs, and paste.
    ///
    /// Observed live — a free-tier model spent six turns and three failed edits
    /// on exactly this, never identified the character, and recovered only by
    /// blindly shortening its anchor.
    #[tokio::test]
    async fn a_confusable_in_the_file_is_named_when_the_anchor_is_clean() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("main.rs");
        // The file has the NBSP, exactly as the live fixture did.
        fs::write(
            &path,
            "fn main() {\n    let total\u{00A0}= compute();\n    println!(\"{}\", total);\n}\n",
        )
        .unwrap();
        read_whole(&ctx, &path).await;
        let before = fs::read(&path).unwrap();

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "    let total = compute();",
                    "new_text": "    let sum = compute();"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("look-alike characters"), "{error}");
        assert!(
            error.contains("the file has U+00A0"),
            "the file is the side at fault here: {error}"
        );
        assert!(error.contains("line 2"), "{error}");
        assert!(
            !error.contains("your anchor has U+00A0"),
            "must not blame the anchor, which is correct ASCII: {error}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// Zero-width characters are *dropped* by folding, so every folded offset
    /// after one is smaller than the file offset it came from. The match has to
    /// be mapped back through the origin table; measuring the span on the
    /// folded text slices the file at the wrong place, and — because the shift
    /// lands mid-character — panics the worker rather than merely misreporting.
    ///
    /// Drawn from the code, not from a known failure: no other test puts a
    /// zero-width character *before* the match, which is the only arrangement
    /// that makes the two offset spaces disagree.
    #[tokio::test]
    async fn a_zero_width_character_before_the_match_does_not_shift_the_span() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        // Four zero-width spaces on line 1 — twelve bytes that folding removes
        // — then the real target on line 2, with an NBSP in the file.
        fs::write(
            &path,
            "// \u{200B}\u{200B}\u{200B}\u{200B}x\nlet total\u{00A0}= 1;\n",
        )
        .unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "let total = 1;", "new_text": "let sum = 1;" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            !error.contains("worker failed"),
            "the worker panicked slicing the file: {error}"
        );
        assert!(error.contains("look-alike characters"), "{error}");
        assert!(
            error.contains("line 2"),
            "the match is on line 2 of the file, not of the folded text: {error}"
        );
        assert!(error.contains("the file has U+00A0"), "{error}");
    }

    /// `Absent` fires precisely when the file has *not* changed, which is when
    /// `read_file` suppresses its content and asks for `force: true`. Telling
    /// the model to "call read_file" there sends it into a loop against our own
    /// deduplication.
    #[tokio::test]
    async fn an_absent_anchor_asks_for_a_forced_read_not_a_plain_one() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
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

        assert!(error.contains("force: true"), "{error}");
        assert!(
            !error.contains("Call read_file on it before editing."),
            "the plain instruction is the one read_file will refuse: {error}"
        );
    }

    /// `files` is the field a model reaches for on precisely the multi-file
    /// renames most likely to be double-encoded, and it was left rejecting the
    /// shape `edits` accepts. Observed live: the model reasoned its way to the
    /// multi-file API unprompted and had the call thrown out with `invalid
    /// type: string ..., expected a sequence`.
    #[tokio::test]
    async fn a_stringified_files_batch_is_accepted() {
        let (root, ctx) = context(4096, 4096);
        let first = root.path().join("a.rs");
        let second = root.path().join("b.rs");
        fs::write(&first, "use SessionId;\n").unwrap();
        fs::write(&second, "fn f(id: SessionId) {}\n").unwrap();
        read_whole(&ctx, &first).await;
        read_whole(&ctx, &second).await;

        // The exact shape from the transcript: the whole batch as one string.
        let batch = format!(
            r#"[{{"absolute_path": {first}, "edits": [{{"old_text": "SessionId", "new_text": "ConversationId", "replace_all": true}}]}}, {{"absolute_path": {second}, "edits": [{{"old_text": "SessionId", "new_text": "ConversationId", "replace_all": true}}]}}]"#,
            first = serde_json::to_string(first.to_str().unwrap()).unwrap(),
            second = serde_json::to_string(second.to_str().unwrap()).unwrap(),
        );

        execute(&EditFileTool, serde_json::json!({ "files": batch }), &ctx)
            .await
            .unwrap();

        assert_eq!(fs::read_to_string(&first).unwrap(), "use ConversationId;\n");
        assert_eq!(
            fs::read_to_string(&second).unwrap(),
            "fn f(id: ConversationId) {}\n"
        );
    }

    /// One file's worth of `files` as a bare object, for the reason the
    /// single-edit shape is accepted: unambiguous, and rejecting it costs a
    /// whole round trip.
    #[tokio::test]
    async fn a_bare_files_object_is_accepted_as_a_one_file_batch() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        execute(
            &EditFileTool,
            serde_json::json!({
                "files": { "absolute_path": path, "edits": [
                    { "old_text": "alpha", "new_text": "beta" }
                ]}
            }),
            &ctx,
        )
        .await
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "beta\n");
    }

    /// An explicit `null` means the field was not supplied. Left to serde it
    /// becomes `invalid type: null, expected struct TextEdit`, which describes
    /// the encoding rather than the mistake — three calls in one session got
    /// exactly that and learned nothing from it.
    #[tokio::test]
    async fn a_null_edits_field_reports_the_missing_field_not_the_json_type() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({ "absolute_path": path, "edits": null }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("edits is required"), "{error}");
        assert!(
            !error.contains("invalid type: null"),
            "the JSON type is not the mistake: {error}"
        );
    }

    /// The advice a `Confusable` gives has to be advice `read_file` will
    /// honour. It fires only on an unchanged file, which is exactly when a
    /// plain read returns no content — a live session followed the old wording,
    /// was told the file was unchanged, and abandoned edit_file for write_file.
    #[tokio::test]
    async fn a_confusable_recovery_asks_for_the_read_that_returns_content() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("main.rs");
        fs::write(&path, "    let total\u{00A0}= compute();\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{
                    "old_text": "    let total = compute();",
                    "new_text": "    let sum = compute();"
                }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("force: true"), "{error}");
    }

    /// Widening an anchor means seeing the lines around it, and this rejection
    /// hands over the line numbers — but a plain read of an unchanged file
    /// returns nothing, so the ranged form is the one that works.
    #[tokio::test]
    async fn an_ambiguous_recovery_points_at_the_ranged_read() {
        let (root, ctx) = context(4096, 4096);
        let path = root.path().join("file");
        fs::write(&path, "same\nother\nsame\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "same", "new_text": "changed" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("start_line"), "{error}");
        assert!(error.contains("at lines 1, 3"), "{error}");
    }

    /// A model that sends `edits` as a JSON *string* meant the array it wrote.
    /// Observed live: three turns lost to `invalid type: string`, after which
    /// the model gave up on batching for the rest of the session.
    #[tokio::test]
    async fn a_stringified_edits_array_is_accepted() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha beta\n").unwrap();
        read_whole(&ctx, &path).await;

        for edits in [
            // The array shape, double-encoded — what the live model sent.
            serde_json::json!(
                r#"[{"old_text": "alpha", "new_text": "ALPHA"}, {"old_text": "beta", "new_text": "BETA"}]"#
            ),
            // And the single-object shape, double-encoded.
            serde_json::json!(r#"{"old_text": "alpha beta", "new_text": "ALPHA BETA"}"#),
        ] {
            fs::write(&path, "alpha beta\n").unwrap();
            read_whole(&ctx, &path).await;
            execute(
                &EditFileTool,
                serde_json::json!({ "absolute_path": path, "edits": edits }),
                &ctx,
            )
            .await
            .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "ALPHA BETA\n");
        }
    }

    /// The leniency must not swallow a genuine mistake. A string that is not
    /// JSON at all, and one that parses but is the wrong shape, must still fail
    /// with a message about `TextEdit` rather than about JSON parsing.
    #[tokio::test]
    async fn a_string_that_is_not_an_edit_list_still_fails_clearly() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        for edits in [
            serde_json::json!("rename alpha to beta"),
            serde_json::json!(r#"[{"old_text": "alpha", "new_txt": "beta"}]"#),
        ] {
            let error = execute(
                &EditFileTool,
                serde_json::json!({ "absolute_path": path, "edits": edits }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("TextEdit") || error.contains("new_txt"),
                "{edits} gave an unhelpful error: {error}"
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\n");
    }

    #[tokio::test]
    async fn a_zero_width_character_in_an_anchor_is_named_as_such() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "value = compute();\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "value\u{200B} = compute();", "new_text": "value = 1;" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("U+200B"), "{error}");
        assert!(error.contains("zero-width"), "{error}");
    }

    /// An anchor with no look-alikes must not pay for the probe, and above all
    /// must not be described as one.
    #[tokio::test]
    async fn a_plain_ascii_miss_is_not_reported_as_confusable() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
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

        assert!(!error.contains("look-alike"), "{error}");
    }

    /// Reported, never enforced: the tool has no parser and cannot know the
    /// edit is wrong, only that the model moved a delimiter count the way a
    /// half-written edit moves it.
    #[tokio::test]
    async fn an_edit_that_unbalances_delimiters_warns_but_still_applies() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "fn f() {\n    body();\n}\n").unwrap();
        read_whole(&ctx, &path).await;

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "fn f() {\n", "new_text": "fn f() {\n    if x {\n" }]
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert!(
            report["structure_warning"]
                .as_str()
                .is_some_and(|warning| warning.contains("braces")),
            "{report}"
        );
        assert!(fs::read_to_string(&path).unwrap().contains("if x {"));
    }

    /// A file that was already unbalanced must not warn on every edit to it —
    /// that is the noise the delta measure exists to avoid.
    #[tokio::test]
    async fn an_already_unbalanced_file_does_not_warn_on_an_unrelated_edit() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("notes.md");
        // A stray brace and a lifetime that reads as an unclosed quote.
        fs::write(&path, "closing } and 'a lifetime\nalpha\n").unwrap();
        read_whole(&ctx, &path).await;

        let report: serde_json::Value = serde_json::from_str(
            &execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "alpha", "new_text": "beta" }]
                }),
                &ctx,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert!(report["structure_warning"].is_null(), "{report}");
    }

    /// The leniency that accepts a bare edit object must not cost every genuine
    /// typo its message. `#[serde(untagged)]` did exactly that: both variants'
    /// errors were discarded for "data did not match any variant".
    #[tokio::test]
    async fn a_mistyped_edit_field_still_names_the_field() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        for edits in [
            serde_json::json!([{ "old_text": "alpha", "new_txt": "beta" }]),
            serde_json::json!({ "old_text": "alpha", "new_txt": "beta" }),
        ] {
            let error = execute(
                &EditFileTool,
                serde_json::json!({ "absolute_path": path, "edits": edits }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();

            assert!(error.contains("new_txt"), "the typo must be named: {error}");
            assert!(
                error.contains("new_text"),
                "the correct field must be offered: {error}"
            );
            assert!(
                !error.contains("did not match any variant"),
                "the untagged message is back: {error}"
            );
        }
    }

    /// `edits` stopped being a required field when `files` arrived — exactly
    /// one of the two shapes is required, which JSON Schema's `required`
    /// cannot say — so the schema is asserted on what it still must carry: the
    /// non-empty constraint on both spellings of an edit list, and the closed
    /// object that keeps a typo a typo rather than a silently ignored field.
    #[test]
    fn edit_schema_constrains_both_request_shapes() {
        let schema = EditFileTool.schema();
        assert_eq!(schema["properties"]["edits"]["minItems"], 1, "{schema}");
        assert_eq!(schema["additionalProperties"], false, "{schema}");
        assert!(schema["properties"]["files"].is_object(), "{schema}");

        let file_edits = &schema["$defs"]["FileEdits"];
        assert_eq!(file_edits["properties"]["edits"]["minItems"], 1, "{schema}");
        assert_eq!(file_edits["additionalProperties"], false, "{schema}");
        for field in ["absolute_path", "edits"] {
            assert!(
                file_edits["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|required| required == field),
                "a files[] entry must require {field}: {schema}"
            );
        }
    }

    /// The exact payloads a 20-trial sweep produced. Making `absolute_path`
    /// and `edits` optional so `files` could exist turned the schema into three
    /// independently-optional properties, and models fill those in with `null`
    /// — 11 rejections across 20 trials, the most common shape failure of the
    /// run. The call carries no request, so it must still fail; what it must
    /// not do is answer with a restatement of the signature the model already
    /// has.
    #[tokio::test]
    async fn an_all_null_call_is_told_what_to_send_instead() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        for (args, expected) in [
            (
                serde_json::json!({ "absolute_path": null, "edits": null }),
                "no edit was requested",
            ),
            (
                serde_json::json!({ "files": null }),
                "no edit was requested",
            ),
            (
                serde_json::json!({ "edits": null, "absolute_path": "src/main.rs" }),
                "edits is required alongside absolute_path",
            ),
        ] {
            let error = execute(&EditFileTool, args.clone(), &ctx)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{args}\ngot: {error}");
            // A literal call to copy, not a description of one.
            assert!(
                error.contains("old_text") && error.contains("new_text"),
                "the message must show the shape to send: {error}"
            );
        }
    }

    /// `required` cannot say "exactly one of two groups", so the schema says it
    /// with `oneOf`. Without it the model sees three optional properties and
    /// fills them all in.
    #[test]
    fn the_schema_carries_no_one_of_over_the_request_shapes() {
        let schema = EditFileTool.schema();
        assert!(
            schema["oneOf"].is_null(),
            "a `oneOf` over the two shapes was measured and made null-filled \
             calls worse (11 -> 20 in a paired sweep, and `{{files: null}}` \
             2 -> 7). See the note on `schema()` before re-adding one: {schema}"
        );
        // What the two shapes are is still asserted — by
        // `the_two_request_shapes_are_mutually_exclusive_and_complete`, against
        // the runtime check, which is where the guarantee actually lives.
        assert!(schema["properties"]["files"].is_object(), "{schema}");
        assert!(
            schema["properties"]["absolute_path"].is_object(),
            "{schema}"
        );
    }

    /// A model that spells a boolean as a string meant the boolean. This was
    /// the most common argument-shape rejection left after the stringified
    /// array was fixed, and it appeared in both models tested.
    #[tokio::test]
    async fn a_boolean_spelled_as_a_string_is_accepted() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");

        for spelling in ["true", "TRUE", "yes", "1"] {
            fs::write(&path, "a a a\n").unwrap();
            read_whole(&ctx, &path).await;
            execute(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": "a", "new_text": "b", "replace_all": spelling }]
                }),
                &ctx,
            )
            .await
            .unwrap_or_else(|error| panic!("{spelling:?} was refused: {error}"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "b b b\n", "{spelling}");
        }

        // And the false spellings must not silently read as true, which would
        // turn a single-occurrence edit into a rename of every call site.
        fs::write(&path, "a a a\n").unwrap();
        read_whole(&ctx, &path).await;
        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "a", "new_text": "b", "replace_all": "false" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("occurs 3 times"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "a a a\n");
    }

    /// Leniency about spelling is not leniency about meaning: a string that is
    /// not a boolean at all must still be refused, or a typo becomes a silent
    /// `false`.
    #[tokio::test]
    async fn a_non_boolean_string_is_still_refused() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "a a\n").unwrap();
        read_whole(&ctx, &path).await;

        let error = execute(
            &EditFileTool,
            serde_json::json!({
                "absolute_path": path,
                "edits": [{ "old_text": "a", "new_text": "b", "replace_all": "maybe" }]
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("expected a boolean"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "a a\n");
    }

    /// The pair that `required` cannot express is enforced in code instead, so
    /// it is asserted here: neither shape alone missing half of itself, nor
    /// both shapes at once, may reach the worker.
    #[tokio::test]
    async fn the_two_request_shapes_are_mutually_exclusive_and_complete() {
        let (root, ctx) = context(1024, 1024);
        let path = root.path().join("file");
        fs::write(&path, "alpha\n").unwrap();
        read_whole(&ctx, &path).await;

        let edits = serde_json::json!([{ "old_text": "alpha", "new_text": "beta" }]);
        for (args, expected) in [
            (
                serde_json::json!({
                    "absolute_path": path,
                    "edits": edits,
                    "files": [{ "absolute_path": path, "edits": edits }]
                }),
                "not both",
            ),
            (
                serde_json::json!({ "absolute_path": path }),
                "edits is required",
            ),
            (
                serde_json::json!({ "edits": edits }),
                "absolute_path is required",
            ),
            (serde_json::json!({}), "no edit was requested"),
            (serde_json::json!({ "files": [] }), "must not be empty"),
            (
                serde_json::json!({
                    "files": [{ "absolute_path": path, "edits": edits }],
                    "expected_sha256": "a".repeat(64)
                }),
                "cannot be combined with files",
            ),
        ] {
            let error = execute(&EditFileTool, args.clone(), &ctx)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{args}\ngot: {error}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\n");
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
        ctx.record_artifacts("older-read", read.metadata.unwrap().artifact_paths);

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
        ctx.record_artifacts("newer-edit", edit.metadata.unwrap().artifact_paths);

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

    /// Trimming a multi-file batch must revoke *every* file it authorized.
    ///
    /// The batch refreshes the read ledger once per file, so a result that
    /// carried only the first path left files two and three vouched for after
    /// the trim removed the very output that showed their new contents — the
    /// gate then authorizes an edit against bytes the model cannot see.
    ///
    /// Driven through the real tool and the real `forget_call` rather than by
    /// asserting on the metadata: the defect was that the recorded set was
    /// too small, and checking the set the tool reports would just restate
    /// whatever it happens to report. What matters is that the *next* edit is
    /// refused.
    #[tokio::test]
    async fn trimming_a_multi_file_batch_revokes_every_file_it_authorized() {
        let (root, ctx) = context(8192, 8192);
        let first = root.path().join("first");
        let second = root.path().join("second");
        let third = root.path().join("third");
        for path in [&first, &second, &third] {
            fs::write(path, "alpha\nbeta\n").unwrap();
            read_whole(&ctx, path).await;
        }

        let batch = EditFileTool
            .execute(
                &serde_json::json!({
                    "files": [
                        { "absolute_path": first,
                          "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] },
                        { "absolute_path": second,
                          "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] },
                        { "absolute_path": third,
                          "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] },
                    ]
                })
                .to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        ctx.record_artifacts("the-batch", batch.metadata.unwrap().artifact_paths);

        // The trim elides the batch's result, so nothing in the conversation
        // shows any of the three files' post-images any more.
        ctx.forget_call("the-batch");

        // The last file is the one a single-path ledger would have kept
        // authorized; every file is checked so the assertion does not depend on
        // which path a regression happens to retain.
        for path in [&first, &second, &third] {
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
                "{} was still authorized after the batch was trimmed: {error}",
                path.display()
            );
            assert_eq!(fs::read_to_string(path).unwrap(), "ALPHA\nbeta\n");
        }
    }
}
